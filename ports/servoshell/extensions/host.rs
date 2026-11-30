/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The extension host: background contexts (all in one hidden-`WebView` event loop, see the
//! constellation), message routing between extension contexts, and the browser-side API
//! implementations. Contexts talk to it with JSON over the bridge in `script/extensions.rs`;
//! the JS side is `api.js`.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use log::{debug, info, warn};
use serde_json::{Map, Value, json};
use servo::extensions::{ExtensionCommand, ExtensionSender, ExtensionTarget, ADDONS_PAGE_ID};
use servo::{LoadStatus, WebView, WebViewBuilder, WebViewDelegate, WebViewId};
use url::Url;

use super::{Extension, Extensions};
use crate::running_app_state::{RunningAppState, UserInterfaceCommand};
use crate::window::{ServoShellWindow, TopLevelWebViewCreationRequest};

/// The cookie store id of a container: "0" is the default store (as Chrome names it).
fn store_id(container: u32) -> String {
    if container == 0 { "0".into() } else { format!("container-{container}") }
}

fn container_from_store_id(id: &str) -> Option<u32> {
    if id == "0" { return Some(0) }
    id.strip_prefix("container-")?.parse().ok()
}

fn identity_json(c: &crate::desktop::containers::Container) -> Value {
    let [r, g, b, _] = c.color.to_array();
    json!({
        "cookieStoreId": store_id(c.id), "name": c.name, "colorCode": format!("#{r:02x}{g:02x}{b:02x}"),
        "color": c.color_name, "icon": c.icon_name, "iconUrl": "",
    })
}

/// Event pages and service workers are suspended after this long without activity, as in
/// Chrome.
const IDLE_SUSPEND: Duration = Duration::from_secs(30);
/// A message nobody answers resolves to `undefined` after this long.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);

type BrowsingContextId = servo::BrowsingContextId;

#[derive(Clone, Debug, PartialEq)]
struct Endpoint {
    webview: WebViewId,
    frame: BrowsingContextId,
    ext: String,
    page: bool,
}

struct Context {
    endpoint: Endpoint,
    url: String,
    top_level: bool,
}

struct Background {
    webview: WebView,
    ready: bool,
    queue: Vec<String>,
    last_activity: Instant,
    persistent: bool,
}

enum ReplyTo {
    /// Answer request `id` of this context.
    Request(Endpoint, u64),
    /// Answer a blocking webRequest event.
    WebRequest(u64),
    /// Answer a blocking `onHeadersReceived` event.
    ResponseHeaders(u64),
}

struct PendingReply {
    to: ReplyTo,
    outstanding: usize,
    deadline: Instant,
    /// For `scripting.executeScript`: the results gathered so far.
    results: Vec<Value>,
    mv2_results: bool,
}

struct Port {
    opener: Endpoint,
    others: Vec<Endpoint>,
}

#[derive(Clone, Default)]
struct ActionValues {
    title: Option<String>,
    badge_text: Option<String>,
    badge_background: Option<[u8; 4]>,
    badge_text_color: Option<[u8; 4]>,
    popup: Option<String>,
    icon: Option<String>,
    enabled: Option<bool>,
}

#[derive(Default)]
struct ActionState {
    global: ActionValues,
    tabs: HashMap<i64, ActionValues>,
}

/// What the toolbar shows for an extension's action button in a tab.
pub(crate) struct ActionView {
    pub title: String,
    pub badge_text: String,
    pub badge_background: [u8; 4],
    pub badge_text_color: [u8; 4],
    pub popup: Option<String>,
    /// Package path or `data:` URL.
    pub icon: Option<String>,
    pub enabled: bool,
}

struct Alarm {
    ext: String,
    name: String,
    scheduled: f64,
    period_minutes: Option<f64>,
}

/// A load held for blocking webRequest listeners.
struct BlockedLoad {
    load: servo::WebResourceLoad,
    details: Value,
    /// The event whose answers are awaited.
    event: &'static str,
    /// Request headers set by an `onBeforeSendHeaders` listener.
    headers: Option<Vec<Value>>,
}

struct WebRequestListener {
    ext: String,
    /// The listener's id in its background page (`api.js`), so only listeners whose filter
    /// matched are called.
    lid: u64,
    event: String,
    urls: Vec<servo::match_pattern::MatchPattern>,
    types: Option<Vec<String>>,
    blocking: bool,
}

#[derive(Default)]
struct DnrState {
    enabled_rulesets: Option<Vec<String>>,
    dynamic_rules: Vec<Value>,
    session_rules: Vec<Value>,
}

#[derive(Default)]
struct Host {
    app: RefCell<Weak<RunningAppState>>,
    started: Cell<bool>,
    idle_wake: Cell<Option<Instant>>,
    changed: RefCell<Vec<String>>,
    contexts: RefCell<Vec<Context>>,
    backgrounds: RefCell<HashMap<String, Background>>,
    offscreen: RefCell<HashMap<String, WebView>>,
    popups: RefCell<HashMap<WebViewId, String>>,
    pending: RefCell<HashMap<u64, PendingReply>>,
    next_id: Cell<u64>,
    ports: RefCell<HashMap<String, Port>>,
    storage: RefCell<HashMap<(String, String), Map<String, Value>>>,
    tab_ids: RefCell<HashMap<WebViewId, i64>>,
    next_tab_id: Cell<i64>,
    actions: RefCell<HashMap<String, ActionState>>,
    alarms: RefCell<Vec<Alarm>>,
    menus: RefCell<HashMap<String, Vec<Value>>>,
    web_request: RefCell<Vec<WebRequestListener>>,
    /// Per extension: how many listeners its background page has per event. They stay while it
    /// is suspended, and an event with listeners wakes it, as Chrome does for service workers.
    background_listeners: RefCell<HashMap<String, HashMap<String, usize>>>,
    blocked_loads: RefCell<HashMap<u64, BlockedLoad>>,
    /// Responses held for blocking `onHeadersReceived` listeners: the headers so far, as
    /// listeners change them.
    held_responses: RefCell<HashMap<u64, (servo::ResponseHeaders, Option<Vec<Value>>)>>,
    dnr: RefCell<HashMap<String, DnrState>>,
    /// Extensions installed or updated since start, for `runtime.onInstalled`.
    installed: RefCell<HashMap<String, &'static str>>,
    /// Rule matches for `declarativeNetRequest.getMatchedRules`.
    downloads: RefCell<Vec<std::sync::mpsc::Receiver<(u64, Endpoint, Result<Vec<u8>, String>)>>>,
}

thread_local! {
    static HOST: Rc<Host> = Rc::new(Host { next_tab_id: Cell::new(1), next_id: Cell::new(1), ..Default::default() });
}

fn host() -> Rc<Host> {
    HOST.with(Rc::clone)
}

fn now_ms() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64() * 1000.0
}

/// Whether any extension is installed and enabled. Hooks below return early otherwise.
fn active() -> bool {
    super::with(|e| e.enabled().next().is_some()).unwrap_or(false)
}

// ---------------------------------------------------------------------------------------
// Hooks called by the rest of servoshell.

/// Called on every spin of the event loop.
pub(crate) fn tick(app: &Rc<RunningAppState>) {
    let host = host();
    if !active() {
        // The last extension was just disabled or removed: stop its contexts.
        if !host.changed.borrow().is_empty() {
            apply_changes(&host);
        }
        return;
    }
    *host.app.borrow_mut() = Rc::downgrade(app);
    if !host.started.replace(true) {
        host.start_persistent_backgrounds();
    }
    apply_changes(&host);
    host.suspend_idle_backgrounds();
    host.fire_due_alarms();
    host.expire_replies();
    host.finish_downloads();
}

/// Called from inside `Extensions` methods, so the restart waits for the next tick, when the
/// extension list is no longer borrowed.
pub(crate) fn extension_installed(id: &str, update: bool) {
    let host = host();
    host.installed.borrow_mut().insert(id.to_owned(), if update { "update" } else { "install" });
    extension_changed(id);
}

pub(crate) fn extension_changed(id: &str) {
    host().changed.borrow_mut().push(id.to_owned());
    super::wake_after(Duration::ZERO);
}

fn apply_changes(host: &Host) {
    let changed = std::mem::take(&mut *host.changed.borrow_mut());
    for id in changed {
        let enabled = super::with(|e| e.get(&id).is_some_and(|e| e.record.enabled)).unwrap_or(false);
        host.stop_background(&id);
        host.contexts.borrow_mut().retain(|c| c.endpoint.ext != id);
        host.web_request.borrow_mut().retain(|l| l.ext != id);
        host.sync_response_header_hook();
        host.background_listeners.borrow_mut().remove(&id);
        host.alarms.borrow_mut().retain(|a| a.ext != id);
        if enabled && host.started.get() {
            host.start_background(&id);
        }
    }
}

/// A message from an extension context in a tab, popup or background page.
pub(crate) fn handle_message(webview: WebView, sender: ExtensionSender, payload: String) {
    host().handle_message(webview, sender, payload);
}

pub(crate) fn tab_updated(webview: &WebView, status: Option<LoadStatus>, title_changed: bool) {
    if !active() {
        return;
    }
    let host = host();
    if host.popups.borrow().contains_key(&webview.id()) || host.is_background(webview.id()) {
        return;
    }
    let tab_id = host.tab_id(webview.id());
    if status == Some(LoadStatus::Started) {
        // The documents of this tab are going away: so are their contexts and ports.
        host.contexts.borrow_mut().retain(|c| c.endpoint.webview != webview.id());
        host.disconnect_ports_of(webview.id());
    }
    let mut change = Map::new();
    match status {
        Some(LoadStatus::Started) => {
            change.insert("status".into(), json!("loading"));
            if let Some(url) = webview.url() {
                change.insert("url".into(), json!(url.as_str()));
            }
        },
        Some(LoadStatus::Complete) => {
            change.insert("status".into(), json!("complete"));
        },
        _ => {},
    }
    if title_changed {
        change.insert("title".into(), json!(webview.page_title().unwrap_or_default()));
    }
    if change.is_empty() {
        return;
    }
    let tab = host.tab_json_for(webview.id());
    host.broadcast_event(None, "tabs.onUpdated", json!([tab_id, change, tab]));
    let url = webview.url().map(|u| u.to_string()).unwrap_or_default();
    let details = json!({"tabId": tab_id, "frameId": 0, "parentFrameId": -1, "url": url, "timeStamp": now_ms(), "processId": 0});
    match status {
        Some(LoadStatus::Started) => {
            host.broadcast_event(None, "webNavigation.onBeforeNavigate", json!([details]));
            host.broadcast_event(None, "webNavigation.onCommitted", json!([details]));
        },
        Some(LoadStatus::HeadParsed) => {
            host.broadcast_event(None, "webNavigation.onDOMContentLoaded", json!([details]))
        },
        Some(LoadStatus::Complete) => {
            host.broadcast_event(None, "webNavigation.onCompleted", json!([details]))
        },
        _ => {},
    }
}

/// A tab was added to a window.
pub(crate) fn tab_created(webview_id: WebViewId) {
    if !active() {
        return;
    }
    let host = host();
    let tab = host.tab_json_for(webview_id);
    host.broadcast_event(None, "tabs.onCreated", json!([tab]));
}

pub(crate) fn tab_activated(webview_id: WebViewId, window_id: u64) {
    if !active() {
        return;
    }
    let host = host();
    let tab_id = host.tab_id(webview_id);
    host.broadcast_event(None, "tabs.onActivated", json!([{"tabId": tab_id, "windowId": window_id}]));
}

pub(crate) fn tab_removed(webview_id: WebViewId) {
    if !active() {
        return;
    }
    let host = host();
    let Some(tab_id) = host.tab_ids.borrow_mut().remove(&webview_id) else {
        return;
    };
    host.contexts.borrow_mut().retain(|c| c.endpoint.webview != webview_id);
    host.disconnect_ports_of(webview_id);
    host.broadcast_event(None, "tabs.onRemoved", json!([tab_id, {"windowId": 1, "isWindowClosing": false}]));
}

/// The pinned/visible action buttons: (extension id, name, view) for the active tab.
pub(crate) fn toolbar_actions(active: Option<WebViewId>) -> Vec<(String, String, bool, ActionView)> {
    let host = host();
    let tab = active.map(|id| host.tab_id(id));
    super::with(|extensions| {
        extensions
            .enabled()
            .map(|extension| {
                (
                    extension.record.id.clone(),
                    extension.name().to_owned(),
                    extension.record.pinned,
                    host.action_view(extension, tab),
                )
            })
            .collect()
    })
    .unwrap_or_default()
}

/// The user clicked an extension's toolbar button. Returns the popup URL to open, if it has
/// one; otherwise `action.onClicked` fires.
pub(crate) fn action_clicked(ext: &str, active: Option<WebViewId>) -> Option<String> {
    let host = host();
    let tab_id = active.map(|id| host.tab_id(id));
    let view = super::with(|e| e.get(ext).map(|extension| host.action_view(extension, tab_id)))??;
    if !view.enabled {
        return None;
    }
    if let Some(popup) = view.popup.filter(|p| !p.is_empty()) {
        let base = super::with(|e| e.get(ext).map(Extension::base_url))??;
        return Some(Url::parse(&base).ok()?.join(&popup).ok()?.to_string());
    }
    let tab = active.map(|id| host.tab_json_for(id)).unwrap_or(Value::Null);
    host.send_to_background(ext, json!({"type": "event", "name": "action.onClicked", "args": [tab]}).to_string());
    None
}

pub(crate) fn register_popup(webview: &WebView, ext: &str) {
    host().popups.borrow_mut().insert(webview.id(), ext.to_owned());
}

pub(crate) fn popup_closed(webview_id: WebViewId) {
    let host = host();
    host.popups.borrow_mut().remove(&webview_id);
    host.contexts.borrow_mut().retain(|c| c.endpoint.webview != webview_id);
    host.disconnect_ports_of(webview_id);
}

/// Show an extension notification through the OS.
// ponytail: macOS posts it with `osascript` (Script Editor's notification permission; works
// for an unbundled binary, unlike UNUserNotificationCenter); no click/close events. Elsewhere
// it is logged. Use the native notification APIs once Ferrate ships as a signed bundle.
fn show_notification(extension: &str, title: &str, message: &str) {
    info!("extension notification from {extension}: {title} - {message}");
    #[cfg(target_os = "macos")]
    {
        // Strings go in as arguments, never into the script text.
        let _ = std::process::Command::new("/usr/bin/osascript")
            .args(["-e", "on run argv", "-e", "display notification (item 3 of argv) with title (item 1 of argv) subtitle (item 2 of argv)", "-e", "end run"])
            .args([extension, title, message])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

/// The extension command bound to this key press, if any: (extension, command name).
/// `suggested_key` (its `mac` entry on macOS, where `Ctrl` means Command, as in Chrome).
pub(crate) fn command_for_key(event: &servo::KeyboardEvent) -> Option<(String, String)> {
    if !active() || event.event.state != servo::KeyState::Down || event.event.repeat {
        return None;
    }
    let code = event.event.code.to_string();
    let mods = event.event.modifiers;
    super::with(|extensions| {
        extensions.enabled().find_map(|extension| {
            extension.manifest.commands.iter().find_map(|(name, command)| {
                let shortcut = if cfg!(target_os = "macos") {
                    command.suggested_key_mac.as_ref().or(command.suggested_key_default.as_ref())
                } else {
                    command.suggested_key_default.as_ref()
                }?;
                shortcut_matches(shortcut, &code, mods).then(|| (extension.record.id.clone(), name.clone()))
            })
        })
    })
    .flatten()
}

/// Whether `shortcut` ("Ctrl+Shift+Y", "Alt+Comma", "MacCtrl+Shift+E", ...) is this key press.
fn shortcut_matches(shortcut: &str, code: &str, mods: servo::Modifiers) -> bool {
    use servo::Modifiers as M;
    let mac = cfg!(target_os = "macos");
    let mut want = M::empty();
    let mut key_code = None;
    for part in shortcut.split('+').map(str::trim) {
        match part {
            "Ctrl" => want |= if mac { M::META } else { M::CONTROL },
            "MacCtrl" => want |= M::CONTROL,
            "Command" => want |= M::META,
            "Alt" | "Option" => want |= M::ALT,
            "Shift" => want |= M::SHIFT,
            key => {
                key_code = Some(match key {
                    "Comma" => "Comma".to_owned(),
                    "Period" => "Period".to_owned(),
                    "Space" => "Space".to_owned(),
                    "Up" | "Down" | "Left" | "Right" => format!("Arrow{key}"),
                    "Home" | "End" | "PageUp" | "PageDown" | "Insert" | "Delete" => key.to_owned(),
                    k if k.len() == 1 && k.chars().all(|c| c.is_ascii_digit()) => format!("Digit{k}"),
                    k if k.len() == 1 => format!("Key{}", k.to_ascii_uppercase()),
                    k => k.to_owned(), // F1..F12, MediaNextTrack, ...
                })
            },
        }
    }
    let relevant = M::META | M::CONTROL | M::ALT | M::SHIFT;
    key_code.is_some_and(|k| k == code) && (mods & relevant) == want
}

/// Run an extension command: the `_execute_*action` commands open the action, others fire
/// `commands.onCommand` in the background.
pub(crate) fn run_command(ext: &str, name: &str, active: Option<WebViewId>) {
    if matches!(name, "_execute_action" | "_execute_browser_action" | "_execute_page_action") {
        crate::desktop::extensions_ui::request_popup(ext);
        return;
    }
    let host = host();
    let tab = active.map(|id| host.tab_json_for(id)).unwrap_or(Value::Null);
    host.send_to_background(ext, json!({"type": "event", "name": "commands.onCommand", "args": [name, tab]}).to_string());
}

/// An extension's item in the page context menu.
pub(crate) struct MenuEntry {
    pub ext: String,
    pub id: Value,
    pub title: String,
}

/// The `contextMenus` items that apply to a context menu opened in `webview_id`: top-level,
/// visible items whose `contexts`, `documentUrlPatterns` and `targetUrlPatterns` match.
// ponytail: no submenus (children are skipped), checkbox/radio state or `%s` selection text;
// add them when an extension needs more than a flat list.
pub(crate) fn context_menu_items(webview_id: WebViewId, info: &servo::ContextMenuElementInformation) -> Vec<MenuEntry> {
    if !active() {
        return vec![];
    }
    use servo::ContextMenuElementInformationFlags as F;
    let host = host();
    let page_url = host.webview(webview_id).and_then(|w| w.url());
    let mut contexts = vec!["all"];
    for (flag, name) in [(F::Link, "link"), (F::Image, "image"), (F::EditableText, "editable"), (F::Selection, "selection")] {
        if info.flags.contains(flag) {
            contexts.push(name);
        }
    }
    if contexts.len() == 1 {
        contexts.push("page");
    }
    let target = info.link_url.as_ref().or(info.image_url.as_ref());
    let names: HashMap<String, String> = super::with(|e| e.enabled().map(|x| (x.record.id.clone(), x.name().to_owned())).collect()).unwrap_or_default();
    let menus = host.menus.borrow();
    let mut entries = vec![];
    for (ext, items) in menus.iter().filter(|(ext, _)| names.contains_key(*ext)) {
        for item in items {
            if !menu_item_applies(item, &contexts, page_url.as_ref(), target) {
                continue;
            }
            let title = item["title"].as_str().unwrap_or_else(|| names[ext].as_str()).replace("%s", "");
            entries.push(MenuEntry { ext: ext.clone(), id: item["id"].clone(), title });
        }
    }
    entries
}

/// Whether a `contextMenus.create` item shows in a menu for `contexts` ("all", "page", "link",
/// ...) on `page_url`, with `target` the link or image URL.
fn menu_item_applies(item: &Value, contexts: &[&str], page_url: Option<&Url>, target: Option<&Url>) -> bool {
    let matches = |patterns: &Value, url: Option<&Url>| {
        patterns.as_array().is_none_or(|patterns| {
            url.is_some_and(|url| {
                patterns.iter().filter_map(|p| p.as_str()).filter_map(|p| servo::match_pattern::MatchPattern::parse(p).ok()).any(|p| p.matches(url))
            })
        })
    };
    let item_contexts = item["contexts"].as_array().map(|c| c.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>()).unwrap_or_else(|| vec!["page"]);
    item["parentId"].is_null() &&
        item["type"] != "separator" &&
        item["visible"] != false &&
        item["enabled"] != false &&
        item_contexts.iter().any(|c| contexts.contains(c)) &&
        matches(&item["documentUrlPatterns"], page_url) &&
        (target.is_none() || matches(&item["targetUrlPatterns"], target))
}

/// The user chose an extension's context menu item: `contextMenus.onClicked` in its background.
pub(crate) fn context_menu_clicked(entry: &MenuEntry, webview_id: WebViewId, info: &servo::ContextMenuElementInformation) {
    let host = host();
    let tab = host.tab_json_for(webview_id);
    let mut click = json!({
        "menuItemId": entry.id,
        "pageUrl": host.webview(webview_id).and_then(|w| w.url()).map(|u| u.to_string()),
        "frameId": 0,
        "editable": info.flags.contains(servo::ContextMenuElementInformationFlags::EditableText),
    });
    if let Some(link) = &info.link_url {
        click["linkUrl"] = json!(link.as_str());
    }
    if let Some(image) = &info.image_url {
        click["srcUrl"] = json!(image.as_str());
        click["mediaType"] = json!("image");
    }
    host.send_to_background(&entry.ext, json!({"type": "event", "name": "contextMenus.onClicked", "args": [click, tab]}).to_string());
}

/// The delegate of background, offscreen and popup `WebView`s.
pub(crate) struct ExtensionWebViewDelegate;

impl WebViewDelegate for ExtensionWebViewDelegate {
    fn notify_extension_message(&self, webview: WebView, sender: ExtensionSender, payload: String) {
        handle_message(webview, sender, payload);
    }

    fn notify_closed(&self, webview: WebView) {
        if crate::desktop::extensions_ui::popup_webview(webview.id()).is_some() {
            crate::desktop::extensions_ui::close_popup();
        }
    }

    fn show_console_message(&self, _webview: WebView, level: servo::ConsoleLogLevel, message: String) {
        info!("extension console ({level:?}): {message}");
    }

    fn request_create_new(&self, _parent: WebView, request: servo::CreateNewWebViewRequest) {
        // window.open() from an extension page opens a tab.
        let host = host();
        let Some(app) = host.app.borrow().upgrade() else { return };
        let Some(window) = app.focused_window().or_else(|| app.windows().first().cloned()) else {
            return;
        };
        let webview = window.create_toplevel_webview(app.clone(), TopLevelWebViewCreationRequest::WithCreateRequest(request));
        window.activate_webview(webview.id());
    }
}

// ---------------------------------------------------------------------------------------

impl Host {
    fn app(&self) -> Option<Rc<RunningAppState>> {
        self.app.borrow().upgrade()
    }

    fn next(&self) -> u64 {
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        id
    }

    fn tab_id(&self, webview: WebViewId) -> i64 {
        *self.tab_ids.borrow_mut().entry(webview).or_insert_with(|| {
            let id = self.next_tab_id.get();
            self.next_tab_id.set(id + 1);
            id
        })
    }

    fn webview_for_tab(&self, tab_id: i64) -> Option<(Rc<ServoShellWindow>, WebView)> {
        let app = self.app()?;
        let webview_id = self.tab_ids.borrow().iter().find(|(_, t)| **t == tab_id).map(|(w, _)| *w)?;
        let windows = app.windows();
        windows.iter().find_map(|window| Some((window.clone(), window.webview_by_id(webview_id)?)))
    }

    fn is_background(&self, webview: WebViewId) -> bool {
        self.backgrounds.borrow().values().any(|b| b.webview.id() == webview) ||
            self.offscreen.borrow().values().any(|w| w.id() == webview)
    }

    /// Any WebView an endpoint can live in.
    fn webview(&self, id: WebViewId) -> Option<WebView> {
        if let Some(b) = self.backgrounds.borrow().values().find(|b| b.webview.id() == id) {
            return Some(b.webview.clone());
        }
        if let Some(w) = self.offscreen.borrow().values().find(|w| w.id() == id) {
            return Some(w.clone());
        }
        let app = self.app()?;
        let windows = app.windows();
        windows
            .iter()
            .find_map(|window| window.webview_by_id(id))
            .or_else(|| crate::desktop::extensions_ui::popup_webview(id))
    }

    fn deliver(&self, to: &Endpoint, payload: String, if_absent: Option<String>) {
        if let Some(webview) = self.webview(to.webview) {
            webview.send_extension_command(
                ExtensionTarget::Frame(to.frame),
                ExtensionCommand::Deliver {
                    ext_id: to.ext.clone(),
                    page: to.page,
                    payload,
                    if_absent,
                },
            );
        }
    }

    fn respond(&self, to: &Endpoint, id: u64, result: Result<Value, String>) {
        let payload = match result {
            Ok(Value::Null) => json!({"type": "response", "id": id, "result": null, "undefined": true}),
            Ok(result) => json!({"type": "response", "id": id, "result": result}),
            Err(error) => json!({"type": "response", "id": id, "error": error}),
        };
        self.deliver(to, payload.to_string(), None);
    }

    /// Send `payload` to every registered context of `ext` (or of every extension), pages and
    /// content scripts alike.
    fn broadcast_event(&self, ext: Option<&str>, name: &str, args: Value) {
        let payload = json!({"type": "event", "name": name, "args": args}).to_string();
        let targets: Vec<Endpoint> = self
            .contexts
            .borrow()
            .iter()
            .filter(|c| ext.is_none_or(|ext| c.endpoint.ext == ext) && c.endpoint.ext != ADDONS_PAGE_ID)
            .filter(|c| ext.is_some() || c.endpoint.page)
            .filter(|c| !self.backgrounds.borrow().values().any(|b| b.webview.id() == c.endpoint.webview))
            .map(|c| c.endpoint.clone())
            .collect();
        for target in targets {
            self.deliver(&target, payload.clone(), None);
        }
        // Backgrounds: delivered when running, queued while starting, and woken when suspended
        // with a listener for this event.
        let backgrounds: Vec<String> = super::with(|e| e.enabled().map(|e| e.record.id.clone()).collect()).unwrap_or_default();
        for id in backgrounds.into_iter().filter(|id| ext.is_none_or(|ext| ext == id)) {
            let running = self.backgrounds.borrow().contains_key(&id);
            let listening = self.background_listeners.borrow().get(&id).and_then(|e| e.get(name)).is_some_and(|n| *n > 0);
            if running || listening {
                self.send_to_background(&id, payload.clone());
            }
        }
    }

    // ---- background contexts ----

    fn start_persistent_backgrounds(&self) {
        let ids: Vec<String> = super::with(|e| e.enabled().map(|e| e.record.id.clone()).collect()).unwrap_or_default();
        for id in ids {
            // Everything starts once, so `runtime.onInstalled`/`onStartup` listeners run;
            // non-persistent ones are then suspended when idle.
            self.start_background(&id);
        }
    }

    fn start_background(&self, id: &str) -> bool {
        if self.backgrounds.borrow().contains_key(id) {
            return true;
        }
        let Some((url, persistent)) = super::with(|e| {
            let extension = e.get(id).filter(|e| e.record.enabled)?;
            Some((extension.background_url()?, extension.persistent_background()))
        })
        .flatten() else {
            return false;
        };
        let Some(webview) = self.hidden_webview(&url) else {
            return false;
        };
        if !persistent {
            super::wake_after(IDLE_SUSPEND + Duration::from_secs(1));
        }
        self.backgrounds.borrow_mut().insert(
            id.to_owned(),
            Background {
                webview,
                ready: false,
                queue: vec![],
                last_activity: Instant::now(),
                persistent,
            },
        );
        true
    }

    fn hidden_webview(&self, url: &str) -> Option<WebView> {
        let app = self.app()?;
        let window = app.windows().first()?.clone();
        let url = Url::parse(url).ok()?;
        let platform_window = window.platform_window();
        let webview = WebViewBuilder::new(app.servo(), platform_window.rendering_context())
            .url(url)
            .hidpi_scale_factor(platform_window.hidpi_scale_factor())
            .delegate(Rc::new(ExtensionWebViewDelegate))
            .build();
        webview.hide();
        Some(webview)
    }

    fn stop_background(&self, id: &str) {
        if let Some(background) = self.backgrounds.borrow_mut().remove(id) {
            self.contexts.borrow_mut().retain(|c| c.endpoint.webview != background.webview.id());
            self.disconnect_ports_of(background.webview.id());
        }
        if let Some(webview) = self.offscreen.borrow_mut().remove(id) {
            self.contexts.borrow_mut().retain(|c| c.endpoint.webview != webview.id());
        }
    }

    fn suspend_idle_backgrounds(&self) {
        let ports = self.ports.borrow();
        let pending_ext: HashSet<String> = self
            .pending
            .borrow()
            .values()
            .filter_map(|p| match &p.to {
                ReplyTo::Request(endpoint, _) => Some(endpoint.ext.clone()),
                _ => None,
            })
            .collect();
        let idle: Vec<String> = self
            .backgrounds
            .borrow()
            .iter()
            .filter(|(id, b)| {
                !b.persistent &&
                    b.last_activity.elapsed() > IDLE_SUSPEND &&
                    !pending_ext.contains(*id) &&
                    !self.offscreen.borrow().contains_key(*id) &&
                    !ports.values().any(|p| {
                        p.opener.webview == b.webview.id() || p.others.iter().any(|o| o.webview == b.webview.id())
                    })
            })
            .map(|(id, _)| id.clone())
            .collect();
        drop(ports);
        for id in &idle {
            info!("extensions: suspending idle background of {id}");
            self.stop_background(id);
        }
        if !idle.is_empty() {
            // Hand the suspended page's memory back once its pipeline has shut down.
            super::release_memory_after(Duration::from_secs(5));
        }
        // Come back when the next one may be idle long enough.
        let next = self
            .backgrounds
            .borrow()
            .values()
            .filter(|b| !b.persistent)
            .map(|b| b.last_activity + IDLE_SUSPEND)
            .min();
        if let Some(next) = next {
            if self.idle_wake.get().is_none_or(|scheduled| scheduled <= Instant::now() || next < scheduled) {
                self.idle_wake.set(Some(next));
                super::wake_after(next.saturating_duration_since(Instant::now()) + Duration::from_millis(50));
            }
        }
    }

    /// Deliver to the background page, starting it if it is suspended. Returns whether there
    /// is a background at all.
    fn send_to_background(&self, ext: &str, payload: String) -> bool {
        if !self.start_background(ext) {
            return false;
        }
        let endpoint = {
            let mut backgrounds = self.backgrounds.borrow_mut();
            let background = backgrounds.get_mut(ext).unwrap();
            background.last_activity = Instant::now();
            if !background.ready {
                background.queue.push(payload);
                return true;
            }
            Endpoint {
                webview: background.webview.id(),
                frame: background.webview.id().into(),
                ext: ext.to_owned(),
                page: true,
            }
        };
        self.deliver(&endpoint, payload, None);
        true
    }

    // ---- messages ----

    fn handle_message(&self, webview: WebView, sender: ExtensionSender, payload: String) {
        let Ok(message) = serde_json::from_str::<Value>(&payload) else {
            return;
        };
        let endpoint = Endpoint {
            webview: webview.id(),
            frame: sender.frame,
            ext: sender.ext_id.clone(),
            page: sender.page,
        };
        let api = message["api"].as_str().unwrap_or_default().to_owned();
        let args = message["args"].as_array().cloned().unwrap_or_default();
        let id = message["id"].as_u64();
        // The add-ons page only gets the add-ons API, and extension contexts never get it.
        let addons_api = api.starts_with("addons.");
        if (endpoint.ext == ADDONS_PAGE_ID && !addons_api && api != "runtime.hello") ||
            (endpoint.ext != ADDONS_PAGE_ID && addons_api)
        {
            if let Some(id) = id {
                self.respond(&endpoint, id, Err(format!("{api} is not available here")));
            }
            return;
        }
        if !sender.page && !CONTENT_APIS.iter().any(|prefix| api.starts_with(prefix)) {
            if let Some(id) = id {
                self.respond(&endpoint, id, Err(format!("{api} is not available in content scripts")));
            }
            return;
        }
        if let Some(background) = self.backgrounds.borrow_mut().get_mut(&endpoint.ext) {
            if background.webview.id() == endpoint.webview {
                background.last_activity = Instant::now();
            }
        }
        debug!("extensions: {} {api} {:.300}", endpoint.ext, payload);
        let result = self.call(&webview, &sender, &endpoint, &api, &args, id);
        if let Some(Err(error)) = &result {
            info!("extensions: {} {api}: {error}", endpoint.ext);
        }
        if let (Some(id), Some(result)) = (id, result) {
            self.respond(&endpoint, id, result);
        }
    }

    fn sender_json(&self, endpoint: &Endpoint, sender: &ExtensionSender) -> Value {
        let mut json = json!({
            "id": endpoint.ext,
            "url": sender.url.as_str(),
            "origin": sender.url.origin().ascii_serialization(),
            "frameId": if sender.top_level { 0 } else { frame_number(sender.frame) },
            "documentId": format!("{:?}", sender.frame),
        });
        let in_tab = !self.is_background(endpoint.webview) && !self.popups.borrow().contains_key(&endpoint.webview);
        if in_tab && endpoint.ext != ADDONS_PAGE_ID {
            json["tab"] = self.tab_json_for(endpoint.webview);
        }
        json
    }

    /// Returns `None` when the answer comes later.
    fn call(
        &self,
        webview: &WebView,
        sender: &ExtensionSender,
        endpoint: &Endpoint,
        api: &str,
        args: &[Value],
        id: Option<u64>,
    ) -> Option<Result<Value, String>> {
        let ext = endpoint.ext.as_str();
        let arg = |i: usize| args.get(i).cloned().unwrap_or(Value::Null);
        let ok = |v: Value| Some(Ok(v));
        match api {
            "runtime.hello" => {
                let kind = arg(0).as_str().unwrap_or_default().to_owned();
                self.register_context(sender, endpoint, kind);
                None
            },
            "runtime.ready" => {
                self.background_ready(webview, sender, endpoint);
                None
            },
            "events.listen" => {
                // Events wake and go to the background page only, so only its listeners count.
                if self.is_background(webview.id()) {
                    let event = arg(0).as_str().unwrap_or_default().to_owned();
                    *self.background_listeners.borrow_mut().entry(ext.to_owned()).or_default().entry(event.clone()).or_default() += 1;
                    self.listen(ext, &event, &arg(1), &arg(2), arg(3).as_u64().unwrap_or(0));
                }
                None
            },
            "events.unlisten" => {
                let event = arg(0).as_str().unwrap_or_default().to_owned();
                let lid = arg(1).as_u64().unwrap_or(0);
                if self.is_background(webview.id()) {
                    if let Some(count) = self.background_listeners.borrow_mut().get_mut(ext).and_then(|e| e.get_mut(&event)) {
                        *count = count.saturating_sub(1);
                    }
                    self.web_request.borrow_mut().retain(|l| !(l.ext == ext && l.event.as_str() == event.trim_start_matches("webRequest.") && l.lid == lid));
                    self.sync_response_header_hook();
                }
                None
            },
            "runtime.sendMessage" => {
                let target = arg(0).as_str().map(str::to_owned).unwrap_or_else(|| ext.to_owned());
                if target != ext {
                    return Some(Err("Could not establish connection. Receiving end does not exist.".into()));
                }
                let message = json!({"type": "message", "message": arg(1), "sender": self.sender_json(endpoint, sender)});
                let targets: Vec<Endpoint> = self.page_contexts(ext).into_iter().filter(|e| e != endpoint).collect();
                self.send_with_replies(endpoint, id?, message, targets, ext, true)
            },
            "tabs.sendMessage" => {
                let tab = arg(0).as_i64().unwrap_or(-1);
                let frame = arg(2).get("frameId").and_then(Value::as_i64);
                let message = json!({"type": "message", "message": arg(1), "sender": self.sender_json(endpoint, sender)});
                let targets = self.content_contexts(ext, tab, frame);
                self.send_with_replies(endpoint, id?, message, targets, ext, false)
            },
            "runtime.reply" => {
                self.reply(arg(0).as_u64().unwrap_or(0), arg(1), arg(2).as_bool().unwrap_or(false), arg(3).as_str());
                None
            },
            "runtime.noReply" => {
                self.no_reply(arg(0).as_u64().unwrap_or(0));
                None
            },
            "runtime.connect" | "tabs.connect" => {
                let port_id = arg(0).as_str().unwrap_or_default().to_owned();
                let info = arg(2);
                let targets = if api == "runtime.connect" {
                    let mut targets: Vec<Endpoint> = self.page_contexts(ext).into_iter().filter(|e| e != endpoint).collect();
                    if targets.is_empty() && self.start_background(ext) {
                        targets.push(self.background_endpoint(ext));
                    }
                    targets
                } else {
                    self.content_contexts(ext, arg(1).as_i64().unwrap_or(-1), info.get("frameId").and_then(Value::as_i64))
                };
                let message = json!({"type": "connect", "portId": port_id, "name": info.get("name").cloned().unwrap_or(json!("")), "sender": self.sender_json(endpoint, sender)}).to_string();
                if targets.is_empty() {
                    self.deliver(endpoint, json!({"type": "portDisconnect", "portId": port_id}).to_string(), None);
                    return None;
                }
                self.ports.borrow_mut().insert(port_id, Port { opener: endpoint.clone(), others: targets.clone() });
                for target in targets {
                    self.deliver_or_queue(&target, message.clone());
                }
                None
            },
            "port.post" => {
                let port_id = arg(0).as_str().unwrap_or_default().to_owned();
                let payload = json!({"type": "portMessage", "portId": port_id, "message": arg(1)}).to_string();
                let targets = match self.ports.borrow().get(&port_id) {
                    Some(port) if port.opener == *endpoint => port.others.clone(),
                    Some(port) => vec![port.opener.clone()],
                    None => vec![],
                };
                for target in targets {
                    self.deliver_or_queue(&target, payload.clone());
                }
                None
            },
            "port.disconnect" => {
                self.disconnect_port(arg(0).as_str().unwrap_or_default(), endpoint);
                None
            },
            "runtime.openOptionsPage" => {
                let url = super::with(|e| e.get(ext).and_then(|x| Some(format!("{}{}", x.base_url(), x.manifest.options_page.as_ref()?.trim_start_matches('/'))))).flatten();
                match url {
                    Some(url) => {
                        self.open_tab(&url, true, 0);
                        ok(Value::Null)
                    },
                    None => Some(Err("Could not create an options page.".into())),
                }
            },
            "runtime.reload" => {
                self.stop_background(ext);
                self.start_background(ext);
                None
            },
            "runtime.getContexts" => ok(Value::Array(
                self.contexts
                    .borrow()
                    .iter()
                    .filter(|c| c.endpoint.ext == ext && c.endpoint.page)
                    .map(|c| json!({"contextType": if self.is_background(c.endpoint.webview) { "BACKGROUND" } else if self.popups.borrow().contains_key(&c.endpoint.webview) { "POPUP" } else { "TAB" }, "documentUrl": c.url, "frameId": if c.top_level { 0 } else { frame_number(c.endpoint.frame) }, "incognito": false, "tabId": -1, "windowId": -1}))
                    .collect(),
            )),
            "management.getSelf" => ok(super::with(|e| e.get(ext).map(|x| json!({"id": ext, "name": x.manifest.name, "version": x.manifest.version, "enabled": true, "installType": if x.record.source == "unpacked" { "development" } else { "normal" }, "type": "extension", "mayDisable": true, "description": x.manifest.description}))).flatten().unwrap_or(Value::Null)),

            // ---- storage ----
            "storage.get" | "storage.getBytesInUse" | "storage.getKeys" => {
                let area = arg(0).as_str().unwrap_or("local").to_owned();
                let data = self.storage_area(ext, &area);
                let result = select_keys(&data, &arg(1));
                ok(match api {
                    "storage.get" => Value::Object(result),
                    "storage.getKeys" => json!(data.keys().collect::<Vec<_>>()),
                    _ => json!(serde_json::to_string(&result).map(|s| s.len()).unwrap_or(0)),
                })
            },
            "storage.set" | "storage.remove" | "storage.clear" => {
                let area = arg(0).as_str().unwrap_or("local").to_owned();
                let mut data = self.storage_area(ext, &area);
                let mut changes = Map::new();
                let mut change = |key: String, old: Option<Value>, new: Option<Value>| {
                    if old == new {
                        return;
                    }
                    let mut c = Map::new();
                    if let Some(old) = old {
                        c.insert("oldValue".into(), old);
                    }
                    if let Some(new) = new {
                        c.insert("newValue".into(), new);
                    }
                    changes.insert(key, Value::Object(c));
                };
                match api {
                    "storage.set" => {
                        for (key, value) in arg(1).as_object().cloned().unwrap_or_default() {
                            let old = data.insert(key.clone(), value.clone());
                            change(key, old, Some(value));
                        }
                    },
                    "storage.remove" => {
                        let keys = match arg(1) {
                            Value::String(key) => vec![key],
                            Value::Array(keys) => keys.iter().filter_map(|k| k.as_str().map(str::to_owned)).collect(),
                            _ => vec![],
                        };
                        for key in keys {
                            let old = data.remove(&key);
                            change(key, old, None);
                        }
                    },
                    _ => {
                        for (key, old) in std::mem::take(&mut data) {
                            change(key, Some(old), None);
                        }
                    },
                }
                self.save_storage(ext, &area, data);
                if !changes.is_empty() {
                    self.broadcast_event(Some(ext), "storage.onChanged", json!([changes, area]));
                    self.broadcast_event(Some(ext), &format!("storage.{area}.onChanged"), json!([changes]));
                }
                ok(Value::Null)
            },

            // ---- tabs and windows ----
            "tabs.query" => ok(Value::Array(self.query_tabs(&arg(0), endpoint))),
            "tabs.get" => {
                let tab = arg(0).as_i64().unwrap_or(-1);
                match self.webview_for_tab(tab) {
                    Some((_, webview)) => ok(self.tab_json_for(webview.id())),
                    None => Some(Err(format!("No tab with id: {tab}."))),
                }
            },
            "tabs.getCurrent" => {
                let in_tab = self.app()?.windows().iter().any(|w| w.webview_by_id(endpoint.webview).is_some());
                ok(if in_tab { self.tab_json_for(endpoint.webview) } else { Value::Null })
            },
            "tabs.create" => {
                let props = arg(0);
                let url = props["url"].as_str().map(|u| self.resolve_url(ext, u)).unwrap_or_else(|| crate::prefs::newtab_url().to_string());
                let container = props["cookieStoreId"].as_str().and_then(container_from_store_id).unwrap_or(0);
                match self.open_tab(&url, props["active"].as_bool().unwrap_or(true), container) {
                    Some(webview) => ok(self.tab_json_for(webview)),
                    None => Some(Err("Could not create the tab".into())),
                }
            },
            "tabs.update" => {
                let tab = arg(0).as_i64().map_or_else(|| self.active_tab_id(), Some);
                let props = arg(1);
                let Some((window, webview)) = tab.and_then(|t| self.webview_for_tab(t)) else {
                    return Some(Err("No such tab".into()));
                };
                if let Some(url) = props["url"].as_str().and_then(|u| Url::parse(&self.resolve_url(ext, u)).ok()) {
                    webview.load(url);
                }
                if props["active"].as_bool() == Some(true) {
                    window.activate_webview(webview.id());
                }
                ok(self.tab_json_for(webview.id()))
            },
            "tabs.reload" => {
                if let Some((_, webview)) = arg(0).as_i64().map_or_else(|| self.active_tab_id(), Some).and_then(|t| self.webview_for_tab(t)) {
                    webview.reload();
                }
                ok(Value::Null)
            },
            "tabs.remove" => {
                let tabs = match arg(0) {
                    Value::Array(tabs) => tabs.iter().filter_map(Value::as_i64).collect(),
                    value => value.as_i64().into_iter().collect::<Vec<_>>(),
                };
                for tab in tabs {
                    if let Some((window, webview)) = self.webview_for_tab(tab) {
                        window.close_webview(webview.id());
                    }
                }
                ok(Value::Null)
            },
            "tabs.duplicate" => {
                let url = self.webview_for_tab(arg(0).as_i64().unwrap_or(-1)).and_then(|(_, w)| w.url());
                match url.and_then(|url| self.open_tab(url.as_str(), true, 0)) {
                    Some(webview) => ok(self.tab_json_for(webview)),
                    None => Some(Err("No such tab".into())),
                }
            },
            "tabs.captureVisibleTab" => Some(Err("captureVisibleTab is not supported".into())),
            "windows.getAll" | "windows.getCurrent" | "windows.getLastFocused" | "windows.get" => {
                let populate = args.iter().any(|a| a["populate"].as_bool() == Some(true));
                let windows = self.windows_json(populate);
                ok(match api {
                    "windows.getAll" => Value::Array(windows),
                    "windows.get" => windows.into_iter().find(|w| w["id"] == arg(0)).unwrap_or(Value::Null),
                    _ => windows.into_iter().find(|w| w["focused"] == json!(true)).or_else(|| self.windows_json(populate).into_iter().next()).unwrap_or(Value::Null),
                })
            },
            "windows.create" => {
                let url = match &arg(0)["url"] {
                    Value::String(url) => Some(url.clone()),
                    Value::Array(urls) => urls.first().and_then(|u| u.as_str()).map(str::to_owned),
                    _ => None,
                };
                let url = url.map(|u| self.resolve_url(ext, &u)).unwrap_or_else(|| crate::prefs::newtab_url().to_string());
                if let (Some(app), Ok(url)) = (self.app(), Url::parse(&url)) {
                    if let Some(window) = app.focused_window().or_else(|| app.windows().first().cloned()) {
                        window.queue_user_interface_command(UserInterfaceCommand::NewWindow(TopLevelWebViewCreationRequest::WithUrl(url)));
                    }
                }
                ok(json!({"id": -1, "focused": true, "incognito": false, "type": "normal", "state": "normal", "alwaysOnTop": false}))
            },
            "windows.update" => ok(self.windows_json(false).into_iter().find(|w| w["id"] == arg(0)).unwrap_or(Value::Null)),
            "windows.remove" => ok(Value::Null),

            // ---- scripting ----
            "scripting.executeScript" | "tabs.executeScript" => self.execute_script(endpoint, api, args, id?),
            "scripting.executed" => {
                self.executed(arg(0).as_u64().unwrap_or(0), arg(1), arg(2).as_str().map(str::to_owned), sender);
                None
            },
            "scripting.insertCSS" | "scripting.removeCSS" | "tabs.insertCSS" | "tabs.removeCSS" => {
                let (tab, details) = if api.starts_with("tabs.") {
                    (arg(0).as_i64().or_else(|| self.active_tab_id()), arg(1))
                } else {
                    (arg(0)["target"]["tabId"].as_i64(), arg(0))
                };
                let Some((_, target_view)) = tab.and_then(|t| self.webview_for_tab(t)) else {
                    return Some(Err("No such tab".into()));
                };
                if !self.may_script(ext, &target_view) {
                    return Some(Err("Cannot access contents of the page. Extension manifest must request permission to access the respective host.".into()));
                }
                let css = match (details["css"].as_str(), details["code"].as_str()) {
                    (Some(css), _) | (None, Some(css)) => css.to_owned(),
                    _ => {
                        let files: Vec<String> = match &details["files"] {
                            Value::Array(files) => files.iter().filter_map(|f| f.as_str().map(str::to_owned)).collect(),
                            _ => details["file"].as_str().map(|f| vec![f.to_owned()]).unwrap_or_default(),
                        };
                        super::with(|e| e.get(ext).map(|x| files.iter().filter_map(|f| x.read(f)).map(|b| String::from_utf8_lossy(&b).into_owned()).collect::<Vec<_>>().join("\n"))).flatten().unwrap_or_default()
                    },
                };
                let all = details["allFrames"].as_bool().unwrap_or(false) || details["target"]["allFrames"].as_bool().unwrap_or(false);
                let command = if api.ends_with("removeCSS") {
                    ExtensionCommand::RemoveCss { ext_id: ext.to_owned(), css }
                } else {
                    let user_origin = matches!(details["origin"].as_str().or(details["cssOrigin"].as_str()), Some("USER" | "user"));
                    ExtensionCommand::InsertCss { ext_id: ext.to_owned(), css, user_origin }
                };
                target_view.send_extension_command(if all { ExtensionTarget::AllFrames } else { ExtensionTarget::TopLevel }, command);
                ok(Value::Null)
            },
            "scripting.registerContentScripts" | "scripting.updateContentScripts" | "scripting.unregisterContentScripts" | "scripting.getRegisteredContentScripts" => {
                let mut scripts = super::with(|e| e.registered_scripts.get(ext).cloned().unwrap_or_default()).unwrap_or_default();
                let ids_filter: Option<Vec<String>> = arg(0)["ids"].as_array().map(|ids| ids.iter().filter_map(|i| i.as_str().map(str::to_owned)).collect());
                let matches_filter = |s: &Value| ids_filter.as_ref().is_none_or(|ids| ids.iter().any(|i| Some(i.as_str()) == s["id"].as_str()));
                match api {
                    "scripting.getRegisteredContentScripts" => return ok(Value::Array(scripts.into_iter().filter(matches_filter).collect())),
                    "scripting.unregisterContentScripts" => scripts.retain(|s| !matches_filter(s)),
                    "scripting.registerContentScripts" => {
                        for script in arg(0).as_array().cloned().unwrap_or_default() {
                            if scripts.iter().any(|s| s["id"] == script["id"]) {
                                return Some(Err(format!("Duplicate script ID '{}'", script["id"].as_str().unwrap_or_default())));
                            }
                            scripts.push(script);
                        }
                    },
                    _ => {
                        for update in arg(0).as_array().cloned().unwrap_or_default() {
                            if let Some(existing) = scripts.iter_mut().find(|s| s["id"] == update["id"]) {
                                for (k, v) in update.as_object().cloned().unwrap_or_default() {
                                    existing[k] = v;
                                }
                            }
                        }
                    },
                }
                super::with(|e| e.set_registered_scripts(ext, scripts));
                ok(Value::Null)
            },

            // ---- action ----
            a if a.starts_with("action.") => self.action_call(ext, &a[7..], &arg(0)),

            // ---- declarativeNetRequest ----
            d if d.starts_with("dnr.") => Some(self.dnr_call(ext, &d[4..], &arg(0))),

            // ---- alarms ----
            "alarms.create" => {
                let name = arg(0).as_str().unwrap_or_default().to_owned();
                let info = arg(1);
                let period = info["periodInMinutes"].as_f64();
                let scheduled = info["when"].as_f64().unwrap_or_else(|| {
                    now_ms() + info["delayInMinutes"].as_f64().or(period).unwrap_or(0.0) * 60000.0
                });
                let mut alarms = self.alarms.borrow_mut();
                alarms.retain(|a| !(a.ext == ext && a.name == name));
                super::wake_after(Duration::from_millis((scheduled - now_ms()).max(0.0) as u64 + 10));
                alarms.push(Alarm { ext: ext.to_owned(), name, scheduled, period_minutes: period });
                ok(Value::Null)
            },
            "alarms.get" | "alarms.getAll" => {
                let alarms: Vec<Value> = self
                    .alarms
                    .borrow()
                    .iter()
                    .filter(|a| a.ext == ext && (api == "alarms.getAll" || Some(a.name.as_str()) == arg(0).as_str()))
                    .map(alarm_json)
                    .collect();
                ok(if api == "alarms.get" { alarms.into_iter().next().unwrap_or(Value::Null) } else { Value::Array(alarms) })
            },
            "alarms.clear" | "alarms.clearAll" => {
                let mut alarms = self.alarms.borrow_mut();
                let before = alarms.len();
                alarms.retain(|a| !(a.ext == ext && (api == "alarms.clearAll" || Some(a.name.as_str()) == arg(0).as_str())));
                ok(json!(alarms.len() != before))
            },

            // ---- menus, notifications, permissions, commands, cookies ----
            "contextMenus.create" => {
                self.menus.borrow_mut().entry(ext.to_owned()).or_default().push(arg(0));
                ok(Value::Null)
            },
            "contextMenus.update" => {
                if let Some(item) = self.menus.borrow_mut().get_mut(ext).and_then(|m| m.iter_mut().find(|m| m["id"] == arg(0))) {
                    for (k, v) in arg(1).as_object().cloned().unwrap_or_default() {
                        item[k] = v;
                    }
                }
                ok(Value::Null)
            },
            "contextMenus.remove" => {
                if let Some(menus) = self.menus.borrow_mut().get_mut(ext) {
                    menus.retain(|m| m["id"] != arg(0));
                }
                ok(Value::Null)
            },
            "contextMenus.removeAll" => {
                self.menus.borrow_mut().remove(ext);
                ok(Value::Null)
            },
            "notifications.create" => {
                let id = arg(0).as_str().filter(|s| !s.is_empty()).map(str::to_owned).unwrap_or_else(|| format!("n{}", self.next()));
                let name = super::with(|e| e.get(ext).map(|x| x.name().to_owned())).flatten().unwrap_or_default();
                show_notification(&name, arg(1)["title"].as_str().unwrap_or_default(), arg(1)["message"].as_str().unwrap_or_default());
                ok(json!(id))
            },
            "notifications.clear" => ok(json!(true)),
            "permissions.getAll" | "permissions.contains" | "permissions.request" | "permissions.remove" => {
                let (permissions, origins, optional) = super::with(|e| e.get(ext).map(|x| (x.manifest.permissions.clone(), x.manifest.host_permissions.clone(), [x.manifest.optional_permissions.clone(), x.manifest.optional_host_permissions.clone()].concat()))).flatten().unwrap_or_default();
                if api == "permissions.getAll" {
                    return ok(json!({"permissions": permissions, "origins": origins}));
                }
                let asked: Vec<String> = ["permissions", "origins"].iter().flat_map(|k| arg(0)[k].as_array().cloned().unwrap_or_default()).filter_map(|v| v.as_str().map(str::to_owned)).collect();
                let declared = |p: &String| permissions.contains(p) || origins.contains(p) || origins.iter().any(|o| o == "<all_urls>" || o == "*://*/*");
                ok(json!(match api {
                    "permissions.contains" => asked.iter().all(declared),
                    // ponytail: optional permissions are granted without a prompt.
                    "permissions.request" => asked.iter().all(|p| declared(p) || optional.contains(p)),
                    _ => false,
                }))
            },
            "commands.getAll" => ok(Value::Array(super::with(|e| e.get(ext).map(|x| x.manifest.commands.iter().map(|(name, c)| json!({"name": name, "description": c.description, "shortcut": c.suggested_key_mac.clone().or(c.suggested_key_default.clone()).unwrap_or_default()})).collect::<Vec<_>>())).flatten().unwrap_or_default())),
            "webNavigation.getFrame" => ok(json!({"errorOccurred": false, "url": self.webview_for_tab(arg(0)["tabId"].as_i64().unwrap_or(-1)).and_then(|(_, w)| w.url()).map(|u| u.to_string()), "parentFrameId": -1, "frameId": 0})),
            "webNavigation.getAllFrames" => ok(json!([{"errorOccurred": false, "url": self.webview_for_tab(arg(0)["tabId"].as_i64().unwrap_or(-1)).and_then(|(_, w)| w.url()).map(|u| u.to_string()), "parentFrameId": -1, "frameId": 0, "processId": 0}])),
            "cookies.get" | "cookies.getAll" | "cookies.set" | "cookies.remove" => Some(self.cookies_call(ext, api, &arg(0))),
            "cookies.getAllCookieStores" => ok(Value::Array(
                std::iter::once(0).chain(crate::desktop::containers::CONTAINERS.iter().map(|c| c.id))
                    .map(|id| json!({"id": store_id(id), "tabIds": []})).collect(),
            )),
            // Containers, as Firefox's contextualIdentities API (the four built-in ones, read-only).
            "contextualIdentities.query" => ok(Value::Array(
                crate::desktop::containers::CONTAINERS.iter()
                    .filter(|c| arg(0)["name"].as_str().is_none_or(|name| name == c.name))
                    .map(identity_json).collect(),
            )),
            "contextualIdentities.get" => match arg(0).as_str().and_then(container_from_store_id).and_then(crate::desktop::containers::container) {
                Some(c) => ok(identity_json(c)),
                None => Some(Err("Invalid contextual identity".into())),
            },
            "offscreen.createDocument" => {
                let url = self.resolve_url(ext, arg(0)["url"].as_str().unwrap_or_default());
                if self.offscreen.borrow().contains_key(ext) {
                    return Some(Err("Only a single offscreen document may be created.".into()));
                }
                match self.hidden_webview(&url) {
                    Some(webview) => {
                        self.offscreen.borrow_mut().insert(ext.to_owned(), webview);
                        ok(Value::Null)
                    },
                    None => Some(Err("Could not create the offscreen document".into())),
                }
            },
            "offscreen.closeDocument" => {
                if let Some(webview) = self.offscreen.borrow_mut().remove(ext) {
                    self.contexts.borrow_mut().retain(|c| c.endpoint.webview != webview.id());
                }
                ok(Value::Null)
            },
            "offscreen.hasDocument" => ok(json!(self.offscreen.borrow().contains_key(ext))),
            "webRequest.response" => {
                let request = arg(0).as_u64().unwrap_or(0);
                if self.held_responses.borrow().contains_key(&request) {
                    self.response_headers_answer(request, &arg(1));
                } else {
                    self.web_request_response(request, &arg(1));
                }
                None
            },
            a if a.starts_with("addons.") => self.addons_call(endpoint, &a[7..], args, id),
            _ => Some(Err(format!("{api} is not supported"))),
        }
    }

    fn register_context(&self, sender: &ExtensionSender, endpoint: &Endpoint, kind: String) {
        // A new document in a frame that had a context: the old document's ports are dead.
        let stale: Vec<String> = self
            .ports
            .borrow()
            .iter()
            .filter(|(_, p)| p.opener == *endpoint || p.others.contains(endpoint))
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            self.disconnect_port(&id, endpoint);
        }
        if sender.top_level && endpoint.page && self.backgrounds.borrow().get(&endpoint.ext).is_some_and(|b| b.webview.id() == endpoint.webview) {
            // A (re)started background page registers its listeners again.
            self.background_listeners.borrow_mut().remove(&endpoint.ext);
            self.web_request.borrow_mut().retain(|l| l.ext != endpoint.ext);
            self.sync_response_header_hook();
        }
        let mut contexts = self.contexts.borrow_mut();
        contexts.retain(|c| c.endpoint != *endpoint);
        let _ = kind;
        contexts.push(Context { endpoint: endpoint.clone(), url: sender.url.to_string(), top_level: sender.top_level });
    }

    fn background_ready(&self, webview: &WebView, sender: &ExtensionSender, endpoint: &Endpoint) {
        let queue = {
            let mut backgrounds = self.backgrounds.borrow_mut();
            match backgrounds.get_mut(&endpoint.ext) {
                Some(b) if b.webview.id() == webview.id() && sender.top_level && endpoint.page => {
                    b.ready = true;
                    std::mem::take(&mut b.queue)
                },
                _ => return,
            }
        };
        // A background just started: tell it why, then hand it what waited for it.
        if let Some(reason) = self.installed.borrow_mut().remove(&endpoint.ext) {
            let details = json!({"reason": reason, "previousVersion": Value::Null});
            self.deliver(endpoint, json!({"type": "event", "name": "runtime.onInstalled", "args": [details]}).to_string(), None);
        } else if !self.started_once(&endpoint.ext) {
            self.deliver(endpoint, json!({"type": "event", "name": "runtime.onStartup", "args": []}).to_string(), None);
        }
        for payload in queue {
            self.deliver(endpoint, payload, None);
        }
    }

    fn started_once(&self, ext: &str) -> bool {
        thread_local!(static STARTED: RefCell<HashSet<String>> = RefCell::default());
        STARTED.with_borrow_mut(|started| !started.insert(ext.to_owned()))
    }

    fn background_endpoint(&self, ext: &str) -> Endpoint {
        let id = self.backgrounds.borrow()[ext].webview.id();
        Endpoint { webview: id, frame: id.into(), ext: ext.to_owned(), page: true }
    }

    /// Deliver, or queue for a background that is still starting.
    fn deliver_or_queue(&self, to: &Endpoint, payload: String) {
        {
            let mut backgrounds = self.backgrounds.borrow_mut();
            if let Some(b) = backgrounds.get_mut(&to.ext) {
                if b.webview.id() == to.webview && !b.ready {
                    b.queue.push(payload);
                    return;
                }
            }
        }
        self.deliver(to, payload, None);
    }

    fn page_contexts(&self, ext: &str) -> Vec<Endpoint> {
        self.contexts.borrow().iter().filter(|c| c.endpoint.ext == ext && c.endpoint.page).map(|c| c.endpoint.clone()).collect()
    }

    fn content_contexts(&self, ext: &str, tab: i64, frame: Option<i64>) -> Vec<Endpoint> {
        let Some((_, webview)) = self.webview_for_tab(tab) else {
            return vec![];
        };
        self.contexts
            .borrow()
            .iter()
            .filter(|c| c.endpoint.ext == ext && !c.endpoint.page && c.endpoint.webview == webview.id())
            .filter(|c| frame.is_none_or(|f| if f == 0 { c.top_level } else { frame_number(c.endpoint.frame) == f }))
            .map(|c| c.endpoint.clone())
            .collect()
    }

    fn send_with_replies(&self, from: &Endpoint, id: u64, mut message: Value, mut targets: Vec<Endpoint>, ext: &str, wake: bool) -> Option<Result<Value, String>> {
        let msg_id = self.next();
        message["msgId"] = json!(msg_id);
        let payload = message.to_string();
        // A suspended background still receives runtime messages: start it.
        if wake && !targets.iter().any(|t| self.is_background(t.webview)) && self.start_background(ext) && !self.is_background(from.webview) {
            targets.push(self.background_endpoint(ext));
        }
        if targets.is_empty() {
            return Some(Err("Could not establish connection. Receiving end does not exist.".into()));
        }
        self.pending.borrow_mut().insert(msg_id, PendingReply { to: ReplyTo::Request(from.clone(), id), outstanding: targets.len(), deadline: Instant::now() + REPLY_TIMEOUT, results: vec![], mv2_results: false });
        super::wake_after(REPLY_TIMEOUT + Duration::from_millis(10));
        let absent = json!({"api": "runtime.noReply", "args": [msg_id]}).to_string();
        for target in targets {
            let queued = {
                let mut backgrounds = self.backgrounds.borrow_mut();
                match backgrounds.get_mut(&target.ext) {
                    Some(b) if b.webview.id() == target.webview && !b.ready => {
                        b.queue.push(payload.clone());
                        true
                    },
                    _ => false,
                }
            };
            if !queued {
                self.deliver(&target, payload.clone(), Some(absent.clone()));
            }
        }
        None
    }

    fn reply(&self, msg_id: u64, value: Value, has_value: bool, error: Option<&str>) {
        let Some(pending) = self.pending.borrow_mut().remove(&msg_id) else {
            return;
        };
        if let ReplyTo::Request(to, id) = pending.to {
            let result = match error {
                Some(error) => Err(error.to_owned()),
                None if has_value => Ok(value),
                None => Ok(Value::Null),
            };
            self.respond(&to, id, result);
        }
    }

    fn no_reply(&self, msg_id: u64) {
        let done = {
            let mut pending = self.pending.borrow_mut();
            let Some(p) = pending.get_mut(&msg_id) else { return };
            p.outstanding = p.outstanding.saturating_sub(1);
            p.outstanding == 0
        };
        if done {
            self.finish_pending(msg_id);
        }
    }

    fn finish_pending(&self, msg_id: u64) {
        let Some(pending) = self.pending.borrow_mut().remove(&msg_id) else {
            return;
        };
        match pending.to {
            ReplyTo::Request(to, id) => {
                let result = if pending.mv2_results {
                    json!(pending.results.iter().map(|r| r["result"].clone()).collect::<Vec<_>>())
                } else if !pending.results.is_empty() {
                    Value::Array(pending.results)
                } else {
                    Value::Null
                };
                self.respond(&to, id, Ok(result));
            },
            ReplyTo::WebRequest(request) => self.web_request_response(request, &Value::Null),
            ReplyTo::ResponseHeaders(request) => self.response_headers_answer(request, &Value::Null),
        }
    }

    fn expire_replies(&self) {
        let now = Instant::now();
        let expired: Vec<u64> = self.pending.borrow().iter().filter(|(_, p)| p.deadline <= now).map(|(id, _)| *id).collect();
        for id in expired {
            self.finish_pending(id);
        }
    }

    fn disconnect_port(&self, port_id: &str, from: &Endpoint) {
        let mut ports = self.ports.borrow_mut();
        let Some(port) = ports.get_mut(port_id) else { return };
        let payload = json!({"type": "portDisconnect", "portId": port_id}).to_string();
        let notify = if port.opener == *from {
            let others = std::mem::take(&mut port.others);
            ports.remove(port_id);
            others
        } else {
            port.others.retain(|o| o != from);
            if port.others.is_empty() {
                let opener = port.opener.clone();
                ports.remove(port_id);
                vec![opener]
            } else {
                vec![]
            }
        };
        drop(ports);
        for endpoint in notify {
            self.deliver(&endpoint, payload.clone(), None);
        }
    }

    fn disconnect_ports_of(&self, webview: WebViewId) {
        let affected: Vec<(String, Endpoint)> = self
            .ports
            .borrow()
            .iter()
            .flat_map(|(id, port)| {
                std::iter::once(&port.opener)
                    .chain(port.others.iter())
                    .filter(|e| e.webview == webview)
                    .map(|e| (id.clone(), e.clone()))
                    .collect::<Vec<_>>()
            })
            .collect();
        for (id, endpoint) in affected {
            self.disconnect_port(&id, &endpoint);
        }
    }

    // ---- storage ----

    fn storage_area(&self, ext: &str, area: &str) -> Map<String, Value> {
        let key = (ext.to_owned(), area.to_owned());
        if let Some(data) = self.storage.borrow().get(&key) {
            return data.clone();
        }
        let data = (area != "session")
            .then(|| super::with(|e| e.data_dir(ext).join(format!("storage-{area}.json"))))
            .flatten()
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        self.storage.borrow_mut().insert(key, data);
        self.storage_area(ext, area)
    }

    fn save_storage(&self, ext: &str, area: &str, data: Map<String, Value>) {
        if area != "session" {
            if let Some(dir) = super::with(|e| e.data_dir(ext)) {
                let _ = std::fs::create_dir_all(&dir);
                let tmp = dir.join(format!("storage-{area}.json.tmp"));
                if std::fs::write(&tmp, serde_json::to_vec(&data).unwrap_or_default()).is_ok() {
                    let _ = std::fs::rename(&tmp, dir.join(format!("storage-{area}.json")));
                }
            }
        }
        self.storage.borrow_mut().insert((ext.to_owned(), area.to_owned()), data);
    }

    // ---- tabs ----

    fn resolve_url(&self, ext: &str, url: &str) -> String {
        let base = super::with(|e| e.get(ext).map(Extension::base_url)).flatten().unwrap_or_default();
        Url::parse(&base).and_then(|b| b.join(url)).map(|u| u.to_string()).unwrap_or_else(|_| url.to_owned())
    }

    fn open_tab(&self, url: &str, active: bool, container: u32) -> Option<WebViewId> {
        let app = self.app()?;
        let window = app.focused_window().or_else(|| app.windows().first().cloned())?;
        let url = Url::parse(url).ok()?;
        let webview = window.create_toplevel_webview(app.clone(), TopLevelWebViewCreationRequest::InContainer(url, container));
        if active {
            window.activate_webview(webview.id());
        }
        Some(webview.id())
    }

    fn active_tab_id(&self) -> Option<i64> {
        let app = self.app()?;
        let window = app.focused_window().or_else(|| app.windows().first().cloned())?;
        let id = window.webview_collection().active_id()?;
        Some(self.tab_id(id))
    }

    fn tab_json_for(&self, webview_id: WebViewId) -> Value {
        let Some(app) = self.app() else { return Value::Null };
        let windows = app.windows();
        let focused = app.focused_window();
        for window in windows.iter() {
            let collection = window.webview_collection();
            let Some(index) = collection.index_of(webview_id) else { continue };
            let active = collection.active_id() == Some(webview_id);
            drop(collection);
            let webview = window.webview_by_id(webview_id);
            let is_focused = focused.as_ref().is_some_and(|f| Rc::ptr_eq(f, window));
            return self.tab_json(window, index, webview.as_ref(), webview_id, active, is_focused);
        }
        Value::Null
    }

    fn tab_json(&self, window: &ServoShellWindow, index: usize, webview: Option<&WebView>, id: WebViewId, active: bool, _focused: bool) -> Value {
        let url = webview.and_then(|w| w.url()).map(|u| u.to_string()).unwrap_or_default();
        let title = webview.and_then(|w| w.page_title()).unwrap_or_default();
        let status = match webview.map(|w| w.load_status()) {
            Some(LoadStatus::Complete) | None => "complete",
            _ => "loading",
        };
        let size = window.platform_window().rendering_context().size();
        json!({
            "id": self.tab_id(id), "index": index, "windowId": window.id().raw(), "active": active,
            "highlighted": active, "selected": active, "pinned": false, "audible": false, "discarded": webview.is_none(),
            "autoDiscardable": true, "incognito": window.is_private(), "url": url, "pendingUrl": Value::Null, "title": title,
            "status": status, "width": size.width, "height": size.height, "groupId": -1, "openerTabId": Value::Null,
            "mutedInfo": {"muted": false}, "frozen": false, "lastAccessed": now_ms(),
            "cookieStoreId": store_id(webview.map_or(0, |w| w.user_context_id())),
        })
    }

    fn query_tabs(&self, query: &Value, from: &Endpoint) -> Vec<Value> {
        let Some(app) = self.app() else { return vec![] };
        let focused = app.focused_window().or_else(|| app.windows().first().cloned());
        let url_patterns: Vec<servo::match_pattern::MatchPattern> = match &query["url"] {
            Value::String(p) => vec![p.clone()],
            Value::Array(ps) => ps.iter().filter_map(|p| p.as_str().map(str::to_owned)).collect(),
            _ => vec![],
        }
        .iter()
        .filter_map(|p| servo::match_pattern::MatchPattern::parse(p).ok())
        .collect();
        let _ = from;
        let mut tabs = vec![];
        for window in app.windows().iter() {
            let is_focused = focused.as_ref().is_some_and(|f| Rc::ptr_eq(f, window));
            if (query["currentWindow"].as_bool() == Some(true) || query["lastFocusedWindow"].as_bool() == Some(true)) && !is_focused {
                continue;
            }
            if query["windowId"].as_i64().is_some_and(|w| w >= 0 && w as u64 != window.id().raw()) || (query["windowId"].as_i64() == Some(-2) && !is_focused) {
                continue;
            }
            let active_id = window.webview_collection().active_id();
            for (index, id) in window.webview_ids().into_iter().enumerate() {
                let webview = window.webview_by_id(id);
                let tab = self.tab_json(window, index, webview.as_ref(), id, active_id == Some(id), is_focused);
                if query["active"].as_bool().is_some_and(|a| a != (active_id == Some(id))) ||
                    query["status"].as_str().is_some_and(|s| tab["status"] != s) ||
                    query["index"].as_i64().is_some_and(|i| i as usize != index) ||
                    query["title"].as_str().is_some_and(|t| !servo::match_pattern::glob_matches(t, tab["title"].as_str().unwrap_or_default())) ||
                    (!url_patterns.is_empty() && !Url::parse(tab["url"].as_str().unwrap_or_default()).is_ok_and(|u| url_patterns.iter().any(|p| p.matches(&u))))
                {
                    continue;
                }
                tabs.push(tab);
            }
        }
        tabs
    }

    fn windows_json(&self, populate: bool) -> Vec<Value> {
        let Some(app) = self.app() else { return vec![] };
        let focused = app.focused_window();
        app.windows()
            .iter()
            .map(|window| {
                let is_focused = focused.as_ref().is_some_and(|f| Rc::ptr_eq(f, window));
                let size = window.platform_window().rendering_context().size();
                let mut json = json!({"id": window.id().raw(), "focused": is_focused, "incognito": window.is_private(), "type": "normal", "state": "normal", "alwaysOnTop": false, "top": 0, "left": 0, "width": size.width, "height": size.height});
                if populate {
                    let active = window.webview_collection().active_id();
                    json["tabs"] = Value::Array(window.webview_ids().into_iter().enumerate().map(|(i, id)| self.tab_json(window, i, window.webview_by_id(id).as_ref(), id, active == Some(id), is_focused)).collect());
                }
                json
            })
            .collect()
    }

    // ---- scripting ----

    fn may_script(&self, ext: &str, webview: &WebView) -> bool {
        let Some(url) = webview.url() else { return false };
        super::with(|e| e.get(ext).is_some_and(|x| x.has_host_permission(&url) || x.has_permission("activeTab"))).unwrap_or(false)
    }

    fn execute_script(&self, endpoint: &Endpoint, api: &str, args: &[Value], id: u64) -> Option<Result<Value, String>> {
        let ext = endpoint.ext.as_str();
        let mv2 = api == "tabs.executeScript";
        let (tab, details) = if mv2 {
            (args.first().and_then(Value::as_i64).or_else(|| self.active_tab_id()), args.get(1).cloned().unwrap_or(Value::Null))
        } else {
            let d = args.first().cloned().unwrap_or(Value::Null);
            (d["target"]["tabId"].as_i64(), d)
        };
        let Some((_, webview)) = tab.and_then(|t| self.webview_for_tab(t)) else {
            return Some(Err("No tab with that id".into()));
        };
        if !self.may_script(ext, &webview) {
            return Some(Err("Cannot access contents of the page. Extension manifest must request permission to access the respective host.".into()));
        }
        let code = if let Some(func) = details["func"].as_str() {
            format!("({func})(...{})", serde_json::to_string(&details["args"].as_array().cloned().unwrap_or_default()).unwrap_or_else(|_| "[]".into()))
        } else if let Some(code) = details["code"].as_str() {
            code.to_owned()
        } else {
            let files: Vec<String> = match &details["files"] {
                Value::Array(files) => files.iter().filter_map(|f| f.as_str().map(str::to_owned)).collect(),
                _ => details["file"].as_str().map(|f| vec![f.to_owned()]).unwrap_or_default(),
            };
            let sources = super::with(|e| e.get(ext).map(|x| files.iter().map(|f| x.read(f).map(|b| String::from_utf8_lossy(&b).into_owned())).collect::<Option<Vec<_>>>())).flatten().flatten();
            match sources {
                Some(sources) => sources.join("\n;\n"),
                None => return Some(Err("Could not load file".into())),
            }
        };
        let all = details["allFrames"].as_bool().unwrap_or(false) || details["target"]["allFrames"].as_bool().unwrap_or(false);
        let main_world = details["world"].as_str() == Some("MAIN");
        let request_id = self.next();
        let frames = if all { self.content_contexts(ext, tab.unwrap_or(-1), None).len().max(1) } else { 1 };
        self.pending.borrow_mut().insert(request_id, PendingReply { to: ReplyTo::Request(endpoint.clone(), id), outstanding: frames, deadline: Instant::now() + Duration::from_secs(if all { 2 } else { 10 }), results: vec![], mv2_results: mv2 });
        webview.send_extension_command(
            if all { ExtensionTarget::AllFrames } else { ExtensionTarget::TopLevel },
            ExtensionCommand::Execute { ext_id: ext.to_owned(), main_world, code, request_id },
        );
        None
    }

    fn executed(&self, request_id: u64, result: Value, error: Option<String>, sender: &ExtensionSender) {
        let done = {
            let mut pending = self.pending.borrow_mut();
            let Some(p) = pending.get_mut(&request_id) else { return };
            if let Some(error) = &error {
                warn!("extensions: injected script failed: {error}");
            }
            p.results.push(json!({"frameId": if sender.top_level { 0 } else { frame_number(sender.frame) }, "result": result, "documentId": format!("{:?}", sender.frame)}));
            p.outstanding = p.outstanding.saturating_sub(1);
            p.outstanding == 0
        };
        if done {
            self.finish_pending(request_id);
        }
    }

    // ---- action ----

    fn action_view(&self, extension: &Extension, tab: Option<i64>) -> ActionView {
        let actions = self.actions.borrow();
        let state = actions.get(&extension.record.id);
        let get = |f: &dyn Fn(&ActionValues) -> Option<String>| {
            state.and_then(|s| tab.and_then(|t| s.tabs.get(&t)).and_then(f).or_else(|| f(&s.global)))
        };
        let decl = extension.manifest.action.as_ref();
        ActionView {
            title: get(&|v| v.title.clone()).or_else(|| decl.and_then(|d| d.default_title.clone())).unwrap_or_else(|| extension.name().to_owned()),
            badge_text: get(&|v| v.badge_text.clone()).unwrap_or_default(),
            badge_background: state.and_then(|s| tab.and_then(|t| s.tabs.get(&t)?.badge_background).or(s.global.badge_background)).unwrap_or([0x5b, 0x5b, 0x66, 255]),
            badge_text_color: state.and_then(|s| tab.and_then(|t| s.tabs.get(&t)?.badge_text_color).or(s.global.badge_text_color)).unwrap_or([255, 255, 255, 255]),
            popup: get(&|v| v.popup.clone()).or_else(|| decl.and_then(|d| d.default_popup.clone())),
            icon: get(&|v| v.icon.clone()).or_else(|| extension.icon_path(&decl.map(|d| d.default_icon.clone()).unwrap_or_default(), 32)),
            enabled: state.and_then(|s| tab.and_then(|t| s.tabs.get(&t)?.enabled).or(s.global.enabled)).unwrap_or(true),
        }
    }

    fn action_call(&self, ext: &str, method: &str, details: &Value) -> Option<Result<Value, String>> {
        let tab = details["tabId"].as_i64();
        let view = super::with(|e| e.get(ext).map(|x| self.action_view(x, tab))).flatten()?;
        if let Some(getter) = method.strip_prefix("get").filter(|_| method != "getUserSettings") {
            return Some(Ok(match getter {
                "BadgeText" => json!(view.badge_text),
                "BadgeBackgroundColor" => json!(view.badge_background),
                "BadgeTextColor" => json!(view.badge_text_color),
                "Title" => json!(view.title),
                "Popup" => json!(view.popup.map(|p| self.resolve_url(ext, &p)).unwrap_or_default()),
                _ => Value::Null,
            }));
        }
        match method {
            "getUserSettings" => return Some(Ok(json!({"isOnToolbar": super::with(|e| e.get(ext).is_some_and(|x| x.record.pinned)).unwrap_or(false)}))),
            "isEnabled" => return Some(Ok(json!(view.enabled))),
            "openPopup" => {
                crate::desktop::extensions_ui::request_popup(ext);
                return Some(Ok(Value::Null));
            },
            _ => {},
        }
        let mut actions = self.actions.borrow_mut();
        let state = actions.entry(ext.to_owned()).or_default();
        let values = match tab {
            Some(tab) => state.tabs.entry(tab).or_default(),
            None => &mut state.global,
        };
        match method {
            "setBadgeText" => values.badge_text = details["text"].as_str().map(str::to_owned),
            "setBadgeBackgroundColor" => values.badge_background = parse_color(&details["color"]),
            "setBadgeTextColor" => values.badge_text_color = parse_color(&details["color"]),
            "setTitle" => values.title = details["title"].as_str().map(str::to_owned),
            "setPopup" => values.popup = details["popup"].as_str().map(str::to_owned),
            "enable" | "show" => values.enabled = Some(true),
            "disable" | "hide" => values.enabled = Some(false),
            "setIcon" => {
                values.icon = match (&details["path"], &details["dataUrl"]) {
                    (Value::String(p), _) => Some(p.clone()),
                    (Value::Object(sizes), _) => sizes.iter().max_by_key(|(k, _)| k.parse::<u32>().unwrap_or(0)).and_then(|(_, v)| v.as_str().map(str::to_owned)),
                    (_, Value::String(d)) => Some(d.clone()),
                    (_, Value::Object(sizes)) => sizes.iter().max_by_key(|(k, _)| k.parse::<u32>().unwrap_or(0)).and_then(|(_, v)| v.as_str().map(str::to_owned)),
                    _ => values.icon.clone(),
                }
            },
            _ => return Some(Err(format!("action.{method} is not supported"))),
        }
        drop(actions);
        crate::desktop::extensions_ui::request_repaint();
        Some(Ok(Value::Null))
    }

    // ---- alarms ----

    fn fire_due_alarms(&self) {
        let now = now_ms();
        let mut due = vec![];
        {
            let mut alarms = self.alarms.borrow_mut();
            for alarm in alarms.iter_mut().filter(|a| a.scheduled <= now) {
                due.push((alarm.ext.clone(), alarm_json(alarm)));
                match alarm.period_minutes {
                    Some(period) => {
                        alarm.scheduled = now + period.max(0.5) * 60000.0;
                        super::wake_after(Duration::from_millis((period.max(0.5) * 60000.0) as u64 + 10));
                    },
                    None => alarm.scheduled = f64::INFINITY,
                }
            }
            alarms.retain(|a| a.scheduled.is_finite());
        }
        for (ext, alarm) in due {
            self.send_to_background(&ext, json!({"type": "event", "name": "alarms.onAlarm", "args": [alarm]}).to_string());
        }
    }

    // ---- declarativeNetRequest ----

    fn dnr_call(&self, ext: &str, method: &str, options: &Value) -> Result<Value, String> {
        let result = {
            let mut all = self.dnr.borrow_mut();
            let data_dir = super::with(|e| e.data_dir(ext)).unwrap_or_default();
            let state = all.entry(ext.to_owned()).or_insert_with(|| load_dnr_state(data_dir));
            let static_ids: Vec<(String, bool)> = super::with(|e| e.get(ext).map(|x| x.manifest.dnr_rulesets.iter().map(|r| (r.id.clone(), r.enabled)).collect())).flatten().unwrap_or_default();
            let enabled = state.enabled_rulesets.clone().unwrap_or_else(|| static_ids.iter().filter(|(_, e)| *e).map(|(id, _)| id.clone()).collect());
            let update_rules = |rules: &mut Vec<Value>, options: &Value| -> Result<(), String> {
                let remove: Vec<i64> = options["removeRuleIds"].as_array().map(|a| a.iter().filter_map(Value::as_i64).collect()).unwrap_or_default();
                rules.retain(|r| !r["id"].as_i64().is_some_and(|id| remove.contains(&id)));
                for rule in options["addRules"].as_array().cloned().unwrap_or_default() {
                    if rules.iter().any(|r| r["id"] == rule["id"]) {
                        return Err(format!("Rule with id {} does not have a unique ID.", rule["id"]));
                    }
                    rules.push(rule);
                }
                Ok(())
            };
            match method {
                "updateDynamicRules" => update_rules(&mut state.dynamic_rules, options).map(|_| Value::Null),
                "updateSessionRules" => update_rules(&mut state.session_rules, options).map(|_| Value::Null),
                "getDynamicRules" | "getSessionRules" => {
                    let rules = if method == "getDynamicRules" { &state.dynamic_rules } else { &state.session_rules };
                    let ids: Option<Vec<i64>> = options["ruleIds"].as_array().map(|a| a.iter().filter_map(Value::as_i64).collect());
                    Ok(Value::Array(rules.iter().filter(|r| ids.as_ref().is_none_or(|ids| r["id"].as_i64().is_some_and(|i| ids.contains(&i)))).cloned().collect()))
                },
                "getEnabledRulesets" => Ok(json!(enabled)),
                "updateEnabledRulesets" => {
                    let mut enabled = enabled;
                    let ids = |key: &str| -> Vec<String> { options[key].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()).unwrap_or_default() };
                    for id in ids("enableRulesetIds") {
                        if !static_ids.iter().any(|(s, _)| *s == id) {
                            return Err(format!("Invalid ruleset id: {id}."));
                        }
                    }
                    enabled.retain(|id| !ids("disableRulesetIds").contains(id));
                    for id in ids("enableRulesetIds") {
                        if !enabled.contains(&id) {
                            enabled.push(id);
                        }
                    }
                    state.enabled_rulesets = Some(enabled);
                    Ok(Value::Null)
                },
                "getAvailableStaticRuleCount" => Ok(json!(300000)),
                "isRegexSupported" => Ok(match net_dnr::is_regex_supported(options["regex"].as_str().unwrap_or_default()) {
                    Ok(()) => json!({"isSupported": true}),
                    Err(_) => json!({"isSupported": false, "reason": "syntaxError"}),
                }),
                "setExtensionActionOptions" | "updateStaticRules" => Ok(Value::Null),
                "getDisabledRuleIds" => Ok(json!([])),
                "getMatchedRules" => {
                    let rules: Vec<Value> = net_dnr_hook::matched_rules(ext).into_iter().map(|(ruleset, rule, tab, time)| json!({"rule": {"ruleId": rule, "rulesetId": ruleset}, "tabId": tab, "timeStamp": time})).collect();
                    Ok(json!({"rulesMatchedInfo": rules}))
                },
                "testMatchOutcome" => Ok(json!({"matchedRules": []})),
                _ => Err(format!("declarativeNetRequest.{method} is not supported")),
            }
        };
        if matches!(method, "updateDynamicRules" | "updateSessionRules" | "updateEnabledRulesets") && result.is_ok() {
            self.save_dnr_state(ext);
            if let Some(()) = super::with(|e| update_dnr(e)) {}
        }
        result
    }

    fn save_dnr_state(&self, ext: &str) {
        let all = self.dnr.borrow();
        let Some(state) = all.get(ext) else { return };
        if let Some(dir) = super::with(|e| e.data_dir(ext)) {
            let _ = std::fs::create_dir_all(&dir);
            let _ = std::fs::write(dir.join("dnr.json"), json!({"enabledRulesets": state.enabled_rulesets, "dynamicRules": state.dynamic_rules}).to_string());
        }
    }

    // ---- webRequest ----

    fn listen(&self, ext: &str, event: &str, filter: &Value, extra: &Value, lid: u64) {
        let Some(event) = event.strip_prefix("webRequest.") else { return };
        let urls = filter["urls"].as_array().map(|a| a.iter().filter_map(|u| u.as_str()).filter_map(|u| servo::match_pattern::MatchPattern::parse(u).ok()).collect()).unwrap_or_default();
        let types = filter["types"].as_array().map(|a| a.iter().filter_map(|t| t.as_str().map(str::to_owned)).collect());
        let blocking = extra.as_array().is_some_and(|a| a.iter().any(|v| v == "blocking"));
        let has_permission = super::with(|e| e.get(ext).is_some_and(|x| x.has_permission("webRequestBlocking"))).unwrap_or(false);
        self.web_request.borrow_mut().push(WebRequestListener { ext: ext.to_owned(), lid, event: event.to_owned(), urls, types, blocking: blocking && has_permission });
        self.sync_response_header_hook();
    }

    /// Net asks about response headers only while someone listens for them.
    fn sync_response_header_hook(&self) {
        let listening = self.web_request.borrow().iter().any(|l| l.event == "onHeadersReceived");
        net_dnr_hook::set_response_header_listeners(listening);
    }

    fn response_headers_answer(&self, request: u64, answer: &Value) {
        let Some((response, mut headers)) = self.held_responses.borrow_mut().remove(&request) else { return };
        let pending_left = self.pending.borrow_mut().remove(&request);
        if answer["cancel"].as_bool() == Some(true) {
            response.answer(true, None);
            return;
        }
        if let Some(changed) = answer["responseHeaders"].as_array() {
            headers = Some(changed.clone());
        }
        if let Some(mut pending) = pending_left {
            pending.outstanding = pending.outstanding.saturating_sub(1);
            if pending.outstanding > 0 {
                self.held_responses.borrow_mut().insert(request, (response, headers));
                self.pending.borrow_mut().insert(request, pending);
                return;
            }
        }
        response.answer(false, headers.as_deref().map(header_map));
    }

    fn web_request_response(&self, request: u64, response: &Value) {
        let Some(mut blocked) = self.blocked_loads.borrow_mut().remove(&request) else { return };
        // Several listeners may answer one request: the first cancel or redirect wins.
        let pending_left = self.pending.borrow_mut().remove(&request);
        let cancel = response["cancel"].as_bool() == Some(true);
        let redirect = response["redirectUrl"].as_str().and_then(|u| Url::parse(u).ok());
        if cancel {
            let url = load_url(&blocked.load);
            blocked.load.intercept(servo::WebResourceResponse::new(url)).cancel();
            return;
        }
        if let Some(redirect) = redirect.filter(|_| blocked.event == "onBeforeRequest") {
            serve_redirect(blocked.load, redirect);
            return;
        }
        if let Some(headers) = response["requestHeaders"].as_array().filter(|_| blocked.event == "onBeforeSendHeaders") {
            blocked.headers = Some(headers.clone());
        }
        if let Some(mut pending) = pending_left {
            pending.outstanding = pending.outstanding.saturating_sub(1);
            if pending.outstanding > 0 {
                self.blocked_loads.borrow_mut().insert(request, blocked);
                self.pending.borrow_mut().insert(request, pending);
                return;
            }
        }
        self.advance_web_request(request, blocked);
    }

    /// The listeners of `event` whose filter matches: per extension, their ids and whether any
    /// is blocking.
    fn web_request_listeners(&self, event: &str, url: &Url, kind: &str) -> Vec<(String, Vec<u64>, bool)> {
        let mut listeners: Vec<(String, Vec<u64>, bool)> = vec![];
        for l in self.web_request.borrow().iter() {
            if l.event != event ||
                !l.urls.iter().any(|p| p.matches(url)) ||
                !l.types.as_ref().is_none_or(|t| t.iter().any(|t| t == kind)) ||
                !super::with(|e| e.get(&l.ext).is_some_and(|x| x.has_host_permission(url))).unwrap_or(false)
            {
                continue;
            }
            match listeners.iter_mut().find(|(ext, ..)| *ext == l.ext) {
                Some((_, lids, blocking)) => {
                    lids.push(l.lid);
                    *blocking |= l.blocking;
                },
                None => listeners.push((l.ext.clone(), vec![l.lid], l.blocking)),
            }
        }
        listeners
    }

    /// Fire `event` for a load. Returns it back when no blocking listener holds it.
    fn fire_web_request(&self, request: u64, mut blocked: BlockedLoad, event: &'static str) -> Option<BlockedLoad> {
        let url = load_url(&blocked.load);
        let kind = blocked.details["type"].as_str().unwrap_or_default().to_owned();
        let listeners = self.web_request_listeners(event, &url, &kind);
        if listeners.is_empty() {
            return Some(blocked);
        }
        let mut details = blocked.details.clone();
        details["timeStamp"] = json!(now_ms());
        if event != "onBeforeRequest" {
            details["requestHeaders"] = blocked.headers.clone().map(Value::Array).unwrap_or_else(|| header_list(&blocked.load.request().headers));
        }
        let name = format!("webRequest.{event}");
        let mut blocking = 0;
        for (ext, lids, is_blocking) in &listeners {
            // onSendHeaders is informational only, as in Chrome.
            let is_blocking = &(*is_blocking && event != "onSendHeaders");
            let payload = json!({"type": if *is_blocking { "webRequest" } else { "event" }, "requestId": request, "name": name, "args": [details], "details": details, "listeners": lids}).to_string();
            if self.send_to_background(ext, payload) {
                blocking += usize::from(*is_blocking);
            }
        }
        if blocking == 0 {
            return Some(blocked);
        }
        blocked.event = event;
        self.pending.borrow_mut().insert(request, PendingReply { to: ReplyTo::WebRequest(request), outstanding: blocking, deadline: Instant::now() + Duration::from_secs(2), results: vec![], mv2_results: false });
        super::wake_after(Duration::from_millis(2010));
        self.blocked_loads.borrow_mut().insert(request, blocked);
        None
    }

    /// Move a load that blocking listeners let through to its next event, or send it.
    fn advance_web_request(&self, request: u64, blocked: BlockedLoad) {
        let blocked = match blocked.event {
            "onBeforeRequest" => match self.fire_web_request(request, blocked, "onBeforeSendHeaders") {
                Some(blocked) => blocked,
                None => return,
            },
            _ => blocked,
        };
        let Some(blocked) = self.fire_web_request(request, blocked, "onSendHeaders") else {
            return;
        };
        let Some(headers) = blocked.headers else {
            return; // Dropping the load lets it go unchanged.
        };
        blocked.load.continue_with_headers(header_map(&headers));
    }

    // ---- cookies ----

    /// `cookies.get/getAll/set/remove` on the normal (non-private) cookie store, for URLs the
    /// extension has host permission for.
    // ponytail: synchronous IPC to the resource thread, and getAll needs a `url` or `domain`
    // (net has no "all cookies" query for the embedder); no `onChanged`, no private store.
    fn cookies_call(&self, ext: &str, api: &str, details: &Value) -> Result<Value, String> {
        let url = details["url"].as_str().map(str::to_owned).or_else(|| {
            details["domain"].as_str().map(|d| format!("https://{}/", d.trim_start_matches('.')))
        });
        let Some(url) = url.and_then(|u| Url::parse(&u).ok()) else {
            return if api == "cookies.getAll" { Ok(json!([])) } else { Err("No url given".into()) };
        };
        if !super::with(|e| e.get(ext).is_some_and(|x| x.has_host_permission(&url))).unwrap_or(false) {
            return Err(format!("No host permissions for cookies at url: \"{url}\"."));
        }
        let app = self.app().ok_or("no browser")?;
        let manager = app.servo().site_data_manager();
        let name = details["name"].as_str();
        // Every container is a cookie store ("container-N"); "0" is the default one.
        let store = match details["storeId"].as_str() {
            None => 0,
            Some(id) => container_from_store_id(id)
                .filter(|id| *id == 0 || crate::desktop::containers::container(*id).is_some())
                .ok_or_else(|| format!("Invalid cookie store id: \"{id}\""))?,
        };
        let to_json = |c: &cookie::Cookie<'static>| {
            json!({
                "name": c.name(), "value": c.value(),
                "domain": c.domain().map(str::to_owned).unwrap_or_else(|| url.host_str().unwrap_or_default().to_owned()),
                "hostOnly": c.domain().is_none(), "path": c.path().unwrap_or("/"),
                "secure": c.secure().unwrap_or(false), "httpOnly": c.http_only().unwrap_or(false),
                "sameSite": match c.same_site() { Some(cookie::SameSite::Strict) => "strict", Some(cookie::SameSite::Lax) => "lax", Some(cookie::SameSite::None) => "no_restriction", None => "unspecified" },
                "session": c.expires_datetime().is_none(),
                "expirationDate": c.expires_datetime().map(|t| t.unix_timestamp() as f64),
                "storeId": store_id(store),
            })
        };
        let cookies = || manager.cookies_for_url_in(store, url.clone(), servo::CookieSource::HTTP);
        match api {
            "cookies.get" => Ok(cookies().iter().find(|c| Some(c.name()) == name).map(to_json).unwrap_or(Value::Null)),
            "cookies.getAll" => Ok(Value::Array(cookies().iter().filter(|c| name.is_none_or(|n| n == c.name())).map(to_json).collect())),
            _ => {
                let name = name.unwrap_or_default().to_owned();
                let mut cookie = cookie::Cookie::new(name, details["value"].as_str().unwrap_or_default().to_owned());
                cookie.set_path(details["path"].as_str().unwrap_or("/").to_owned());
                if let Some(domain) = details["domain"].as_str() {
                    cookie.set_domain(domain.to_owned());
                }
                cookie.set_secure(details["secure"].as_bool());
                cookie.set_http_only(details["httpOnly"].as_bool());
                cookie.set_same_site(match details["sameSite"].as_str() {
                    Some("strict") => Some(cookie::SameSite::Strict),
                    Some("lax") => Some(cookie::SameSite::Lax),
                    Some("no_restriction") => Some(cookie::SameSite::None),
                    _ => None,
                });
                if api == "cookies.remove" {
                    manager.delete_cookie_in(store, url.clone(), cookie.name().to_owned());
                    return Ok(json!({"url": url.as_str(), "name": cookie.name(), "storeId": store_id(store)}));
                }
                if let Some(seconds) = details["expirationDate"].as_f64() {
                    if let Ok(time) = cookie::time::OffsetDateTime::from_unix_timestamp(seconds as i64) {
                        cookie.set_expires(time);
                    }
                }
                let result = to_json(&cookie);
                manager.set_cookie_for_url_in(store, url.clone(), cookie);
                Ok(result)
            },
        }
    }

    // ---- add-ons manager ----

    fn addons_call(&self, endpoint: &Endpoint, method: &str, args: &[Value], id: Option<u64>) -> Option<Result<Value, String>> {
        let arg_str = |i: usize| args.get(i).and_then(Value::as_str).unwrap_or_default().to_owned();
        match method {
            "list" => Some(Ok(addons_list())),
            "storeInstallEnabled" => Some(Ok(json!(servo::pref!(shell_extensions_store_install_enabled)))),
            "enable" | "disable" => {
                super::with(|e| e.set_enabled(&arg_str(0), method == "enable"));
                self.addons_changed();
                Some(Ok(Value::Null))
            },
            "remove" => {
                super::with(|e| e.remove(&arg_str(0)));
                self.addons_changed();
                Some(Ok(Value::Null))
            },
            "pin" | "unpin" => {
                super::with(|e| e.set_pinned(&arg_str(0), method == "pin"));
                crate::desktop::extensions_ui::request_repaint();
                Some(Ok(Value::Null))
            },
            "options" => {
                let url = super::with(|e| e.get(&arg_str(0)).and_then(|x| Some(format!("{}{}", x.base_url(), x.manifest.options_page.as_ref()?.trim_start_matches('/'))))).flatten();
                if let Some(url) = url {
                    self.open_tab(&url, true, 0);
                }
                Some(Ok(Value::Null))
            },
            "pickFile" => {
                let file = rfd::FileDialog::new().add_filter("Extension", &["crx", "xpi", "zip"]).pick_file();
                let Some(file) = file else { return Some(Ok(Value::Null)) };
                Some(std::fs::read(&file).map_err(|e| e.to_string()).and_then(|bytes| super::prepare_install(&bytes, Some(&file), None)).map(|p| self.stage(p)))
            },
            "fromBytes" => {
                use base64::Engine;
                let bytes = base64::prelude::BASE64_STANDARD.decode(arg_str(0)).map_err(|e| e.to_string());
                let name = arg_str(1);
                Some(bytes.and_then(|b| super::prepare_install(&b, Some(std::path::Path::new(&name)), None)).map(|p| self.stage(p)))
            },
            "pickFolder" => {
                let Some(dir) = rfd::FileDialog::new().pick_folder() else { return Some(Ok(Value::Null)) };
                Some(super::prepare_unpacked(&dir).map(|p| self.stage(p)))
            },
            "fromStore" => {
                if !servo::pref!(shell_extensions_store_install_enabled) {
                    return Some(Err("Installing from the Chrome Web Store is turned off (shell_extensions_store_install_enabled)".into()));
                }
                let Some(ext_id) = chrome_web_store_id(&arg_str(0)) else {
                    return Some(Err("Not a Chrome Web Store extension URL or ID".into()));
                };
                let url = format!("https://clients2.google.com/service/update2/crx?response=redirect&prodversion={}&acceptformat=crx2,crx3&x=id%3D{ext_id}%26uc", super::CHROMIUM_API_LEVEL);
                let (sender, receiver) = std::sync::mpsc::channel();
                let endpoint = endpoint.clone();
                let request = id?;
                let waker_id = ext_id.clone();
                std::thread::spawn(move || {
                    let result = servo::net_fetch_url(&url);
                    let _ = sender.send((request, endpoint, result.map(|mut b| { b.extend_from_slice(waker_id.as_bytes()); b })));
                    super::wake_after(Duration::ZERO);
                });
                self.downloads.borrow_mut().push(receiver);
                None
            },
            "commit" => {
                let token = args.first().and_then(Value::as_u64).unwrap_or(0);
                let staged = STAGED.with_borrow_mut(|s| s.remove(&token));
                let Some(pending) = staged else { return Some(Err("Nothing to install".into())) };
                let result = super::with(|e| e.commit(pending)).unwrap_or_else(|| Err("Extensions are unavailable without a profile directory".into()));
                self.addons_changed();
                Some(result.map(|id| json!(id)))
            },
            "cancel" => {
                STAGED.with_borrow_mut(|s| s.remove(&args.first().and_then(Value::as_u64).unwrap_or(0)));
                Some(Ok(Value::Null))
            },
            _ => Some(Err(format!("addons.{method} is not supported"))),
        }
    }

    fn stage(&self, pending: super::PendingInstall) -> Value {
        let token = self.next();
        let value = json!({"token": token, "id": pending.id, "name": pending.name, "permissions": pending.permissions});
        STAGED.with_borrow_mut(|s| s.insert(token, pending));
        value
    }

    fn finish_downloads(&self) {
        let mut done = vec![];
        self.downloads.borrow_mut().retain(|receiver| match receiver.try_recv() {
            Ok(result) => {
                done.push(result);
                false
            },
            Err(std::sync::mpsc::TryRecvError::Empty) => true,
            Err(_) => false,
        });
        for (request, endpoint, result) in done {
            let result = result.and_then(|mut bytes| {
                // The requested id rides at the end of the buffer.
                let id = String::from_utf8_lossy(&bytes.split_off(bytes.len().saturating_sub(32))).into_owned();
                super::prepare_install(&bytes, None, Some(&id)).map(|p| self.stage(p))
            });
            self.respond(&endpoint, request, result);
        }
    }

    fn addons_changed(&self) {
        self.broadcast_addons_event();
        crate::desktop::extensions_ui::request_repaint();
    }

    fn broadcast_addons_event(&self) {
        let payload = json!({"type": "event", "name": "addons.onChanged", "args": [addons_list()]}).to_string();
        let targets: Vec<Endpoint> = self.contexts.borrow().iter().filter(|c| c.endpoint.ext == ADDONS_PAGE_ID).map(|c| c.endpoint.clone()).collect();
        for target in targets {
            self.deliver(&target, payload.clone(), None);
        }
    }
}

thread_local! {
    static STAGED: RefCell<HashMap<u64, super::PendingInstall>> = RefCell::default();
}

/// APIs content scripts may call.
const CONTENT_APIS: &[&str] = &["runtime.hello", "runtime.ready", "runtime.sendMessage", "runtime.connect", "runtime.reply", "runtime.noReply", "port.", "storage.", "scripting.executed"];

fn frame_number(frame: BrowsingContextId) -> i64 {
    // Debug output is "(namespace,index)"; good enough as a stable per-session number.
    let text = format!("{frame:?}");
    let digits: String = text.chars().filter(|c| c.is_ascii_digit() || *c == ',').collect();
    let mut parts = digits.split(',').filter_map(|p| p.parse::<i64>().ok());
    let (a, b) = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    a * 100000 + b
}

fn alarm_json(alarm: &Alarm) -> Value {
    let mut json = json!({"name": alarm.name, "scheduledTime": alarm.scheduled});
    if let Some(period) = alarm.period_minutes {
        json["periodInMinutes"] = json!(period);
    }
    json
}

fn parse_color(value: &Value) -> Option<[u8; 4]> {
    match value {
        Value::Array(parts) => {
            let p: Vec<u8> = parts.iter().map(|v| v.as_u64().unwrap_or(0).min(255) as u8).collect();
            Some([*p.first()?, *p.get(1)?, *p.get(2)?, p.get(3).copied().unwrap_or(255)])
        },
        Value::String(s) => {
            let s = s.trim();
            if let Some(hex) = s.strip_prefix('#') {
                let hex = if hex.len() == 3 { hex.chars().flat_map(|c| [c, c]).collect() } else { hex.to_owned() };
                let n = u32::from_str_radix(&hex[..6.min(hex.len())], 16).ok()?;
                return Some([(n >> 16) as u8, (n >> 8) as u8, n as u8, 255]);
            }
            Some(match s.to_ascii_lowercase().as_str() {
                "red" => [255, 0, 0, 255],
                "green" => [0, 128, 0, 255],
                "blue" => [0, 0, 255, 255],
                "black" => [0, 0, 0, 255],
                "white" => [255, 255, 255, 255],
                "gray" | "grey" => [128, 128, 128, 255],
                "orange" => [255, 165, 0, 255],
                _ => {
                    let inner = s.strip_prefix("rgba(").or_else(|| s.strip_prefix("rgb("))?.trim_end_matches(')');
                    let p: Vec<f64> = inner.split(',').filter_map(|v| v.trim().parse().ok()).collect();
                    [*p.first()? as u8, *p.get(1)? as u8, *p.get(2)? as u8, (p.get(3).copied().unwrap_or(1.0) * 255.0) as u8]
                },
            })
        },
        _ => None,
    }
}

/// `storage.get` key selection: null for everything, a key, a list of keys, or an object of
/// defaults.
fn select_keys(data: &Map<String, Value>, keys: &Value) -> Map<String, Value> {
    match keys {
        Value::Null => data.clone(),
        Value::String(key) => data.get(key).map(|v| Map::from_iter([(key.clone(), v.clone())])).unwrap_or_default(),
        Value::Array(keys) => keys.iter().filter_map(Value::as_str).filter_map(|k| Some((k.to_owned(), data.get(k)?.clone()))).collect(),
        Value::Object(defaults) => defaults.iter().map(|(k, d)| (k.clone(), data.get(k).cloned().unwrap_or_else(|| d.clone()))).collect(),
        _ => Map::new(),
    }
}

/// A Chrome Web Store URL (`https://chromewebstore.google.com/detail/<name>/<id>`) or a bare id.
pub(crate) fn chrome_web_store_id(input: &str) -> Option<String> {
    input
        .split(|c: char| !c.is_ascii_alphanumeric())
        .find(|part| part.len() == 32 && part.bytes().all(|b| (b'a'..=b'p').contains(&b)))
        .map(str::to_owned)
}

fn addons_list() -> Value {
    super::with(|extensions| {
        Value::Array(
            extensions
                .list
                .iter()
                .map(|x| {
                    let icon = x.icon_path(&BTreeMap::new(), 48).and_then(|p| x.read(&p).map(|b| (p, b))).map(|(p, b)| {
                        use base64::Engine;
                        let mime = mime_guess::from_path(&p).first_or_octet_stream();
                        format!("data:{};base64,{}", mime.essence_str(), base64::prelude::BASE64_STANDARD.encode(b))
                    });
                    json!({
                        "id": x.record.id, "name": x.manifest.name, "version": x.manifest.version,
                        "description": x.manifest.description, "enabled": x.record.enabled, "pinned": x.record.pinned,
                        "source": x.record.source, "icon": icon, "hasOptions": x.manifest.options_page.is_some(),
                        "manifestVersion": x.manifest.manifest_version, "permissions": super::permission_warnings(&x.manifest),
                        "baseUrl": x.base_url(),
                    })
                })
                .collect(),
        )
    })
    .unwrap_or(json!([]))
}

fn load_dnr_state(data_dir: std::path::PathBuf) -> DnrState {
    let saved: Value = std::fs::read(data_dir.join("dnr.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(Value::Null);
    DnrState {
        enabled_rulesets: saved["enabledRulesets"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()),
        dynamic_rules: saved["dynamicRules"].as_array().cloned().unwrap_or_default(),
        session_rules: vec![],
    }
}

use servo::net_dnr;
use servo::net_dnr_hook;

/// Compile every enabled extension's DNR rules and hand them to the network layer. Static
/// rulesets are parsed once and cached by (extension, ruleset).
pub(crate) fn update_dnr(extensions: &Extensions) {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};
    static CACHE: Mutex<Option<HashMap<(String, String), Arc<net_dnr::Ruleset>>>> = Mutex::new(None);
    static GENERATION: AtomicU64 = AtomicU64::new(0);

    // Extension pages read hosts they have permission for across origins, as in Chrome.
    net_dnr_hook::set_host_access(
        extensions
            .enabled()
            .map(|e| {
                let patterns = e.manifest.host_permissions.iter().filter_map(|p| servo::match_pattern::MatchPattern::parse(p).ok());
                (format!("{}://{}", e.record.scheme, e.record.host), patterns.collect())
            })
            .filter(|(_, patterns): &(String, Vec<_>)| !patterns.is_empty())
            .collect(),
    );

    // Gather what to compile here; parse off the main thread, since 20k rules take ~50 ms.
    // Requests made meanwhile see the previous rules (none at startup), as with ADR-0002.
    let host = host();
    let mut plan = vec![];
    for extension in extensions.enabled() {
        let id = &extension.record.id;
        let mut all = host.dnr.borrow_mut();
        let state = all.entry(id.clone()).or_insert_with(|| load_dnr_state(extensions.data_dir(id)));
        let enabled: Vec<String> = state.enabled_rulesets.clone().unwrap_or_else(|| extension.manifest.dnr_rulesets.iter().filter(|r| r.enabled).map(|r| r.id.clone()).collect());
        let mut sources: Vec<(String, Option<std::path::PathBuf>, Option<String>)> = extension
            .manifest
            .dnr_rulesets
            .iter()
            .filter(|r| enabled.contains(&r.id))
            .map(|decl| (decl.id.clone(), Some(extension.record.dir.join(decl.path.trim_start_matches('/'))), None))
            .collect();
        for (name, rules) in [("_dynamic", &state.dynamic_rules), ("_session", &state.session_rules)] {
            if !rules.is_empty() {
                sources.push((name.to_owned(), None, Some(Value::Array(rules.clone()).to_string())));
            }
        }
        if let (false, Ok(base_url)) = (sources.is_empty(), Url::parse(&extension.base_url())) {
            plan.push((id.clone(), base_url, sources));
        }
    }
    let generation = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    if plan.is_empty() {
        net_dnr_hook::set_engine(None);
        return;
    }
    let _ = std::thread::Builder::new().name("ExtensionDNR".into()).spawn(move || {
        let mut engine_extensions = vec![];
        for (ext_id, base_url, sources) in plan {
            let mut rulesets = vec![];
            for (ruleset_id, path, inline) in sources {
                let key = (ext_id.clone(), ruleset_id.clone());
                let cached = path.is_some().then(|| CACHE.lock().unwrap().get_or_insert_default().get(&key).cloned()).flatten();
                let ruleset = match cached {
                    Some(ruleset) => Some(ruleset),
                    None => {
                        let json = match (&path, inline) {
                            (Some(path), _) => std::fs::read_to_string(path).ok(),
                            (None, inline) => inline,
                        };
                        match json.map(|json| net_dnr::Ruleset::parse(&json)) {
                            Some(Ok((ruleset, warnings))) => {
                                if !warnings.is_empty() {
                                    info!("extensions: {ext_id}/{ruleset_id}: {} rules skipped", warnings.len());
                                }
                                let ruleset = Arc::new(ruleset);
                                if path.is_some() {
                                    CACHE.lock().unwrap().get_or_insert_default().insert(key, ruleset.clone());
                                }
                                Some(ruleset)
                            },
                            Some(Err(error)) => {
                                warn!("extensions: {ext_id}/{ruleset_id}: {error}");
                                None
                            },
                            None => None,
                        }
                    },
                };
                if let Some(ruleset) = ruleset {
                    rulesets.push((ruleset_id, ruleset));
                }
            }
            if !rulesets.is_empty() {
                engine_extensions.push(net_dnr::ExtensionRules { ext_id, base_url, rulesets });
            }
        }
        if GENERATION.load(Ordering::SeqCst) == generation {
            net_dnr_hook::set_engine((!engine_extensions.is_empty()).then(|| net_dnr::Engine { extensions: engine_extensions }));
        }
        // Parsing leaves tens of MB of freed JSON in this thread's arena.
        servo_allocator::release_free_memory();
    });
}

// ---- webRequest interception (MV2) ----

/// webRequest's `[{name, value}]` header lists as a header map.
fn header_map(headers: &[Value]) -> headers::HeaderMap {
    let mut map = headers::HeaderMap::new();
    for header in headers {
        let name = headers::HeaderName::from_bytes(header["name"].as_str().unwrap_or_default().as_bytes());
        let value = headers::HeaderValue::from_str(header["value"].as_str().unwrap_or_default());
        if let (Ok(name), Ok(value)) = (name, value) {
            map.append(name, value);
        }
    }
    map
}

fn header_list(headers: &headers::HeaderMap) -> Value {
    headers.iter().map(|(n, v)| json!({"name": n.as_str(), "value": v.to_str().unwrap_or_default()})).collect()
}

/// Response headers arrived for a tab's load: run `webRequest.onHeadersReceived` listeners.
/// Dropping `response` (no blocking listener) leaves it unchanged.
pub(crate) fn headers_received(webview: &WebView, response: servo::ResponseHeaders) {
    let host = host();
    let url = response.request.url.clone().into_url();
    if servo::extensions::is_extension_scheme(url.scheme()) {
        return;
    }
    let kind = resource_type(response.request.destination, response.request.is_for_main_frame);
    let listeners = host.web_request_listeners("onHeadersReceived", &url, kind);
    if listeners.is_empty() {
        return;
    }
    // ponytail: a new requestId, not the one onBeforeRequest used for this request; net would
    // have to carry the id between the two hooks.
    let request = host.next();
    let details = json!({
        "requestId": request.to_string(), "url": url.as_str(), "method": response.request.method.as_str(),
        "frameId": if kind == "sub_frame" { request as i64 } else { 0 }, "parentFrameId": if kind == "sub_frame" { 0 } else { -1 },
        "tabId": host.tab_id(webview.id()), "type": kind, "timeStamp": now_ms(),
        "statusCode": response.status, "statusLine": format!("HTTP/1.1 {}", response.status),
        "responseHeaders": header_list(&response.headers),
        "documentUrl": response.request.referrer_url.as_ref().map(|u| u.as_str()),
        "originUrl": response.request.referrer_url.as_ref().map(|u| u.as_str()),
    });
    let mut blocking = 0;
    for (ext, lids, is_blocking) in &listeners {
        let payload = json!({"type": if *is_blocking { "webRequest" } else { "event" }, "requestId": request, "name": "webRequest.onHeadersReceived", "args": [details], "details": details, "listeners": lids}).to_string();
        if host.send_to_background(ext, payload) {
            blocking += usize::from(*is_blocking);
        }
    }
    if blocking == 0 {
        return;
    }
    host.pending.borrow_mut().insert(request, PendingReply { to: ReplyTo::ResponseHeaders(request), outstanding: blocking, deadline: Instant::now() + Duration::from_secs(2), results: vec![], mv2_results: false });
    super::wake_after(Duration::from_millis(2010));
    host.held_responses.borrow_mut().insert(request, (response, None));
}

fn load_url(load: &servo::WebResourceLoad) -> Url {
    load.request().url.clone().into_url()
}

fn serve_redirect(load: servo::WebResourceLoad, target: Url) {
    // Redirects to an extension's own resources (the usual uBlock Origin case) are served
    // directly; anything else is cancelled.
    // ponytail: Servo's interception cannot issue a real redirect; add one in net when needed.
    let body = super::with(|e| {
        e.enabled().find(|x| Some(x.record.host.as_str()) == target.host_str() && x.record.scheme == target.scheme()).and_then(|x| x.read(target.path()))
    })
    .flatten();
    let url = load_url(&load);
    match body {
        Some(body) => {
            let mut intercepted = load.intercept(servo::WebResourceResponse::new(url));
            intercepted.send_body_data(body);
            intercepted.finish();
        },
        None => load.intercept(servo::WebResourceResponse::new(url)).cancel(),
    }
}

fn resource_type(destination: servo::Destination, main_frame: bool) -> &'static str {
    use servo::Destination as D;
    match destination {
        D::Document if main_frame => "main_frame",
        D::Document | D::Frame | D::IFrame => "sub_frame",
        D::Script | D::Worker | D::SharedWorker | D::ServiceWorker | D::AudioWorklet | D::PaintWorklet => "script",
        D::Image => "image",
        D::Style => "stylesheet",
        D::Font => "font",
        D::Audio | D::Video | D::Track => "media",
        D::Object | D::Embed => "object",
        D::Report => "csp_report",
        D::None | D::Json => "xmlhttprequest",
        _ => "other",
    }
}

/// `load_web_resource` for tabs: run webRequest `onBeforeRequest`, `onBeforeSendHeaders` and
/// `onSendHeaders` listeners. Returns the load back when nothing holds or changes it.
pub(crate) fn web_request(webview: &WebView, load: servo::WebResourceLoad) -> Option<servo::WebResourceLoad> {
    let host = host();
    if host.web_request.borrow().is_empty() {
        return Some(load);
    }
    let url = load_url(&load);
    if servo::extensions::is_extension_scheme(url.scheme()) {
        return Some(load);
    }
    let kind = resource_type(load.request().destination, load.request().is_for_main_frame);
    let request = host.next();
    let tab_id = host.tab_id(webview.id());
    // Servo does not say which frame a request comes from: subresources are attributed to the
    // top frame, subframe documents get a frame id of their own under it.
    let (frame_id, parent_frame_id) = match kind {
        "main_frame" => (0, -1),
        "sub_frame" => (request as i64, 0),
        _ => (0, -1),
    };
    let details = json!({
        "requestId": request.to_string(), "url": url.as_str(), "method": load.request().method.as_str(),
        "frameId": frame_id, "parentFrameId": parent_frame_id, "tabId": tab_id,
        "type": kind, "timeStamp": now_ms(), "originUrl": load.request().referrer_url.as_ref().map(|u| u.as_str()),
        "documentUrl": load.request().referrer_url.as_ref().map(|u| u.as_str()),
        "initiator": load.request().referrer_url.as_ref().map(|u| u.origin().ascii_serialization().into_owned()),
    });
    let blocked = BlockedLoad { load, details, event: "onBeforeRequest", headers: None };
    let blocked = host.fire_web_request(request, blocked, "onBeforeRequest")?;
    let blocked = host.fire_web_request(request, blocked, "onBeforeSendHeaders")?;
    let blocked = host.fire_web_request(request, blocked, "onSendHeaders")?;
    Some(blocked.load)
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use url::Url;

    use super::{menu_item_applies, shortcut_matches};

    #[test]
    fn shortcuts() {
        use servo::Modifiers as M;
        let ctrl = if cfg!(target_os = "macos") { M::META } else { M::CONTROL };
        assert!(shortcut_matches("Ctrl+Shift+Y", "KeyY", ctrl | M::SHIFT));
        assert!(!shortcut_matches("Ctrl+Shift+Y", "KeyY", ctrl));
        assert!(!shortcut_matches("Ctrl+Shift+Y", "KeyU", ctrl | M::SHIFT));
        assert!(shortcut_matches("Alt+Comma", "Comma", M::ALT));
        assert!(shortcut_matches("Alt+Shift+1", "Digit1", M::ALT | M::SHIFT));
        assert!(shortcut_matches("MacCtrl+Up", "ArrowUp", M::CONTROL));
        assert!(!shortcut_matches("Alt+Comma", "Comma", M::ALT | M::SHIFT));
    }

    #[test]
    fn menu_items() {
        let page = Url::parse("https://example.com/a").unwrap();
        let link = Url::parse("https://other.org/x").unwrap();
        let plain = json!({"id": "a", "title": "A"});
        assert!(menu_item_applies(&plain, &["all", "page"], Some(&page), None));
        assert!(!menu_item_applies(&plain, &["all", "link"], Some(&page), Some(&link)));
        let links = json!({"id": "b", "contexts": ["link"], "targetUrlPatterns": ["https://other.org/*"]});
        assert!(menu_item_applies(&links, &["all", "link"], Some(&page), Some(&link)));
        let elsewhere = json!({"id": "c", "contexts": ["link"], "targetUrlPatterns": ["https://nope.net/*"]});
        assert!(!menu_item_applies(&elsewhere, &["all", "link"], Some(&page), Some(&link)));
        let doc = json!({"id": "d", "contexts": ["all"], "documentUrlPatterns": ["https://example.com/*"]});
        assert!(menu_item_applies(&doc, &["all", "page"], Some(&page), None));
        assert!(!menu_item_applies(&doc, &["all", "page"], Some(&link), None));
        assert!(!menu_item_applies(&json!({"id": "e", "parentId": "a"}), &["all", "page"], Some(&page), None));
        assert!(!menu_item_applies(&json!({"id": "f", "visible": false}), &["all", "page"], Some(&page), None));
    }
}
