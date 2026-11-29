/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Shared state and methods for desktop and EGL implementations.

use std::cell::{Cell, Ref, RefCell};
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use euclid::Rect;
#[cfg(all(
    feature = "gamepad",
    not(any(target_os = "android", target_env = "ohos"))
))]
use gilrs::Event;
use image::{DynamicImage, ImageFormat, RgbaImage};
#[cfg(all(
    any(coverage, llvm_pgo),
    any(target_os = "android", target_env = "ohos")
))]
use libc::c_char;
use log::{error, info, warn};
#[cfg(all(
    feature = "gamepad",
    not(any(target_os = "android", target_env = "ohos"))
))]
use servo::GamepadIndex;
use servo::{
    AllowOrDenyRequest, AuthenticationRequest, BluetoothDeviceSelectionRequest, CSSPixel,
    ConsoleLogLevel, CreateNewWebViewRequest, DeviceIntPoint, DeviceIntSize, DownloadId,
    DownloadRequest, DownloadUpdate, EmbedderControl, EmbedderControlId, EventLoopWaker,
    GenericSender, InputEvent, InputEventId, InputEventResult, JSValue, LoadStatus,
    PermissionRequest, PrefValue, Preferences, ScreenshotCaptureError, Servo, ServoDelegate,
    ServoError, UserContentManager, WebDriverCommandMsg, WebDriverJSResult, WebDriverLoadStatus,
    WebDriverLoadStatusMessage, WebDriverScriptCommand, WebDriverSenders, WebView, WebViewDelegate,
    WebViewId,
};
use url::Url;

#[cfg(all(
    feature = "gamepad",
    not(any(target_os = "android", target_env = "ohos"))
))]
pub(crate) use crate::desktop::gamepad::ServoshellGamepadDelegate;
use crate::downloads::Downloads;
use crate::prefs::{EXPERIMENTAL_PREFS, ServoShellPreferences};
use crate::session::{Session, SessionTab, SessionWindow};
use crate::webdriver::WebDriverEmbedderControls;
use crate::window::{
    PlatformWindow, ServoShellWindow, ServoShellWindowId, TopLevelWebViewCreationRequest,
};

#[cfg(all(
    any(coverage, llvm_pgo),
    any(target_os = "android", target_env = "ohos")
))]
unsafe extern "C" {
    fn __llvm_profile_set_filename(file: *const c_char);
    fn __llvm_profile_write_file();
}

#[derive(Default)]
pub struct WebViewCollection {
    /// List of top-level browsing contexts.
    /// Modified by EmbedderMsg::WebViewOpened and EmbedderMsg::WebViewClosed,
    /// and we exit if it ever becomes empty.
    webviews: HashMap<WebViewId, WebView>,

    /// The tabs of this window, in the order they are shown.
    tabs: Vec<Tab>,

    /// The [`WebView`] that is currently active. This is the [`WebView`] that is shown and has
    /// input focus.
    active_webview_id: Option<WebViewId>,

    /// Whether or not the active WebView in this collection has system focus.
    has_system_focus: bool,

    /// When each hidden [`WebView`] was hidden, for background tab unloading.
    hidden_since: HashMap<WebViewId, Instant>,

    /// Tabs that are being or have been unloaded.
    unload_state: HashMap<WebViewId, UnloadState>,

    /// Whether the window is fully occluded, minimized, on another Space or behind the lock
    /// screen. Its active [`WebView`] is then hidden like a background tab.
    occluded: bool,
}

#[derive(Clone, PartialEq)]
pub(crate) enum UnloadState {
    /// Waiting for the page to report whether it is safe to unload.
    Pending,
    /// The document was discarded; keep showing its title until the tab is activated.
    Unloaded(SessionTab),
}

#[derive(Clone)]
pub(crate) enum Tab {
    Live(WebViewId),
    /// A tab restored from the previous session. It gets a [`WebView`] and loads its page when
    /// it is first activated.
    Restored(SessionTab),
}

/// How long to wait after a change to the open tabs before saving the session.
const SESSION_SAVE_DELAY: Duration = Duration::from_secs(2);

/// How often to compare the process footprint against the tab memory budget, while there are
/// hidden tabs that could be unloaded.
const BUDGET_CHECK_INTERVAL: Duration = Duration::from_secs(15);

/// How often pages that jemalloc arenas freed but kept are handed back to the OS. Without a
/// background purge thread (not available on macOS) an arena purges only while it allocates,
/// so arenas of threads that went idle keep their dirty pages in the footprint indefinitely.
const PURGE_INTERVAL: Duration = Duration::from_secs(60);

/// Pages with edited form fields or playing media are never unloaded.
const UNLOAD_BUSY_CHECK: &str = "[...document.querySelectorAll('input,textarea')]\
    .some(e => e.value !== e.defaultValue) || \
    [...document.querySelectorAll('audio,video')].some(m => !m.paused)";

impl WebViewCollection {
    pub fn add(&mut self, webview: WebView) {
        let id = webview.id();
        self.tabs.push(Tab::Live(id));
        self.webviews.insert(id, webview);
    }

    /// Removes a webview from the collection by [`WebViewId`]. If the removed [`WebView`] was the
    /// active [`WebView`] then the tab that takes its place, or else the one before it, is
    /// activated, if it has a [`WebView`].
    pub fn remove(&mut self, id: WebViewId) -> Option<WebView> {
        let index = self.index_of(id);
        if let Some(index) = index {
            self.tabs.remove(index);
        }
        self.hidden_since.remove(&id);
        self.unload_state.remove(&id);
        let removed_webview = self.webviews.remove(&id);

        if self.active_webview_id == Some(id) {
            self.active_webview_id = None;
            let next = index.and_then(|index| self.tabs.get(index).or(self.tabs.last()));
            if let Some(Tab::Live(next)) = next.cloned() {
                self.activate_webview(next);
            }
        }

        removed_webview
    }

    /// Removes a [`Tab::Restored`] tab, returning what it would have loaded.
    pub(crate) fn remove_restored(&mut self, index: usize) -> Option<SessionTab> {
        match self.tabs.get(index) {
            Some(Tab::Restored(_)) => match self.tabs.remove(index) {
                Tab::Restored(saved) => Some(saved),
                Tab::Live(_) => None,
            },
            _ => None,
        }
    }

    pub(crate) fn tabs(&self) -> &[Tab] {
        &self.tabs
    }

    pub(crate) fn index_of(&self, id: WebViewId) -> Option<usize> {
        self.tabs
            .iter()
            .position(|tab| matches!(tab, Tab::Live(live) if *live == id))
    }

    /// Move the tab of a [`WebView`] to `index`, or to the end if `index` is past it. With
    /// `replace`, the tab at `index` is replaced instead.
    pub(crate) fn move_tab(&mut self, id: WebViewId, index: usize, replace: bool) {
        let Some(from) = self.index_of(id) else {
            return;
        };
        let tab = self.tabs.remove(from);
        let index = index.min(self.tabs.len());
        if replace && index < self.tabs.len() {
            self.tabs[index] = tab;
        } else {
            self.tabs.insert(index, tab);
        }
    }

    /// Turn the single tab of a freshly opened window into the saved tabs of `saved`, the
    /// selected one keeping the existing [`WebView`].
    pub(crate) fn restore_tabs(&mut self, saved: &SessionWindow) {
        let Some(Tab::Live(id)) = self.tabs.first().cloned() else {
            return;
        };
        self.tabs = saved
            .tabs
            .iter()
            .enumerate()
            .map(|(index, tab)| match index == saved.active {
                true => Tab::Live(id),
                false => Tab::Restored(tab.clone()),
            })
            .collect();
    }

    /// The URL and title of each tab, as they should be saved, and the index of the selected one.
    fn session_window(&self) -> SessionWindow {
        let mut window = SessionWindow::default();
        for tab in &self.tabs {
            let saved = match tab {
                Tab::Restored(saved) => Some(saved.clone()),
                Tab::Live(id) => self.saved_tab(*id),
            };
            if let Some(saved) = saved {
                if matches!(tab, Tab::Live(id) if self.active_webview_id == Some(*id)) {
                    window.active = window.tabs.len();
                }
                window.tabs.push(saved);
            }
        }
        window
    }

    /// What reopening or restoring the tab of a [`WebView`] should load.
    pub(crate) fn saved_tab(&self, id: WebViewId) -> Option<SessionTab> {
        if let Some(UnloadState::Unloaded(saved)) = self.unload_state.get(&id) {
            return Some(saved.clone());
        }
        let webview = self.webviews.get(&id)?;
        Some(
            SessionTab::new(&webview.url()?, webview.page_title())
                .in_container(webview.user_context_id()),
        )
    }

    pub fn get(&self, id: WebViewId) -> Option<&WebView> {
        self.webviews.get(&id)
    }

    pub fn active(&self) -> Option<&WebView> {
        self.active_webview_id.and_then(|id| self.webviews.get(&id))
    }

    pub fn active_id(&self) -> Option<WebViewId> {
        self.active_webview_id
    }

    /// Gets a reference to the last webview in tab order, if any.
    pub fn newest(&self) -> Option<&WebView> {
        self.all_in_creation_order()
            .last()
            .map(|(_, webview)| webview)
    }

    /// All [`WebView`]s, in tab order.
    pub fn all_in_creation_order(&self) -> impl Iterator<Item = (WebViewId, &WebView)> {
        self.tabs.iter().filter_map(move |tab| match tab {
            Tab::Live(id) => self.webviews.get(id).map(|webview| (*id, webview)),
            Tab::Restored(_) => None,
        })
    }

    /// Returns an iterator over all webview references (in arbitrary order).
    pub fn values(&self) -> impl Iterator<Item = &WebView> {
        self.webviews.values()
    }

    /// Returns true if the collection contains no tabs.
    pub fn is_empty(&self) -> bool {
        self.tabs.is_empty()
    }

    pub(crate) fn activate_webview(&mut self, id_to_activate: WebViewId) {
        assert!(self.webviews.contains_key(&id_to_activate));

        self.active_webview_id = Some(id_to_activate);
        let now = Instant::now();
        for webview_id in self.webviews.keys() {
            if id_to_activate == *webview_id {
                self.hidden_since.remove(webview_id);
            } else {
                self.hidden_since.entry(*webview_id).or_insert(now);
            }
        }
        let restore = matches!(
            self.unload_state.remove(&id_to_activate),
            Some(UnloadState::Unloaded(_))
        );
        for (webview_id, webview) in self.all_in_creation_order() {
            if id_to_activate == webview_id {
                if self.has_system_focus {
                    webview.set_focused(true);
                }
                if !self.occluded {
                    webview.show();
                }
                if restore {
                    // The unloaded document is one history entry back.
                    webview.go_back(1);
                }
            } else {
                if self.has_system_focus {
                    webview.set_focused(false);
                }
                webview.hide();
            }
        }
    }

    /// The title to show for an unloaded tab.
    pub(crate) fn unloaded_title(&self, id: WebViewId) -> Option<Option<String>> {
        match self.unload_state.get(&id) {
            Some(UnloadState::Unloaded(saved)) => Some(saved.title.clone()),
            _ => None,
        }
    }

    /// The least recently shown hidden tab that still holds a web page.
    fn oldest_loaded_hidden(&self) -> Option<(Instant, WebView)> {
        self.hidden_since
            .iter()
            .filter(|(id, _)| !self.unload_state.contains_key(id))
            .filter_map(|(id, since)| Some((*since, self.webviews.get(id)?.clone())))
            .filter(|(_, webview)| {
                webview
                    .url()
                    .is_some_and(|url| matches!(url.scheme(), "http" | "https"))
            })
            .min_by_key(|(since, _)| *since)
    }

    /// Hidden tabs past `after` that are not unloaded yet, plus the earliest future deadline.
    fn unload_candidates(&self, after: Duration) -> (Vec<WebView>, Option<Instant>) {
        let now = Instant::now();
        let mut due = Vec::new();
        let mut next: Option<Instant> = None;
        for (id, since) in &self.hidden_since {
            if self.unload_state.contains_key(id) {
                continue;
            }
            let deadline = *since + after;
            if deadline <= now {
                due.extend(self.webviews.get(id).cloned());
            } else {
                next = Some(next.map_or(deadline, |n| n.min(deadline)));
            }
        }
        (due, next)
    }

    pub(crate) fn occluded(&self) -> bool {
        self.occluded
    }

    /// Hide the active [`WebView`] while the window cannot be seen, as Firefox and Chrome do:
    /// rendering, rAF and the display link stop, timers are throttled and the page sees
    /// `visibilityState == "hidden"`. Audible media keeps playing. The tab is not added to
    /// `hidden_since`, so it is never unloaded for being occluded.
    pub(crate) fn set_occluded(&mut self, occluded: bool) {
        if std::mem::replace(&mut self.occluded, occluded) == occluded {
            return;
        }
        if let Some(active) = self.active() {
            if occluded {
                active.hide();
            } else {
                active.show();
            }
        }
    }

    pub(crate) fn set_focused(&mut self, focused: bool) {
        self.has_system_focus = focused;
        if let Some(active) = self.active() {
            active.set_focused(focused);
        }
    }
}

/// A command received via the user interacting with the user interface.
#[cfg_attr(any(target_os = "android", target_env = "ohos"), expect(dead_code))]
pub(crate) enum UserInterfaceCommand {
    Go(String),
    Back,
    Forward,
    Reload,
    ReloadAll,
    NewWebView,
    NewTabWithUrl(Url),
    CloseTab(usize),
    ActivateTab(usize),
    ReopenClosedTab,
    NewWindow(TopLevelWebViewCreationRequest),
    NewPrivateWindow,
    /// Open a tab in a container (contextual identity), with the new tab page when no URL.
    NewContainerTab(u32, Option<Url>),
    /// Clear history since a time (microseconds since the epoch; 0 for everything), with the
    /// cookies set since then; everything also clears site data and the cache. Every
    /// container is included, private windows are not.
    ClearRecentHistory(i64),
}

pub(crate) struct RunningAppState {
    /// The gamepad provider, used for handling gamepad events and set on each WebView.
    /// May be `None` if gamepad support is disabled or failed to initialize.
    #[cfg(all(
        feature = "gamepad",
        not(any(target_os = "android", target_env = "ohos"))
    ))]
    gamepad_delegate: Option<Rc<ServoshellGamepadDelegate>>,

    /// The [`WebDriverSenders`] used to reply to pending WebDriver requests.
    pub(crate) webdriver_senders: RefCell<WebDriverSenders>,

    /// When running in WebDriver mode, [`WebDriverEmbedderControls`] is a virtual container
    /// for all embedder controls. This overrides the normal behavior where these controls
    /// are shown in the GUI or not processed at all in headless mode.
    pub(crate) webdriver_embedder_controls: WebDriverEmbedderControls,

    /// A [`HashMap`] of pending WebDriver events. It is the WebDriver embedder's responsibility
    /// to inform the WebDriver server when the event has been fully handled. This map is used
    /// to report back to WebDriver when that happens.
    pub(crate) pending_webdriver_events: RefCell<HashMap<InputEventId, (WebViewId, Sender<()>)>>,

    /// A [`Receiver`] for receiving commands from a running WebDriver server, if WebDriver
    /// was enabled.
    pub(crate) webdriver_receiver: Option<Receiver<WebDriverCommandMsg>>,

    /// servoshell specific preferences created during startup of the application.
    pub(crate) servoshell_preferences: ServoShellPreferences,

    /// A handle to the Servo instance.
    pub(crate) servo: Servo,

    /// Whether or not the application has achieved stable image output. This is used
    /// for the `exit_after_stable_image` option.
    pub(crate) achieved_stable_image: Rc<Cell<bool>>,

    /// When the process footprint was last compared against the tab memory budget.
    last_budget_check: Cell<Option<Instant>>,

    /// Whether memory pressure was signalled since the footprint last exceeded the budget.
    memory_pressure_signalled: Cell<bool>,

    /// When to hand freed memory back to the OS after discarding pages.
    release_memory_at: Cell<Option<Instant>>,

    /// When to next return the allocator's dirty pages to the OS (see [`PURGE_INTERVAL`]).
    purge_at: Cell<Option<Instant>>,

    /// When to write the session file after the open tabs changed.
    save_session_at: Cell<Option<Instant>>,

    /// The session as last read or written, to skip writing it again unchanged.
    saved_session: RefCell<Option<Session>>,

    /// The [`UserContentManager`] for all `WebView`s created.
    pub(crate) user_content_manager: Rc<UserContentManager>,

    /// Whether or not program exit has been triggered. This means that all windows
    /// will be destroyed and shutdown will start at the end of the current event loop.
    exit_scheduled: Cell<bool>,

    /// Whether the user has enabled experimental preferences.
    experimental_preferences_enabled: Cell<bool>,

    /// The set of [`ServoShellWindow`]s that currently exist for this instance of servoshell.
    ///
    /// These are stored in creation order to ensure consistent focus behavior.
    // This is the last field of the struct to ensure that windows are dropped *after* all
    // other references to the relevant rendering contexts have been destroyed.
    // See https://github.com/servo/servo/issues/36711.
    windows: RefCell<Vec<Rc<ServoShellWindow>>>,

    /// The currently focused [`ServoShellWindow`], if one is focused.
    focused_window: RefCell<Option<Rc<ServoShellWindow>>>,

    /// The downloads of this session and the saved list.
    pub(crate) downloads: Rc<Downloads>,

    /// Whether accessibility is active in servoshell.
    ///
    /// Set by the platform via AccessKit, and forwarded to existing and new WebViews via
    /// [`WebView::set_accessibility_active()`], in [`Self::set_accessibility_active()`] and
    /// and [`ServoShellWindow::create_toplevel_webview()`].
    accessibility_active: Cell<bool>,
}

impl RunningAppState {
    pub(crate) fn new(
        servo: Servo,
        servoshell_preferences: ServoShellPreferences,
        event_loop_waker: Box<dyn EventLoopWaker>,
        user_content_manager: Rc<UserContentManager>,
        default_preferences: Preferences,
        #[cfg(all(
            feature = "gamepad",
            not(any(target_os = "android", target_env = "ohos"))
        ))]
        gamepad_delegate: Option<Rc<ServoshellGamepadDelegate>>,
    ) -> Self {
        let downloads = Downloads::new(
            servoshell_preferences.download_dir.clone(),
            servoshell_preferences.downloads_file.clone(),
        );
        servo.set_delegate(Rc::new(ServoShellServoDelegate(downloads.clone())));

        let webdriver_receiver = servoshell_preferences.webdriver_port.get().map(|port| {
            let (embedder_sender, embedder_receiver) = unbounded();
            webdriver_server::start_server(
                port,
                embedder_sender,
                event_loop_waker,
                default_preferences,
            );
            embedder_receiver
        });

        let experimental_preferences_enabled =
            Cell::new(servoshell_preferences.experimental_preferences_enabled);

        Self {
            windows: Default::default(),
            focused_window: Default::default(),
            #[cfg(all(
                feature = "gamepad",
                not(any(target_os = "android", target_env = "ohos"))
            ))]
            gamepad_delegate,
            webdriver_senders: RefCell::default(),
            webdriver_embedder_controls: Default::default(),
            pending_webdriver_events: Default::default(),
            webdriver_receiver,
            servoshell_preferences,
            servo,
            achieved_stable_image: Default::default(),
            last_budget_check: Default::default(),
            memory_pressure_signalled: Default::default(),
            release_memory_at: Default::default(),
            purge_at: Default::default(),
            save_session_at: Default::default(),
            saved_session: Default::default(),
            exit_scheduled: Default::default(),
            user_content_manager,
            experimental_preferences_enabled,
            accessibility_active: Cell::new(false),
            downloads,
        }
    }

    pub(crate) fn open_window(
        self: &Rc<Self>,
        platform_window: Rc<dyn PlatformWindow>,
        creation_request: TopLevelWebViewCreationRequest,
        private: bool,
    ) -> Rc<ServoShellWindow> {
        let window = Rc::new(ServoShellWindow::new(platform_window.clone(), private));
        self.windows.borrow_mut().push(window.clone());
        window.create_and_activate_toplevel_webview(self.clone(), creation_request);

        // If the window already has platform focus, mark it as focused in our application state.
        if platform_window.has_platform_focus() {
            self.set_window_has_focus(window.clone(), true);
        }

        window
    }

    /// Open a window with the tabs of a saved one. Only the selected tab is loaded.
    pub(crate) fn open_restored_window(
        self: &Rc<Self>,
        platform_window: Rc<dyn PlatformWindow>,
        saved: &SessionWindow,
    ) {
        let active = &saved.tabs[saved.active];
        let url = active
            .url()
            .expect("Session::load only keeps tabs with valid URLs");
        let window = self.open_window(
            platform_window,
            TopLevelWebViewCreationRequest::InContainer(url, active.container),
            false,
        );
        window.webview_collection_mut().restore_tabs(saved);
        window.set_needs_update();
    }

    /// Read the session to restore, if restoring is enabled.
    pub(crate) fn load_session(&self) -> Option<Session> {
        let session = Session::load(self.servoshell_preferences.session_file.as_ref()?)?;
        *self.saved_session.borrow_mut() = Some(session.clone());
        Some(session)
    }

    /// Write the open tabs of all non-private windows to the session file, if they changed.
    fn save_session(&self) {
        let Some(path) = &self.servoshell_preferences.session_file else {
            return;
        };
        let session = Session {
            windows: self
                .windows
                .borrow()
                .iter()
                .filter(|window| !window.is_private())
                .map(|window| window.webview_collection().session_window())
                .filter(|window| !window.tabs.is_empty())
                .collect(),
        };
        if self.saved_session.borrow().as_ref() == Some(&session) {
            return;
        }
        if let Err(error) = session.save(path) {
            warn!("Could not save the session to {path:?}: {error}");
        }
        *self.saved_session.borrow_mut() = Some(session);
    }

    /// Save the session a moment after the open tabs changed, so that a burst of changes is
    /// written once. Returns when to check again, to schedule a wakeup.
    pub(crate) fn save_session_when_idle(&self) -> Option<Instant> {
        self.servoshell_preferences.session_file.as_ref()?;
        let changed = self.windows.borrow().iter().fold(false, |changed, window| {
            window.take_session_changed() | changed
        });
        if changed && self.save_session_at.get().is_none() {
            self.save_session_at
                .set(Some(Instant::now() + SESSION_SAVE_DELAY));
        }
        let at = self.save_session_at.get()?;
        if Instant::now() < at {
            return Some(at);
        }
        self.save_session_at.set(None);
        self.save_session();
        None
    }

    pub(crate) fn windows<'a>(&'a self) -> Ref<'a, Vec<Rc<ServoShellWindow>>> {
        self.windows.borrow()
    }

    pub(crate) fn focused_window(&self) -> Option<Rc<ServoShellWindow>> {
        self.focused_window.borrow().clone()
    }

    pub(crate) fn set_window_has_focus(&self, window: Rc<ServoShellWindow>, has_focus: bool) {
        let mut focused_window = self.focused_window.borrow_mut();

        // If another window had focus before and this new window is gaining it, then
        // ensure that the old window is explicitly unfocused.
        if let Some(previously_focused_window) = &*focused_window &&
            !Rc::ptr_eq(previously_focused_window, &window) &&
            has_focus
        {
            previously_focused_window
                .webview_collection_mut()
                .set_focused(false);
        }

        window.webview_collection_mut().set_focused(has_focus);

        if let Some(previously_focused_window) = &*focused_window &&
            Rc::ptr_eq(previously_focused_window, &window) &&
            !has_focus
        {
            *focused_window = None;
        } else if has_focus {
            *focused_window = Some(window);
        }
    }

    pub(crate) fn window(&self, id: ServoShellWindowId) -> Option<Rc<ServoShellWindow>> {
        self.windows
            .borrow()
            .iter()
            .find(|window| window.id() == id)
            .cloned()
    }

    pub(crate) fn webview_by_id(&self, webview_id: WebViewId) -> Option<WebView> {
        self.windows()
            .iter()
            .find_map(|window| window.webview_by_id(webview_id))
    }

    pub(crate) fn webdriver_receiver(&self) -> Option<&Receiver<WebDriverCommandMsg>> {
        self.webdriver_receiver.as_ref()
    }

    pub(crate) fn servo(&self) -> &Servo {
        &self.servo
    }

    #[cfg(all(
        feature = "gamepad",
        not(any(target_os = "android", target_env = "ohos"))
    ))]
    pub(crate) fn gamepad_delegate(&self) -> Option<Rc<ServoshellGamepadDelegate>> {
        self.gamepad_delegate.clone()
    }

    /// Discard the documents of background tabs that were hidden longer than the configured
    /// limit, or, while the process is over its memory budget, of the least recently shown
    /// hidden tab, once signalling memory pressure did not bring it back under the budget.
    /// Returns when to check again, to schedule a wakeup.
    pub(crate) fn unload_idle_tabs(&self) -> Option<Instant> {
        let mut next: Option<Instant> = None;
        let mut earliest = |deadline: Option<Instant>| {
            if let Some(deadline) = deadline {
                next = Some(next.map_or(deadline, |n| n.min(deadline)));
            }
        };
        let windows: Vec<_> = self.windows.borrow().iter().cloned().collect();

        let now = Instant::now();
        match self.purge_at.get() {
            Some(at) if now < at => earliest(Some(at)),
            due => {
                if due.is_some() {
                    servo_allocator::release_free_memory();
                }
                self.purge_at.set(Some(now + PURGE_INTERVAL));
                earliest(Some(now + PURGE_INTERVAL));
            },
        }

        if let Some(at) = self.release_memory_at.get() {
            if Instant::now() >= at {
                self.release_memory_at.set(None);
                self.servo.notify_memory_pressure();
            } else {
                earliest(Some(at));
            }
        }

        if let Some(after) = crate::prefs::unload_tabs_after() {
            for window in &windows {
                let (due, window_next) = window.webview_collection().unload_candidates(after);
                earliest(window_next);
                for webview in due {
                    Self::start_unload(window, webview);
                }
            }
        }

        if let Some(budget) = crate::prefs::tab_memory_budget() {
            let oldest = windows
                .iter()
                .filter_map(|window| {
                    let (since, webview) = window.webview_collection().oldest_loaded_hidden()?;
                    Some((since, window, webview))
                })
                .min_by_key(|(since, ..)| *since);
            if let Some((_, window, webview)) = oldest {
                let now = Instant::now();
                let check_due = self
                    .last_budget_check
                    .get()
                    .is_none_or(|last| now >= last + BUDGET_CHECK_INTERVAL);
                if check_due {
                    self.last_budget_check.set(Some(now));
                    if crate::memory::footprint().is_none_or(|footprint| footprint <= budget) {
                        self.memory_pressure_signalled.set(false);
                    } else if !self.memory_pressure_signalled.replace(true) {
                        info!("Over the {budget} byte memory budget; signalling memory pressure");
                        self.servo.notify_memory_pressure();
                    } else {
                        info!("Over the {budget} byte memory budget; unloading a background tab");
                        Self::start_unload(window, webview);
                    }
                }
                earliest(
                    self.last_budget_check
                        .get()
                        .map(|last| last + BUDGET_CHECK_INTERVAL),
                );
            }
        }
        next
    }

    /// Ask the page whether it is safe to discard, then navigate it to about:blank.
    fn start_unload(window: &Rc<ServoShellWindow>, webview: WebView) {
        if !webview
            .url()
            .is_some_and(|url| matches!(url.scheme(), "http" | "https"))
        {
            return;
        }
        let id = webview.id();
        window
            .webview_collection_mut()
            .unload_state
            .insert(id, UnloadState::Pending);
        let weak_window: Weak<ServoShellWindow> = Rc::downgrade(window);
        let target = webview.clone();
        webview.evaluate_javascript(UNLOAD_BUSY_CHECK, move |result| {
            let Some(window) = weak_window.upgrade() else {
                return;
            };
            let mut collection = window.webview_collection_mut();
            if collection.unload_state.get(&id) != Some(&UnloadState::Pending) {
                return;
            }
            if matches!(result, Ok(JSValue::Boolean(false))) {
                let saved = target
                    .url()
                    .map(|url| {
                        SessionTab::new(&url, target.page_title())
                            .in_container(target.user_context_id())
                    });
                let Some(saved) = saved else {
                    collection.unload_state.remove(&id);
                    return;
                };
                collection
                    .unload_state
                    .insert(id, UnloadState::Unloaded(saved));
                drop(collection);
                target.load(Url::parse("about:blank").expect("about:blank is valid"));
            } else {
                collection.unload_state.remove(&id);
                collection.hidden_since.insert(id, Instant::now());
            }
        });
    }

    pub(crate) fn schedule_exit(&self) {
        // When explicitly required to shutdown, unset webdriver port
        // which allows normal shutdown.
        // Note that when not explicitly required to shutdown, we still keep Servo alive
        // when all tabs are closed when `webdriver_port` enabled, which is necessary
        // to run wpt test using servodriver.
        self.servoshell_preferences.webdriver_port.set(None);
        self.exit_scheduled.set(true);

        #[cfg(all(
            any(coverage, llvm_pgo),
            any(target_os = "android", target_env = "ohos")
        ))]
        {
            use std::ffi::CString;

            use crate::prefs::default_config_dir;

            let mut profile_path = default_config_dir().expect("Need a config dir");
            profile_path.push("profiles/");
            let filename = format!(
                "{}/profile-%h-%p.profraw",
                profile_path.to_str().expect("Should be unicode")
            );
            let c_filename = CString::new(filename).expect("Need a valid cstring");
            unsafe {
                __llvm_profile_set_filename(c_filename.as_ptr() as *const c_char);
                __llvm_profile_write_file()
            }
        }
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), expect(dead_code))]
    pub(crate) fn experimental_preferences_enabled(&self) -> bool {
        self.experimental_preferences_enabled.get()
    }

    #[cfg_attr(target_env = "ohos", expect(dead_code))]
    pub(crate) fn set_experimental_preferences_enabled(&self, new_value: bool) {
        let old_value = self.experimental_preferences_enabled.replace(new_value);
        if old_value == new_value {
            return;
        }
        for pref in EXPERIMENTAL_PREFS {
            self.servo.set_preference(pref, PrefValue::Bool(new_value));
        }
    }

    /// Close any [`ServoShellWindow`] that doesn't have an open [`WebView`].
    fn close_empty_windows(&self) {
        let closing =
            |window: &Rc<ServoShellWindow>| self.exit_scheduled.get() || window.should_close();
        let closing_all = {
            let windows = self.windows.borrow();
            !windows.is_empty() && windows.iter().all(closing)
        };
        // Save the windows that are closing because the application exits, so they come back
        // on the next start.
        if closing_all {
            self.save_session();
            self.save_session_at.set(None);
        }

        let mut move_focus = false;
        let mut closed_any = false;
        self.windows.borrow_mut().retain(|window| {
            if !closing(window) {
                return true;
            }
            closed_any = true;

            if let Some(focused_window) = self.focused_window() &&
                Rc::ptr_eq(window, &focused_window)
            {
                *self.focused_window.borrow_mut() = None;
                move_focus = !focused_window.platform_window().platform_manages_focus();
            }
            false
        });
        if closed_any && !closing_all && self.save_session_at.get().is_none() {
            self.save_session_at
                .set(Some(Instant::now() + SESSION_SAVE_DELAY));
        }

        // If the platform doesn't manage focus, then focus the most recently opened
        // window.
        if move_focus &&
            let Some(newly_focused_window) = self
                .windows()
                .iter()
                .rev()
                .find(|window| !window.platform_window().platform_manages_focus())
                .cloned()
        {
            self.set_window_has_focus(newly_focused_window, true);
        }
    }

    /// Spins the internal application event loop.
    ///
    /// - Notifies Servo about incoming gamepad events
    /// - Spin the Servo event loop, which will update Servo's embedding layer and trigger
    ///   delegate methods.
    ///
    /// Returns true if the event loop should continue spinning and false if it should exit.
    pub(crate) fn spin_event_loop(
        self: &Rc<Self>,
        create_platform_window: Option<&dyn Fn(Url) -> Rc<dyn PlatformWindow>>,
    ) -> bool {
        self.handle_webdriver_messages(create_platform_window);

        let jank_start = std::time::Instant::now();
        self.servo.spin_event_loop();
        #[cfg(not(any(target_os = "android", target_env = "ohos")))]
        crate::desktop::tracing::jank::log("S", &[jank_start], 8.0);
        self.downloads.after_spin(&self.windows.borrow());
        let jank_start = std::time::Instant::now();

        let mut places_changed = crate::places::get().is_some_and(|places| places.take_changed());
        #[cfg(not(any(target_os = "android", target_env = "ohos")))]
        {
            places_changed |= crate::content::take_changed();
            crate::content::import::apply_cookies(&self.servo);
        }
        for window in self.windows.borrow().iter() {
            if places_changed {
                window.set_needs_repaint();
            }
            window.update_and_request_repaint_if_necessary(self);
        }

        // We clone here to avoid a double borrow. User interface commands can update the list of windows.
        let windows: Vec<_> = self.windows.borrow().iter().cloned().collect();
        for window in windows {
            window.handle_interface_commands(self, create_platform_window);
        }
        #[cfg(not(any(target_os = "android", target_env = "ohos")))]
        crate::desktop::tracing::jank::log("G", &[jank_start], 8.0);

        if self.servoshell_preferences.exit_after_stable_image && self.achieved_stable_image.get() {
            self.schedule_exit();
        }

        self.unload_idle_tabs();

        #[cfg(not(any(target_os = "android", target_env = "ohos")))]
        crate::extensions::host::tick(self);

        self.close_empty_windows();

        // When no more windows are open, exit the application. Do not do this when
        // running WebDriver, which expects to keep running with no WebView open.
        if self.servoshell_preferences.webdriver_port.get().is_none() &&
            self.windows.borrow().is_empty()
        {
            self.schedule_exit()
        }

        !self.exit_scheduled.get()
    }

    fn maybe_window_for_webview(&self, webview: &WebView) -> Option<Rc<ServoShellWindow>> {
        // Look up the ServoShellWindow by RenderingContext. This method can be called while a
        // WebView is being constructed, which means that it may not fully be associated with a
        // ServoShellWindow yet.
        let rendering_context = webview.rendering_context();
        self.windows()
            .iter()
            .find(|window| {
                Rc::ptr_eq(
                    &window.platform_window().rendering_context(),
                    &rendering_context,
                )
            })
            .cloned()
    }

    pub(crate) fn window_for_webview(&self, webview: &WebView) -> Rc<ServoShellWindow> {
        self.maybe_window_for_webview(webview)
            .unwrap_or_else(|| panic!("Looking for unexpected WebView: {:?}", webview.id()))
    }

    /// The history store, unless `webview` is in a private window, which records nothing.
    fn places_for(&self, webview: &WebView) -> Option<&'static crate::places::Places> {
        crate::places::get().filter(|_| !self.window_for_webview(webview).is_private())
    }

    pub(crate) fn platform_window_for_webview(&self, webview: &WebView) -> Rc<dyn PlatformWindow> {
        self.window_for_webview(webview).platform_window()
    }

    /// If we are exiting after achieving a stable image or we want to save the display of the
    /// [`WebView`] to an image file, request a screenshot of the [`WebView`].
    fn maybe_request_screenshot(&self, webview: WebView) {
        let output_path = self.servoshell_preferences.output_image_path.clone();
        if !self.servoshell_preferences.exit_after_stable_image && output_path.is_none() {
            return;
        }

        // Never request more than a single screenshot for now.
        let achieved_stable_image = self.achieved_stable_image.clone();
        if achieved_stable_image.get() {
            return;
        }

        webview.take_screenshot(None, move |image| {
            achieved_stable_image.set(true);

            let Some(output_path) = output_path else {
                return;
            };

            let image = match image {
                Ok(image) => image,
                Err(error) => {
                    error!("Could not take screenshot: {error:?}");
                    return;
                },
            };

            let image_format = ImageFormat::from_path(&output_path).unwrap_or(ImageFormat::Png);
            if let Err(error) =
                DynamicImage::ImageRgba8(image).save_with_format(output_path, image_format)
            {
                error!("Failed to save screenshot: {error}.");
            }
        });
    }

    pub(crate) fn set_load_status_sender(
        &self,
        webview_id: WebViewId,
        sender: GenericSender<WebDriverLoadStatusMessage>,
    ) {
        self.webdriver_senders
            .borrow_mut()
            .load_status_senders
            .insert(webview_id, sender);
    }

    pub(crate) fn remove_load_status_sender(&self, webview_id: WebViewId) {
        self.webdriver_senders
            .borrow_mut()
            .load_status_senders
            .remove(&webview_id);
    }

    fn set_script_command_interrupt_sender(
        &self,
        sender: Option<GenericSender<WebDriverJSResult>>,
    ) {
        self.webdriver_senders
            .borrow_mut()
            .script_evaluation_interrupt_sender = sender;
    }

    pub(crate) fn handle_webdriver_input_event(
        &self,
        webview_id: WebViewId,
        input_event: InputEvent,
        response_sender: Option<Sender<()>>,
    ) {
        if let Some(webview) = self.webview_by_id(webview_id) {
            #[cfg(not(any(target_os = "android", target_env = "ohos")))]
            crate::desktop::tracing::jank::log("I", &[std::time::Instant::now()], 0.0);
            let event_id = webview.notify_input_event(input_event);
            if let Some(response_sender) = response_sender {
                self.pending_webdriver_events
                    .borrow_mut()
                    .insert(event_id, (webview_id, response_sender));
            }
        } else {
            error!("Could not find WebView ({webview_id:?}) for WebDriver event: {input_event:?}");
        };
    }

    pub(crate) fn handle_webdriver_screenshot(
        &self,
        webview_id: WebViewId,
        rect: Option<Rect<f32, CSSPixel>>,
        result_sender: Sender<Result<RgbaImage, ScreenshotCaptureError>>,
    ) {
        if let Some(webview) = self.webview_by_id(webview_id) {
            let rect = rect.map(|rect| rect.to_box2d().into());
            webview.take_screenshot(rect, move |result| {
                if let Err(error) = result_sender.send(result) {
                    warn!("Failed to send response to TakeScreenshot: {error}");
                }
            });
        } else if let Err(error) =
            result_sender.send(Err(ScreenshotCaptureError::WebViewDoesNotExist))
        {
            error!("Failed to send response to TakeScreenshot: {error}");
        }
    }

    pub(crate) fn handle_webdriver_script_command(&self, script_command: &WebDriverScriptCommand) {
        match script_command {
            WebDriverScriptCommand::ExecuteScriptWithCallback(_webview_id, response_sender) => {
                // Give embedder a chance to interrupt the script command.
                // Webdriver only handles 1 script command at a time, so we can
                // safely set a new interrupt sender and remove the previous one here.
                self.set_script_command_interrupt_sender(Some(response_sender.clone()));
            },
            _ => {
                self.set_script_command_interrupt_sender(None);
            },
        }
    }

    pub(crate) fn handle_webdriver_load_url(&self, webview_id: WebViewId, url: Url) {
        let Some(webview) = self.webview_by_id(webview_id) else {
            return;
        };

        self.platform_window_for_webview(&webview)
            .dismiss_embedder_controls_for_webview(webview_id);

        info!("Loading URL in webview {}: {}", webview_id, url);
        webview.load(url);
    }

    #[cfg(all(
        feature = "gamepad",
        not(any(target_os = "android", target_env = "ohos"))
    ))]
    pub(crate) fn handle_gamepad_events(
        &self,
        event: Event,
        gamepad_name: String,
        gamepad_index: GamepadIndex,
    ) {
        let Some(gamepad_delegate) = self.gamepad_delegate.as_ref() else {
            return;
        };
        let Some(active_webview) = self
            .focused_window()
            .and_then(|window| window.active_webview())
        else {
            return;
        };
        gamepad_delegate.handle_gamepad_events(event, gamepad_name, gamepad_index, active_webview);
    }

    /// Interrupt any ongoing WebDriver-based script evaluation.
    ///
    /// From <https://w3c.github.io/webdriver/#dfn-execute-a-function-body>:
    /// > The rules to execute a function body are as follows. The algorithm returns
    /// > an ECMAScript completion record.
    /// >
    /// > If at any point during the algorithm a user prompt appears, immediately return
    /// > Completion { Type: normal, Value: null, Target: empty }, but continue to run the
    /// >  other steps of this algorithm in parallel.
    fn interrupt_webdriver_script_evaluation(&self) {
        if let Some(sender) = &self
            .webdriver_senders
            .borrow()
            .script_evaluation_interrupt_sender
        {
            sender.send(Ok(JSValue::Null)).unwrap_or_else(|err| {
                info!(
                    "Notify dialog appear failed. Maybe the channel to webdriver is closed: {err}"
                );
            });
        }
    }

    #[cfg(not(any(target_os = "android", target_env = "ohos")))]
    pub(crate) fn set_accessibility_active(&self, active: bool) {
        let was_active = self.accessibility_active.replace(active);
        if active == was_active {
            return;
        }

        for window in self.windows().iter() {
            window.set_accessibility_active(active);
        }
    }

    pub(crate) fn accessibility_active(&self) -> bool {
        self.accessibility_active.get()
    }
}

impl WebViewDelegate for RunningAppState {
    fn screen_geometry(&self, webview: WebView) -> Option<servo::ScreenGeometry> {
        Some(self.platform_window_for_webview(&webview).screen_geometry())
    }

    fn notify_status_text_changed(&self, webview: WebView, _status: Option<String>) {
        self.window_for_webview(&webview).set_needs_update();
    }

    fn notify_find_result(&self, webview: WebView, result: Option<servo::FindResult>) {
        self.platform_window_for_webview(&webview)
            .notify_find_result(webview.clone(), result);
        self.window_for_webview(&webview).set_needs_update();
    }

    fn notify_history_changed(&self, webview: WebView, entries: Vec<Url>, current: usize) {
        self.window_for_webview(&webview).set_needs_update();
        if let Some(places) = self.places_for(&webview) &&
            let Some(url) = entries.get(current)
        {
            places.record_visit(webview.id(), url);
        }
    }

    fn notify_extension_message(
        &self,
        webview: WebView,
        sender: servo::extensions::ExtensionSender,
        payload: String,
    ) {
        #[cfg(not(any(target_os = "android", target_env = "ohos")))]
        crate::extensions::host::handle_message(webview, sender, payload);
    }

    fn load_web_resource(&self, webview: WebView, load: servo::WebResourceLoad) {
        #[cfg(not(any(target_os = "android", target_env = "ohos")))]
        drop(crate::extensions::host::web_request(&webview, load));
    }

    fn notify_response_headers(&self, webview: WebView, headers: servo::ResponseHeaders) {
        #[cfg(not(any(target_os = "android", target_env = "ohos")))]
        crate::extensions::host::headers_received(&webview, headers);
    }

    fn notify_page_title_changed(&self, webview: WebView, title: Option<String>) {
        #[cfg(not(any(target_os = "android", target_env = "ohos")))]
        crate::extensions::host::tab_updated(&webview, None, true);
        self.window_for_webview(&webview).set_needs_update();
        // While a page loads, its title can arrive before its URL does, so titles are taken
        // when the load completes and, after that, as the page changes them.
        if webview.load_status() == LoadStatus::Complete &&
            let Some(places) = self.places_for(&webview) &&
            let (Some(url), Some(title)) = (webview.url(), title)
        {
            places.set_title(&url, title);
        }
    }

    fn request_move_to(&self, webview: WebView, new_position: DeviceIntPoint) {
        self.platform_window_for_webview(&webview)
            .set_position(new_position);
    }

    fn request_resize_to(&self, webview: WebView, requested_outer_size: DeviceIntSize) {
        self.platform_window_for_webview(&webview)
            .request_resize(&webview, requested_outer_size);
    }

    fn request_authentication(
        &self,
        webview: WebView,
        authentication_request: AuthenticationRequest,
    ) {
        self.platform_window_for_webview(&webview)
            .show_http_authentication_dialog(webview.id(), authentication_request);
    }

    fn request_download(&self, webview: WebView, request: DownloadRequest) {
        #[cfg(not(any(target_os = "android", target_env = "ohos")))]
        let Some(request) = crate::content::pdf::intercept(&webview, request) else {
            return;
        };
        let private = self.window_for_webview(&webview).is_private();
        self.downloads.accept(request, private);
    }

    fn request_create_new(&self, parent_webview: WebView, request: CreateNewWebViewRequest) {
        let window = self.window_for_webview(&parent_webview);

        // When WebDriver wants to open a new WebView, do this in a new window. Normally, servoshell
        // throttles WebViews that are hidden, but WebDriver expects all opened WebViews to stay
        // active. Using a separate window ensures this.
        if self.servoshell_preferences.webdriver_port.get().is_some() {
            window.queue_user_interface_command(UserInterfaceCommand::NewWindow(
                TopLevelWebViewCreationRequest::WithCreateRequest(request),
            ));
            return;
        }

        let platform_window = window.platform_window();
        let webview = request
            .builder(platform_window.rendering_context())
            .user_context_id(parent_webview.user_context_id())
            .hidpi_scale_factor(platform_window.hidpi_scale_factor())
            .delegate(parent_webview.delegate())
            .build();

        if window.is_private() &&
            let Some(places) = crate::places::get()
        {
            places.mark_private(webview.id());
        }
        window.add_webview(webview.clone());
        window.activate_webview(webview.id());
    }

    fn notify_closed(&self, webview: WebView) {
        let webview_id = webview.id();
        #[cfg(not(any(target_os = "android", target_env = "ohos")))]
        crate::extensions::host::tab_removed(webview_id);
        #[cfg(not(any(target_os = "android", target_env = "ohos")))]
        crate::content::reader::forget(webview_id);
        self.pending_webdriver_events
            .borrow_mut()
            .retain(|_, (pending_webview_id, _)| *pending_webview_id != webview_id);
        if let Some(places) = crate::places::get() {
            places.forget_webview(webview_id);
        }
        self.window_for_webview(&webview).close_webview(webview_id)
    }

    fn notify_input_event_handled(
        &self,
        webview: WebView,
        id: InputEventId,
        result: InputEventResult,
    ) {
        self.platform_window_for_webview(&webview)
            .notify_input_event_handled(&webview, id, result);

        self.pending_webdriver_events.borrow_mut().remove(&id);
    }

    fn notify_cursor_changed(&self, webview: WebView, cursor: servo::Cursor) {
        self.platform_window_for_webview(&webview)
            .set_cursor(cursor);
    }

    fn notify_load_status_changed(&self, webview: WebView, status: LoadStatus) {
        #[cfg(not(any(target_os = "android", target_env = "ohos")))]
        crate::extensions::host::tab_updated(&webview, Some(status), false);
        #[cfg(not(any(target_os = "android", target_env = "ohos")))]
        crate::content::reader::load_status_changed(&webview, status);
        let window = self.window_for_webview(&webview);
        window.set_needs_update();

        // An unloaded tab has committed about:blank: free the page it replaced, which the
        // back-forward cache would otherwise keep alive.
        if status == LoadStatus::Complete &&
            webview
                .url()
                .is_some_and(|url| url.as_str() == "about:blank") &&
            window
                .webview_collection()
                .unloaded_title(webview.id())
                .is_some()
        {
            webview.discard_inactive_documents();
            // Give the discarded pipeline time to shut down before releasing its memory.
            self.release_memory_at
                .set(Some(Instant::now() + Duration::from_secs(10)));
        }

        if status == LoadStatus::Complete &&
            let Some(places) = self.places_for(&webview) &&
            let (Some(url), Some(title)) = (webview.url(), webview.page_title())
        {
            places.set_title(&url, title);
        }

        if matches!(status, LoadStatus::Complete | LoadStatus::Stopped) {
            self.maybe_request_screenshot(webview);
        }
    }

    fn notify_fullscreen_state_changed(&self, webview: WebView, fullscreen_state: bool) {
        self.platform_window_for_webview(&webview)
            .set_fullscreen(fullscreen_state);
    }

    fn show_bluetooth_device_dialog(
        &self,
        webview: WebView,
        request: BluetoothDeviceSelectionRequest,
    ) {
        self.platform_window_for_webview(&webview)
            .show_bluetooth_device_dialog(webview.id(), request);
    }

    fn request_permission(&self, webview: WebView, permission_request: PermissionRequest) {
        self.platform_window_for_webview(&webview)
            .show_permission_dialog(webview.id(), permission_request);
    }

    fn notify_new_frame_ready(&self, webview: WebView) {
        self.window_for_webview(&webview).set_needs_repaint();
    }

    fn show_embedder_control(&self, webview: WebView, embedder_control: EmbedderControl) {
        if self.servoshell_preferences.webdriver_port.get().is_some() {
            if matches!(&embedder_control, EmbedderControl::SimpleDialog(..)) {
                self.interrupt_webdriver_script_evaluation();

                // Dialogs block the page load, so need need to notify WebDriver
                if let Some(sender) = self
                    .webdriver_senders
                    .borrow_mut()
                    .load_status_senders
                    .get(&webview.id())
                {
                    let _ = sender.send(WebDriverLoadStatusMessage {
                        webview_id: webview.id(),
                        status: WebDriverLoadStatus::Blocked,
                    });
                };
            }

            self.webdriver_embedder_controls
                .show_embedder_control(webview.id(), embedder_control);
            return;
        }

        self.window_for_webview(&webview)
            .show_embedder_control(webview, embedder_control);
    }

    fn hide_embedder_control(&self, webview: WebView, embedder_control_id: EmbedderControlId) {
        if self.servoshell_preferences.webdriver_port.get().is_some() {
            self.webdriver_embedder_controls
                .hide_embedder_control(webview.id(), embedder_control_id);
            return;
        }

        self.window_for_webview(&webview)
            .hide_embedder_control(webview, embedder_control_id);
    }

    fn notify_favicon_changed(&self, webview: WebView) {
        if let Some(places) = self.places_for(&webview) &&
            let (Some(url), Some(favicon)) = (webview.url(), webview.favicon())
        {
            places.set_favicon(&url, &favicon);
        }
        self.window_for_webview(&webview)
            .notify_favicon_changed(webview);
    }

    fn notify_crashed(&self, webview: WebView, reason: String, backtrace: Option<String>) {
        self.platform_window_for_webview(&webview)
            .notify_crashed(webview, reason, backtrace);
    }

    fn show_console_message(&self, webview: WebView, level: ConsoleLogLevel, message: String) {
        self.platform_window_for_webview(&webview)
            .show_console_message(level, &message);
    }

    fn notify_accessibility_tree_update(
        &self,
        webview: WebView,
        tree_update: accesskit::TreeUpdate,
    ) {
        self.platform_window_for_webview(&webview)
            .notify_accessibility_tree_update(webview, tree_update);
    }
}

struct ServoShellServoDelegate(Rc<Downloads>);
impl ServoDelegate for ServoShellServoDelegate {
    fn notify_download_update(&self, id: DownloadId, update: DownloadUpdate) {
        #[cfg(not(any(target_os = "android", target_env = "ohos")))]
        if crate::content::pdf::update(id, &update) {
            return;
        }
        self.0.update(id, update);
    }

    fn notify_devtools_server_started(&self, port: u16, _token: String) {
        info!("Devtools Server running on port {port}");
    }

    fn request_devtools_connection(&self, request: AllowOrDenyRequest) {
        request.allow();
    }

    fn notify_error(&self, error: ServoError) {
        error!("Saw Servo error: {error:?}!");
    }

    fn show_console_message(&self, level: ConsoleLogLevel, message: String) {
        // For messages without a WebView context, apply platform-specific behavior
        #[cfg(not(any(target_os = "android", target_env = "ohos")))]
        println!("{message}");
        log::log!(level.into(), "{message}");
    }
}
