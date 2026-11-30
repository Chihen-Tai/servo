/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The menu bar, after Firefox's `browser/base/content/browser-menubar.inc.xhtml` (MPL-2.0).
//! The menus are defined once here; macOS shows them as the system menu bar
//! (`menubar_macos.rs`), other systems as an egui strip above the tabs while Alt is held or
//! after Alt is tapped, like Firefox's hidden menu bar.
//!
//! Every action reaches the winit event loop as [`AppEvent::Menu`] and runs in [`perform`] on
//! the focused window. Shortcuts keep going through the window's key handling: those that
//! `HeadedWindow::handle_intercepted_key_bindings` does not know are matched by
//! [`handle_shortcut`], and the editing, zoom and reload keys are left to egui and the page.

use std::rc::Rc;
use std::sync::LazyLock;

use keyboard_types::{Code, Key, KeyState, Location, Modifiers, NamedKey};
use servo::{InputEvent, KeyboardEvent, WebView};
use url::Url;
use winit::event_loop::EventLoopProxy;

use super::event_loop::AppEvent;
use super::headed_window::HeadedWindow;
use super::keyutils::{CMD_OR_ALT, CMD_OR_CONTROL};
use crate::places;
use crate::running_app_state::{RunningAppState, UserInterfaceCommand};
use crate::window::{ServoShellWindow, TopLevelWebViewCreationRequest};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    About,
    Settings,
    Hide,
    HideOthers,
    ShowAll,
    Quit,
    NewTab,
    NewWindow,
    NewPrivateWindow,
    OpenLocation,
    OpenFile,
    CloseTab,
    CloseWindow,
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
    SelectAll,
    Find,
    FindAgain,
    ZoomIn,
    ZoomOut,
    ActualSize,
    Reload,
    FullScreen,
    Back,
    Forward,
    Home,
    ClearLastHour,
    ClearToday,
    ClearEverything,
    ReopenClosedTab,
    BookmarkPage,
    Downloads,
    Memory,
    Minimize,
    WindowZoom,
    BringAllToFront,
    License,
}

impl Command {
    /// Keys that the focused text field or the page handle themselves; the menu leaves them be.
    fn handled_downstream(self) -> bool {
        use Command::*;
        matches!(
            self,
            Undo | Redo | Cut | Copy | Paste | SelectAll | ZoomIn | ZoomOut | ActualSize | Reload
        )
    }

    pub(crate) fn enabled(self, state: &MenuState) -> bool {
        use Command::*;
        match self {
            Back => state.can_go_back,
            Forward => state.can_go_forward,
            ReopenClosedTab => state.has_closed_tabs,
            CloseTab | Find | FindAgain | ZoomIn | ZoomOut | ActualSize | Reload | Home => {
                state.has_tab
            },
            BookmarkPage => state.bookmarkable,
            ClearLastHour | ClearToday | ClearEverything => state.has_places,
            _ => true,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Action {
    Command(Command),
    /// A history or bookmark entry.
    Open(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShortcutKey {
    Char(char),
    Named(NamedKey),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Shortcut {
    pub modifiers: Modifiers,
    pub key: ShortcutKey,
}

impl Shortcut {
    /// `Some(true)` on a matching key press, `None` on a matching release.
    fn test(&self, event: &keyboard_types::KeyboardEvent) -> Option<bool> {
        let matcher = super::headed_window::shortcut_matcher(event);
        match self.key {
            ShortcutKey::Char(key) => matcher.shortcut(self.modifiers, key, || true),
            ShortcutKey::Named(key) => matcher.shortcut(self.modifiers, Key::Named(key), || true),
        }
        .otherwise(|| false)
    }

    /// The shortcut as menus show it: "⇧⌘T" on macOS, "Ctrl+Shift+T" elsewhere.
    pub(crate) fn label(&self) -> String {
        let key = match self.key {
            ShortcutKey::Char(key) => key.to_ascii_uppercase().to_string(),
            ShortcutKey::Named(NamedKey::ArrowLeft) => if cfg!(target_os = "macos") {
                "←"
            } else {
                "Left"
            }
            .into(),
            ShortcutKey::Named(NamedKey::ArrowRight) => if cfg!(target_os = "macos") {
                "→"
            } else {
                "Right"
            }
            .into(),
            ShortcutKey::Named(key) => key.to_string(),
        };
        let has = |modifier| self.modifiers.contains(modifier);
        if cfg!(target_os = "macos") {
            [
                (Modifiers::CONTROL, "⌃"),
                (Modifiers::ALT, "⌥"),
                (Modifiers::SHIFT, "⇧"),
                (Modifiers::META, "⌘"),
            ]
            .into_iter()
            .filter(|(modifier, _)| has(*modifier))
            .map(|(_, symbol)| symbol)
            .chain([key.as_str()])
            .collect()
        } else {
            [
                (Modifiers::CONTROL, "Ctrl+"),
                (Modifiers::ALT, "Alt+"),
                (Modifiers::SHIFT, "Shift+"),
            ]
            .into_iter()
            .filter(|(modifier, _)| has(*modifier))
            .map(|(_, prefix)| prefix)
            .chain([key.as_str()])
            .collect()
        }
    }
}

pub(crate) enum Entry {
    Item {
        label: &'static str,
        command: Command,
        shortcut: Option<Shortcut>,
    },
    Separator,
    Submenu(&'static str, Vec<Entry>),
    /// The most recent history entries.
    History,
    /// The most recent bookmarks.
    Bookmarks,
    /// macOS: the system's Services submenu.
    Services,
}

pub(crate) struct Menu {
    pub title: &'static str,
    pub entries: Vec<Entry>,
}

static MENUS: LazyLock<Vec<Menu>> = LazyLock::new(build);

pub(crate) fn menus() -> &'static [Menu] {
    &MENUS
}

fn build() -> Vec<Menu> {
    use Command::*;
    use Entry::Separator;

    let mac = cfg!(target_os = "macos");
    let chord = |modifiers, key| {
        Some(Shortcut {
            modifiers,
            key: ShortcutKey::Char(key),
        })
    };
    let named = |modifiers, key| {
        Some(Shortcut {
            modifiers,
            key: ShortcutKey::Named(key),
        })
    };
    let cmd = |key| chord(CMD_OR_CONTROL, key);
    let cmd_shift = |key| chord(CMD_OR_CONTROL | Modifiers::SHIFT, key);
    let item = |label, command, shortcut| Entry::Item {
        label,
        command,
        shortcut,
    };

    let mut menus = Vec::new();
    if mac {
        menus.push(Menu {
            title: "Ferrate",
            entries: vec![
                item("About Ferrate", About, None),
                Separator,
                item("Settings…", Settings, cmd(',')),
                Separator,
                Entry::Services,
                Separator,
                item("Hide Ferrate", Hide, cmd('H')),
                item(
                    "Hide Others",
                    HideOthers,
                    chord(Modifiers::META | Modifiers::ALT, 'H'),
                ),
                item("Show All", ShowAll, None),
                Separator,
                item("Quit Ferrate", Quit, cmd('Q')),
            ],
        });
    }

    let mut file = vec![
        item("New Tab", NewTab, cmd('T')),
        item("New Window", NewWindow, cmd('N')),
        item("New Private Window", NewPrivateWindow, cmd_shift('P')),
        item("Open Location…", OpenLocation, cmd('L')),
        item("Open File…", OpenFile, cmd('O')),
        item("Close Tab", CloseTab, cmd('W')),
        item("Close Window", CloseWindow, cmd_shift('W')),
    ];
    if !mac {
        file.push(Separator);
        let quit = if cfg!(target_os = "windows") {
            "Exit"
        } else {
            "Quit"
        };
        file.push(item(
            quit,
            Quit,
            if cfg!(target_os = "windows") {
                cmd_shift('Q')
            } else {
                cmd('Q')
            },
        ));
    }
    menus.push(Menu {
        title: "File",
        entries: file,
    });

    let redo = if cfg!(target_os = "windows") {
        cmd('Y')
    } else {
        cmd_shift('Z')
    };
    menus.push(Menu {
        title: "Edit",
        entries: vec![
            item("Undo", Undo, cmd('Z')),
            item("Redo", Redo, redo),
            Separator,
            item("Cut", Cut, cmd('X')),
            item("Copy", Copy, cmd('C')),
            item("Paste", Paste, cmd('V')),
            Separator,
            item("Select All", SelectAll, cmd('A')),
            Separator,
            item("Find in Page…", Find, cmd('F')),
            item("Find Again", FindAgain, cmd('G')),
        ],
    });

    let full_screen = if mac {
        item(
            "Enter Full Screen",
            FullScreen,
            chord(Modifiers::META | Modifiers::CONTROL, 'F'),
        )
    } else {
        item(
            "Full Screen",
            FullScreen,
            named(Modifiers::empty(), NamedKey::F11),
        )
    };
    menus.push(Menu {
        title: "View",
        entries: vec![
            Entry::Submenu(
                "Zoom",
                vec![
                    item("Zoom In", ZoomIn, cmd('+')),
                    item("Zoom Out", ZoomOut, cmd('-')),
                    Separator,
                    item("Actual Size", ActualSize, cmd('0')),
                ],
            ),
            Separator,
            item("Reload", Reload, cmd('R')),
            Separator,
            full_screen,
        ],
    });

    let (back, forward, home) = if mac {
        (cmd('['), cmd(']'), cmd_shift('H'))
    } else {
        (
            named(CMD_OR_ALT, NamedKey::ArrowLeft),
            named(CMD_OR_ALT, NamedKey::ArrowRight),
            named(Modifiers::ALT, NamedKey::Home),
        )
    };
    menus.push(Menu {
        title: "History",
        entries: vec![
            item("Back", Back, back),
            item("Forward", Forward, forward),
            item("Home", Home, home),
            Separator,
            Entry::Submenu(
                "Clear Recent History",
                vec![
                    item("Last Hour", ClearLastHour, None),
                    item("Today", ClearToday, None),
                    item("Everything", ClearEverything, None),
                ],
            ),
            item("Reopen Closed Tab", ReopenClosedTab, cmd_shift('T')),
            Entry::History,
        ],
    });

    menus.push(Menu {
        title: "Bookmarks",
        entries: vec![
            item("Bookmark Current Tab", BookmarkPage, cmd('D')),
            Entry::Bookmarks,
        ],
    });

    let mut tools = vec![item(
        "Downloads",
        Downloads,
        cmd_shift(if mac { 'J' } else { 'Y' }),
    )];
    if !mac {
        tools.push(item("Settings", Settings, None));
    }
    tools.push(Separator);
    tools.push(item("Memory Use", Memory, None));
    menus.push(Menu {
        title: "Tools",
        entries: tools,
    });

    if mac {
        menus.push(Menu {
            title: "Window",
            entries: vec![
                item("Minimize", Minimize, cmd('M')),
                item("Zoom", WindowZoom, None),
                Separator,
                item("Bring All to Front", BringAllToFront, None),
                Separator,
            ],
        });
    }

    menus.push(Menu {
        title: "Help",
        entries: vec![item("License", License, None)],
    });
    menus
}

/// What the menus need to know to enable items and fill the history and bookmark lists.
#[derive(Default)]
pub(crate) struct MenuState {
    has_tab: bool,
    can_go_back: bool,
    can_go_forward: bool,
    has_closed_tabs: bool,
    has_places: bool,
    bookmarkable: bool,
    pub bookmarked: bool,
    pub history: Vec<places::Entry>,
    pub bookmarks: Vec<places::Entry>,
}

impl MenuState {
    pub(crate) fn capture(window: Option<&ServoShellWindow>) -> Self {
        let webview = window.and_then(ServoShellWindow::active_webview);
        let url = webview.as_ref().and_then(WebView::url);
        let mut menu_state = MenuState {
            has_tab: webview.is_some(),
            can_go_back: webview.as_ref().is_some_and(WebView::can_go_back),
            can_go_forward: webview.as_ref().is_some_and(WebView::can_go_forward),
            has_closed_tabs: window.is_some_and(ServoShellWindow::has_closed_tabs),
            ..Default::default()
        };
        if let Some(places) = places::get() {
            let recordable = url.as_ref().filter(|url| places::recordable(url));
            menu_state.has_places = true;
            menu_state.bookmarkable = recordable.is_some();
            menu_state.bookmarked =
                recordable.is_some_and(|url| places.is_bookmarked(url.as_str()));
            let snapshot = places.snapshot();
            menu_state.history = snapshot.recent_history.clone();
            menu_state.bookmarks = snapshot.recent_bookmarks.clone();
        }
        menu_state
    }

    pub(crate) fn label(&self, label: &'static str, command: Command) -> &'static str {
        match command {
            Command::BookmarkPage if self.bookmarked => "Remove Bookmark",
            _ => label,
        }
    }
}

thread_local! {
    static PROXY: std::cell::OnceCell<EventLoopProxy<AppEvent>> = const { std::cell::OnceCell::new() };
}

/// Install the menu bar for a headed app. On macOS this builds the system menu bar.
pub(crate) fn install(proxy: EventLoopProxy<AppEvent>, state: &Rc<RunningAppState>) {
    PROXY.with(|cell| {
        let _ = cell.set(proxy);
    });
    #[cfg(target_os = "macos")]
    super::menubar_macos::install(Rc::downgrade(state));
    #[cfg(not(target_os = "macos"))]
    let _ = state;
}

pub(crate) fn send(action: Action) {
    PROXY.with(|proxy| {
        if let Some(proxy) = proxy.get() {
            let _ = proxy.send_event(AppEvent::Menu(action));
        }
    });
}

/// Run the menu command of a shortcut that the window's own key bindings did not handle.
pub(crate) fn handle_shortcut(event: &keyboard_types::KeyboardEvent) -> bool {
    for (command, shortcut) in items(menus()) {
        let Some(shortcut) = shortcut.filter(|_| !command.handled_downstream()) else {
            continue;
        };
        match shortcut.test(event) {
            Some(true) => {
                send(Action::Command(command));
                return true;
            },
            None => return true,
            Some(false) => {},
        }
    }
    false
}

/// Every item, submenus included.
fn items(menus: &[Menu]) -> Vec<(Command, Option<Shortcut>)> {
    fn walk(entries: &[Entry], out: &mut Vec<(Command, Option<Shortcut>)>) {
        for entry in entries {
            match entry {
                Entry::Item {
                    command, shortcut, ..
                } => out.push((*command, *shortcut)),
                Entry::Submenu(_, entries) => walk(entries, out),
                _ => {},
            }
        }
    }
    let mut out = Vec::new();
    for menu in menus {
        walk(&menu.entries, &mut out);
    }
    out
}

/// Run a menu action on the focused window.
pub(crate) fn perform(state: &Rc<RunningAppState>, action: Action) {
    let Some(window) = state
        .focused_window()
        .or_else(|| state.windows().first().cloned())
    else {
        return;
    };
    let platform_window = window.platform_window();
    let Some(headed) = platform_window.as_headed_window() else {
        return;
    };
    let webview = window.active_webview();
    let queue = |command| window.queue_user_interface_command(command);
    let open_tab = |url: &str| {
        queue(UserInterfaceCommand::NewTabWithUrl(
            Url::parse(url).expect("valid URL"),
        ))
    };
    let clear_history = |since| queue(UserInterfaceCommand::ClearRecentHistory(since));
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| duration.as_micros() as i64)
    };

    let command = match action {
        Action::Open(url) => {
            queue(UserInterfaceCommand::Go(url));
            return;
        },
        Action::Command(command) => command,
    };
    use Command::*;
    match command {
        Settings => open_tab("servo:preferences"),
        Memory => open_tab("about:memory"),
        License => open_tab("servo:license"),
        Quit => state.schedule_exit(),
        NewTab => queue(UserInterfaceCommand::NewWebView),
        NewWindow => queue(UserInterfaceCommand::NewWindow(
            TopLevelWebViewCreationRequest::WithUrl(crate::prefs::homepage_url()),
        )),
        NewPrivateWindow => queue(UserInterfaceCommand::NewPrivateWindow),
        OpenLocation => {
            let mut gui = headed.gui().borrow_mut();
            gui.set_webview_widget_focused(false);
            let egui = gui.egui_glow();
            egui.egui_ctx
                .memory_mut(|memory| memory.request_focus(egui::Id::new("location_input")));
            egui.egui_winit
                .egui_input_mut()
                .events
                .push(egui_key(egui::Key::A, egui::Modifiers::COMMAND));
        },
        OpenFile => {
            // ponytail: an app-modal dialog; the window does not repaint while it is open.
            if let Some(url) = rfd::FileDialog::new()
                .pick_file()
                .and_then(|path| Url::from_file_path(path).ok())
            {
                match &webview {
                    Some(webview) => webview.load(url),
                    None => queue(UserInterfaceCommand::NewTabWithUrl(url)),
                }
            }
        },
        CloseTab => {
            if let Some(webview) = &webview {
                window.close_webview(webview.id());
            }
        },
        CloseWindow => window.schedule_close(),
        Undo | Redo | Cut | Copy | Paste | SelectAll => edit(headed, webview.as_ref(), command),
        Find => {
            if let Some(webview) = &webview {
                headed.gui().borrow_mut().findbars.open(webview.id());
            }
        },
        FindAgain => {
            if let Some(webview) = &webview {
                headed
                    .gui()
                    .borrow_mut()
                    .findbars
                    .find_again(webview, false);
            }
        },
        ZoomIn | ZoomOut | ActualSize => {
            if let Some(webview) = &webview {
                webview.set_page_zoom(match command {
                    ZoomIn => webview.page_zoom() + 0.1,
                    ZoomOut => webview.page_zoom() - 0.1,
                    _ => crate::prefs::default_zoom(),
                });
            }
        },
        Reload => queue(UserInterfaceCommand::Reload),
        FullScreen => {
            let winit_window = headed.winit_window();
            winit_window.set_fullscreen(match winit_window.fullscreen() {
                Some(_) => None,
                None => Some(winit::window::Fullscreen::Borderless(None)),
            });
        },
        Back => queue(UserInterfaceCommand::Back),
        Forward => queue(UserInterfaceCommand::Forward),
        Home => {
            if let Some(webview) = &webview {
                webview.load(crate::prefs::homepage_url());
            }
        },
        ClearLastHour => clear_history(now() - 3_600_000_000),
        ClearToday => clear_history(
            super::places_ui::local_midnight().unwrap_or_else(|| now() - 86_400_000_000),
        ),
        ClearEverything => clear_history(0),
        ReopenClosedTab => queue(UserInterfaceCommand::ReopenClosedTab),
        BookmarkPage => super::places_ui::toggle_bookmark(&window),
        Downloads => state.downloads.open_panel.set(true),
        Minimize => headed.winit_window().set_minimized(true),
        WindowZoom => {
            let winit_window = headed.winit_window();
            winit_window.set_maximized(!winit_window.is_maximized());
        },
        // AppKit runs these itself.
        About | Hide | HideOthers | ShowAll | BringAllToFront => {},
    }
    window.set_needs_update();
    headed.winit_window().request_redraw();
}

fn egui_key(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers,
    }
}

/// Undo, Redo, Cut, Copy, Paste and Select All, in the focused text field or else in the page.
fn edit(headed: &HeadedWindow, webview: Option<&WebView>, command: Command) {
    let mut gui = headed.gui().borrow_mut();
    if gui.text_edit_focused() {
        let egui = &mut gui.egui_glow().egui_winit;
        let event = match command {
            Command::Copy => egui::Event::Copy,
            Command::Cut => egui::Event::Cut,
            Command::Paste => match egui.clipboard_text() {
                Some(text) => egui::Event::Paste(text),
                None => return,
            },
            Command::Undo => egui_key(egui::Key::Z, egui::Modifiers::COMMAND),
            Command::Redo => egui_key(
                egui::Key::Z,
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
            ),
            _ => egui_key(egui::Key::A, egui::Modifiers::COMMAND),
        };
        egui.egui_input_mut().events.push(event);
        return;
    }
    drop(gui);
    let Some(webview) = webview else {
        return;
    };
    // The page gets the same key events as for the shortcut, so it handles them as if typed.
    let (key, code, modifiers) = match command {
        Command::Copy => ("c", Code::KeyC, CMD_OR_CONTROL),
        Command::Cut => ("x", Code::KeyX, CMD_OR_CONTROL),
        Command::Paste => ("v", Code::KeyV, CMD_OR_CONTROL),
        Command::Undo => ("z", Code::KeyZ, CMD_OR_CONTROL),
        Command::Redo => ("z", Code::KeyZ, CMD_OR_CONTROL | Modifiers::SHIFT),
        _ => ("a", Code::KeyA, CMD_OR_CONTROL),
    };
    for state in [KeyState::Down, KeyState::Up] {
        webview.notify_input_event(InputEvent::Keyboard(KeyboardEvent::new_without_event(
            state,
            Key::Character(key.into()),
            code,
            Location::Standard,
            modifiers,
            false,
            false,
        )));
    }
}

/// Firefox's hidden menu bar: shown while Alt is held, or from one Alt tap until the next
/// key, click elsewhere or menu choice.
mod alt {
    use std::cell::Cell;

    thread_local! {
        pub(super) static STICKY: Cell<bool> = const { Cell::new(false) };
        pub(super) static ARMED: Cell<bool> = const { Cell::new(false) };
        pub(super) static SHOWN: Cell<bool> = const { Cell::new(false) };
        pub(super) static EDIT_TARGET: Cell<Option<egui::Id>> = const { Cell::new(None) };
    }
}

/// See every key event of the window, to tell an Alt tap from Alt used as a modifier.
/// Not used on macOS, but compiled there so that the macOS build checks it.
#[cfg_attr(target_os = "macos", expect(dead_code))]
pub(crate) fn note_key(event: &KeyboardEvent) {
    let event = &event.event;
    let is_alt = event.key == Key::Named(NamedKey::Alt);
    match (event.state, is_alt) {
        (KeyState::Down, true) => {
            if !event.repeat {
                alt::ARMED.set(true);
            }
        },
        (KeyState::Down, false) => {
            alt::ARMED.set(false);
            alt::STICKY.set(false);
        },
        (KeyState::Up, true) => {
            if alt::ARMED.replace(false) {
                alt::STICKY.set(!alt::STICKY.get());
            }
        },
        (KeyState::Up, false) => {},
    }
}

/// The egui menu bar strip, above the tab strip; not used on macOS.
#[cfg_attr(target_os = "macos", expect(dead_code))]
pub(crate) fn show(ui: &mut egui::Ui, window: &ServoShellWindow, palette: &super::chrome::Palette) {
    use egui::{Button, Panel, Popup};

    let ctx = ui.ctx().clone();
    let held = ctx.input(|input| input.modifiers.alt);
    let was_shown = alt::SHOWN.get();
    let shown = held || alt::STICKY.get() || (was_shown && Popup::is_any_open(&ctx));
    alt::SHOWN.set(shown);
    if !shown {
        return;
    }
    if !was_shown {
        // Clicking the menus takes focus from the address bar; Edit items give it back.
        alt::EDIT_TARGET.set(
            ctx.text_edit_focused()
                .then(|| ctx.memory(|memory| memory.focused()))
                .flatten(),
        );
    }
    let menu_state = MenuState::capture(Some(window));

    fn entries_ui(ui: &mut egui::Ui, entries: &[Entry], state: &MenuState) -> Option<Action> {
        let mut chosen = None;
        let list = |ui: &mut egui::Ui, list: &[places::Entry]| {
            if !list.is_empty() {
                ui.separator();
            }
            for entry in list {
                if ui
                    .button(super::places_ui::truncate(&entry.title))
                    .clicked()
                {
                    return Some(Action::Open(entry.url.clone()));
                }
            }
            None
        };
        for entry in entries {
            let action = match entry {
                Entry::Item {
                    label,
                    command,
                    shortcut,
                } => {
                    let button = Button::new(state.label(*label, *command)).shortcut_text(
                        shortcut
                            .map(|shortcut| shortcut.label())
                            .unwrap_or_default(),
                    );
                    ui.add_enabled(command.enabled(state), button)
                        .clicked()
                        .then_some(Action::Command(*command))
                },
                Entry::Separator => {
                    ui.separator();
                    None
                },
                Entry::Submenu(title, entries) => ui
                    .menu_button(*title, |ui| entries_ui(ui, entries, state))
                    .inner
                    .flatten(),
                Entry::History => list(ui, &state.history),
                Entry::Bookmarks => list(ui, &state.bookmarks),
                Entry::Services => None,
            };
            chosen = chosen.or(action);
        }
        chosen
    }

    let response = Panel::top("menubar")
        .frame(egui::Frame::NONE.fill(palette.toolbox))
        .exact_size(26.0)
        .show_separator_line(false)
        .show_inside(ui, |ui| {
            egui::MenuBar::new()
                .ui(ui, |ui| {
                    let mut chosen = None;
                    for menu in menus() {
                        let action = ui
                            .menu_button(menu.title, |ui| {
                                ui.set_min_width(220.0);
                                entries_ui(ui, &menu.entries, &menu_state)
                            })
                            .inner
                            .flatten();
                        chosen = chosen.or(action);
                    }
                    chosen
                })
                .inner
        });
    let pressed_elsewhere = ctx.input(|input| input.pointer.any_pressed())
        && !response.response.hovered()
        && !Popup::is_any_open(&ctx);
    if let Some(action) = response.inner {
        if matches!(
            action,
            Action::Command(
                Command::Undo
                    | Command::Redo
                    | Command::Cut
                    | Command::Copy
                    | Command::Paste
                    | Command::SelectAll
            )
        ) && let Some(id) = alt::EDIT_TARGET.get()
        {
            ctx.memory_mut(|memory| memory.request_focus(id));
        }
        alt::STICKY.set(false);
        send(action);
    } else if pressed_elsewhere {
        alt::STICKY.set(false);
    }
}

#[cfg(test)]
mod tests {
    use keyboard_types::{Modifiers, NamedKey};

    use super::{Command, Entry, Shortcut, ShortcutKey, items, menus};
    use crate::desktop::keyutils::{CMD_OR_ALT, CMD_OR_CONTROL, TAB_NUMBER};

    /// The bindings of `HeadedWindow::handle_intercepted_key_bindings` and, for zoom and
    /// reload, `notify_input_event_handled`, with the menu command each one stands for.
    fn window_bindings() -> Vec<(Modifiers, ShortcutKey, Option<Command>)> {
        use Command::*;
        use ShortcutKey::{Char, Named};
        let cmd = CMD_OR_CONTROL;
        let shift = Modifiers::SHIFT;
        let mut bindings = vec![
            (cmd, Char('W'), Some(CloseTab)),
            (Modifiers::CONTROL, Named(NamedKey::F9), None),
            (Modifiers::CONTROL, Named(NamedKey::F10), None),
            (Modifiers::CONTROL, Named(NamedKey::F11), None),
            (Modifiers::CONTROL, Named(NamedKey::F12), None),
            (CMD_OR_ALT, Named(NamedKey::ArrowRight), Some(Forward)),
            (CMD_OR_ALT, Named(NamedKey::ArrowLeft), Some(Back)),
            (Modifiers::empty(), Named(NamedKey::Escape), None),
            (Modifiers::CONTROL, Named(NamedKey::PageDown), None),
            (Modifiers::CONTROL, Named(NamedKey::Tab), None),
            (Modifiers::CONTROL, Named(NamedKey::PageUp), None),
            (Modifiers::CONTROL | shift, Named(NamedKey::Tab), None),
            (cmd | shift, Char('T'), Some(ReopenClosedTab)),
            (cmd | shift, Char('P'), Some(NewPrivateWindow)),
            (
                cmd | shift,
                Char(if cfg!(target_os = "macos") { 'J' } else { 'Y' }),
                Some(Downloads),
            ),
            (cmd, Char('N'), Some(NewWindow)),
            (cmd, Char('T'), Some(NewTab)),
            (cmd, Char('D'), Some(BookmarkPage)),
            (cmd, Char('F'), Some(Find)),
            (cmd | shift, Char('G'), None),
            (cmd, Char('G'), Some(FindAgain)),
            (shift, Named(NamedKey::F3), None),
            (Modifiers::empty(), Named(NamedKey::F3), None),
            // notify_input_event_handled
            (cmd, Char('='), Some(ZoomIn)),
            (cmd, Char('+'), Some(ZoomIn)),
            (cmd, Char('-'), Some(ZoomOut)),
            (cmd, Char('0'), Some(ActualSize)),
            (cmd, Char('R'), Some(Reload)),
            (Modifiers::empty(), Named(NamedKey::F5), None),
        ];
        if !cfg!(target_os = "windows") {
            bindings.push((cmd, Char('Q'), Some(Quit)));
            bindings.push((cmd, Char(']'), Some(Forward)));
            bindings.push((cmd, Char('['), Some(Back)));
        }
        for digit in '1'..='9' {
            bindings.push((TAB_NUMBER, Char(digit), None));
        }
        bindings
    }

    /// Keys egui's text field and Servo's editing code handle.
    fn editing_keys() -> Vec<(Modifiers, ShortcutKey, Command)> {
        use ShortcutKey::Char;
        let cmd = CMD_OR_CONTROL;
        vec![
            (cmd, Char('Z'), Command::Undo),
            (cmd | Modifiers::SHIFT, Char('Z'), Command::Redo),
            (cmd, Char('Y'), Command::Redo),
            (cmd, Char('X'), Command::Cut),
            (cmd, Char('C'), Command::Copy),
            (cmd, Char('V'), Command::Paste),
            (cmd, Char('A'), Command::SelectAll),
        ]
    }

    fn same_key(a: ShortcutKey, b: ShortcutKey) -> bool {
        match (a, b) {
            (ShortcutKey::Char(a), ShortcutKey::Char(b)) => a.eq_ignore_ascii_case(&b),
            _ => a == b,
        }
    }

    #[test]
    fn every_item_has_a_command_and_label() {
        fn walk(entries: &[Entry], count: &mut usize) {
            for entry in entries {
                match entry {
                    Entry::Item { label, .. } => {
                        assert!(!label.is_empty());
                        assert!(!label.contains("Firefox") && !label.contains("Mozilla"));
                        *count += 1;
                    },
                    Entry::Submenu(_, entries) => walk(entries, count),
                    _ => {},
                }
            }
        }
        let mut count = 0;
        for menu in menus() {
            assert!(!menu.entries.is_empty(), "{} is empty", menu.title);
            walk(&menu.entries, &mut count);
        }
        assert!(count > 30);
        if !cfg!(target_os = "macos") {
            // These only exist as AppKit actions.
            let mac_only = [
                Command::About,
                Command::Hide,
                Command::HideOthers,
                Command::ShowAll,
                Command::Minimize,
                Command::WindowZoom,
                Command::BringAllToFront,
            ];
            assert!(
                items(menus())
                    .iter()
                    .all(|(command, _)| !mac_only.contains(command))
            );
        }
    }

    #[test]
    fn shortcuts_are_unique_and_agree_with_the_window_bindings() {
        let items: Vec<_> = items(menus())
            .into_iter()
            .filter_map(|(command, shortcut)| Some((command, shortcut?)))
            .collect();
        for (index, (command, shortcut)) in items.iter().enumerate() {
            for (other, other_shortcut) in &items[index + 1..] {
                assert!(
                    !(shortcut.modifiers == other_shortcut.modifiers
                        && same_key(shortcut.key, other_shortcut.key)),
                    "{command:?} and {other:?} share {}",
                    shortcut.label()
                );
            }

            let matches = |modifiers: Modifiers, key: ShortcutKey| {
                modifiers == shortcut.modifiers && same_key(key, shortcut.key)
            };
            let window = window_bindings()
                .into_iter()
                .find(|(modifiers, key, _)| matches(*modifiers, *key));
            let editing = editing_keys()
                .into_iter()
                .find(|(modifiers, key, _)| matches(*modifiers, *key));
            if command.handled_downstream() {
                // The menu leaves these keys to egui and the page, so someone must handle them.
                let handled = window.is_some_and(|(_, _, bound)| bound == Some(*command))
                    || editing.is_some_and(|(_, _, bound)| bound == *command);
                assert!(handled, "nothing handles {command:?} {}", shortcut.label());
            } else if let Some((_, _, bound)) = window {
                // The window binding runs first, so it must do what the menu says.
                assert_eq!(
                    bound,
                    Some(*command),
                    "{} is bound to something else than {command:?}",
                    shortcut.label()
                );
            } else {
                // `handle_shortcut` runs these; they must not shadow an editing key.
                assert!(editing.is_none(), "{command:?} takes {}", shortcut.label());
            }
        }
    }

    #[test]
    fn shortcut_matching_and_labels() {
        let shortcut = Shortcut {
            modifiers: CMD_OR_CONTROL | Modifiers::SHIFT,
            key: ShortcutKey::Char('W'),
        };
        let mut event = keyboard_types::KeyboardEvent {
            key: keyboard_types::Key::Character("W".into()),
            modifiers: CMD_OR_CONTROL | Modifiers::SHIFT,
            ..Default::default()
        };
        assert_eq!(shortcut.test(&event), Some(true));
        event.state = keyboard_types::KeyState::Up;
        assert_eq!(shortcut.test(&event), None);
        event.modifiers = CMD_OR_CONTROL;
        assert_eq!(shortcut.test(&event), Some(false));
        let expected = if cfg!(target_os = "macos") {
            "⇧⌘W"
        } else {
            "Ctrl+Shift+W"
        };
        assert_eq!(shortcut.label(), expected);
    }
}
