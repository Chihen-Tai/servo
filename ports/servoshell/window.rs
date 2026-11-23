/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, Ref, RefCell, RefMut};
use std::rc::Rc;
#[cfg(target_os = "android")]
use std::sync::atomic::AtomicU64;

use euclid::Scale;
use log::warn;
use servo::{
    AuthenticationRequest, BluetoothDeviceSelectionRequest, ConsoleLogLevel,
    CreateNewWebViewRequest, Cursor, DeviceIndependentIntRect, DeviceIndependentPixel,
    DeviceIntPoint, DeviceIntSize, DevicePixel, EmbedderControl, EmbedderControlId, InputEventId,
    InputEventResult, PermissionRequest, RenderingContext, ScreenGeometry, WebView, WebViewBuilder,
    WebViewId,
};
use url::Url;

use crate::parser::location_bar_input_to_url;
use crate::running_app_state::{RunningAppState, Tab, UserInterfaceCommand, WebViewCollection};
use crate::session::SessionTab;

// This should vary by zoom level and maybe actual text size (focused or under cursor)
#[cfg_attr(any(target_os = "android", target_env = "ohos"), expect(dead_code))]
pub(crate) const LINE_HEIGHT: f32 = 76.0;
#[cfg_attr(any(target_os = "android", target_env = "ohos"), expect(dead_code))]
pub(crate) const LINE_WIDTH: f32 = 76.0;

/// <https://github.com/web-platform-tests/wpt/blob/9320b1f724632c52929a3fdb11bdaf65eafc7611/webdriver/tests/classic/set_window_rect/set.py#L287-L290>
/// "A window size of 10x10px shouldn't be supported by any browser."
#[cfg_attr(any(target_os = "android", target_env = "ohos"), expect(dead_code))]
pub(crate) const MIN_WINDOW_INNER_SIZE: DeviceIntSize = DeviceIntSize::new(100, 100);

#[cfg(target_os = "android")]
static SERVOSHELL_WINDOW_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Copy, Clone, Debug, Eq, Hash, PartialEq, PartialOrd, Ord)]
pub(crate) struct ServoShellWindowId(u64);

impl From<u64> for ServoShellWindowId {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

impl From<u32> for ServoShellWindowId {
    fn from(value: u32) -> Self {
        Self(u64::from(value))
    }
}

impl ServoShellWindowId {
    #[cfg(target_os = "android")]
    pub(crate) fn next() -> ServoShellWindowId {
        ServoShellWindowId(SERVOSHELL_WINDOW_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst))
    }

    /// Expose the inner ID
    pub(crate) fn raw(self) -> u64 {
        self.0
    }
}

pub(crate) struct ServoShellWindow {
    /// The [`WebView`]s that have been added to this window.
    webview_collection: RefCell<WebViewCollection>,
    /// A handle to the [`PlatformWindow`] that servoshell is rendering in.
    platform_window: Rc<dyn PlatformWindow>,
    /// Whether or not this window should be closed at the end of the spin of the next event loop.
    close_scheduled: Cell<bool>,
    /// Whether or not the application interface needs to be updated.
    needs_update: Cell<bool>,
    /// Whether or not Servo needs to repaint its display. Currently this is global
    /// because every `WebView` shares a `RenderingContext`.
    needs_repaint: Cell<bool>,
    /// List of webviews that have favicon textures which are not yet uploaded
    /// to the GPU by egui.
    pending_favicon_loads: RefCell<Vec<WebViewId>>,
    /// Pending [`UserInterfaceCommand`] that have yet to be processed by the main loop.
    pending_commands: RefCell<Vec<UserInterfaceCommand>>,
    /// Whether this window uses private browsing. Its tabs are never saved to the session.
    private: bool,
    /// Recently closed tabs and where they were, most recent last, to reopen them.
    closed_tabs: RefCell<Vec<(usize, SessionTab)>>,
    /// Whether the tabs may have changed since the session was last saved.
    session_changed: Cell<bool>,
}

/// How many closed tabs a window remembers.
const MAX_CLOSED_TABS: usize = 10;

pub(crate) enum TopLevelWebViewCreationRequest {
    WithUrl(Url),
    WithCreateRequest(CreateNewWebViewRequest),
    /// A tab in a container (contextual identity); 0 is none.
    InContainer(Url, u32),
}

impl ServoShellWindow {
    pub(crate) fn new(platform_window: Rc<dyn PlatformWindow>, private: bool) -> Self {
        Self {
            private,
            closed_tabs: Default::default(),
            session_changed: Default::default(),
            webview_collection: Default::default(),
            platform_window,
            close_scheduled: Default::default(),
            needs_update: Default::default(),
            needs_repaint: Default::default(),
            pending_favicon_loads: Default::default(),
            pending_commands: Default::default(),
        }
    }

    pub(crate) fn id(&self) -> ServoShellWindowId {
        self.platform_window().id()
    }

    /// Must be called *after* `self` is in `state.windows`, otherwise it will panic.
    pub(crate) fn create_and_activate_toplevel_webview(
        self: &Rc<Self>,
        state: Rc<RunningAppState>,
        creation_type: TopLevelWebViewCreationRequest,
    ) -> WebView {
        let webview = self.create_toplevel_webview(state, creation_type);
        self.activate_webview(webview.id());
        webview
    }

    /// Must be called *after* `self` is in `state.windows`, otherwise it will panic.
    #[servo::servo_tracing::instrument(skip(self, state, creation_type))]
    pub(crate) fn create_toplevel_webview(
        &self,
        state: Rc<RunningAppState>,
        creation_type: TopLevelWebViewCreationRequest,
    ) -> WebView {
        let mut webview_builder = match creation_type {
            TopLevelWebViewCreationRequest::WithUrl(url) => {
                WebViewBuilder::new(state.servo(), self.platform_window.rendering_context())
                    .url(url)
            },
            TopLevelWebViewCreationRequest::WithCreateRequest(request) => {
                request.builder(self.platform_window.rendering_context())
            },
            TopLevelWebViewCreationRequest::InContainer(url, container) => {
                WebViewBuilder::new(state.servo(), self.platform_window.rendering_context())
                    .url(url)
                    .user_context_id(container)
            },
        };
        webview_builder = webview_builder
            .private(self.private)
            .hidpi_scale_factor(self.platform_window.hidpi_scale_factor())
            .user_content_manager(state.user_content_manager.clone())
            .delegate(state.clone());

        #[cfg(all(
            feature = "gamepad",
            not(any(target_os = "android", target_env = "ohos"))
        ))]
        if let Some(gamepad_delegate) = state.gamepad_delegate() {
            webview_builder = webview_builder.gamepad_delegate(gamepad_delegate);
        }

        let webview = webview_builder.build();
        let zoom = crate::prefs::default_zoom();
        if zoom != 1.0 {
            webview.set_page_zoom(zoom);
        }
        if self.private &&
            let Some(places) = crate::places::get()
        {
            places.mark_private(webview.id());
        }
        self.add_webview(webview.clone());

        // If `self` is not in `state.windows`, our notify_accessibility_tree_update() will panic.
        if state.accessibility_active() {
            // Activate accessibility in the WebView.
            // There are two sites like this; this is the WebView creation site.
            webview.set_accessibility_active(true);
        }
        webview
    }

    /// Repaint the active [`WebView`].
    pub(crate) fn repaint_webviews(&self) {
        let Some(webview) = self.active_webview() else {
            return;
        };

        self.platform_window()
            .rendering_context()
            .make_current()
            .expect("Could not make PlatformWindow RenderingContext current");
        webview.paint();
        self.platform_window().rendering_context().present();
    }

    /// Whether or not this [`ServoShellWindow`] has any [`WebView`]s.
    pub(crate) fn should_close(&self) -> bool {
        self.webview_collection.borrow().is_empty() || self.close_scheduled.get()
    }

    pub(crate) fn webview_by_id(&self, id: WebViewId) -> Option<WebView> {
        self.webview_collection.borrow().get(id).cloned()
    }

    pub(crate) fn set_needs_update(&self) {
        self.needs_update.set(true);
        self.session_changed.set(true);
    }

    pub(crate) fn take_session_changed(&self) -> bool {
        self.session_changed.take()
    }

    pub(crate) fn is_private(&self) -> bool {
        self.private
    }

    pub(crate) fn set_needs_repaint(&self) {
        self.needs_repaint.set(true)
    }

    #[cfg_attr(target_os = "android", expect(dead_code))]
    pub(crate) fn schedule_close(&self) {
        self.close_scheduled.set(true)
    }

    pub(crate) fn platform_window(&self) -> Rc<dyn PlatformWindow> {
        self.platform_window.clone()
    }

    pub(crate) fn add_webview(&self, webview: WebView) {
        webview.notify_theme_change(self.platform_window.theme());
        let webview_id = webview.id();
        self.webview_collection.borrow_mut().add(webview);
        crate::extensions::host::tab_created(webview_id);
        self.set_needs_update();
        self.set_needs_repaint();
    }

    pub(crate) fn webview_ids(&self) -> Vec<WebViewId> {
        self.webview_collection
            .borrow()
            .all_in_creation_order()
            .map(|(id, _)| id)
            .collect()
    }

    pub(crate) fn has_closed_tabs(&self) -> bool {
        !self.closed_tabs.borrow().is_empty()
    }

    pub(crate) fn tab_count(&self) -> usize {
        self.webview_collection.borrow().tabs().len()
    }

    /// Returns all [`WebView`]s in creation order.
    pub(crate) fn webviews(&self) -> Vec<(WebViewId, WebView)> {
        self.webview_collection()
            .all_in_creation_order()
            .map(|(id, webview)| (id, webview.clone()))
            .collect()
    }

    pub(crate) fn webview_collection(&self) -> Ref<'_, WebViewCollection> {
        self.webview_collection.borrow()
    }

    pub(crate) fn webview_collection_mut(&self) -> RefMut<'_, WebViewCollection> {
        self.webview_collection.borrow_mut()
    }

    pub(crate) fn activate_webview(&self, webview_id: WebViewId) {
        self.webview_collection
            .borrow_mut()
            .activate_webview(webview_id);
        #[cfg(not(any(target_os = "android", target_env = "ohos")))]
        crate::extensions::host::tab_activated(webview_id, self.id().raw());
        self.set_needs_update();
    }

    /// Activate the tab at `index`. A restored tab is loaded on the next spin of the event loop.
    #[cfg_attr(any(target_os = "android", target_env = "ohos"), expect(dead_code))]
    pub(crate) fn activate_webview_by_index(&self, index_to_activate: usize) {
        let tab = self
            .webview_collection
            .borrow()
            .tabs()
            .get(index_to_activate)
            .cloned();
        match tab {
            Some(Tab::Live(id)) => self.activate_webview(id),
            Some(Tab::Restored(_)) => self
                .queue_user_interface_command(UserInterfaceCommand::ActivateTab(index_to_activate)),
            // Just ignore requests to activate unknown tabs. This can happen by pressing
            // keyboard shortcuts in the interface.
            None => {},
        }
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), expect(dead_code))]
    pub(crate) fn get_active_webview_index(&self) -> Option<usize> {
        let collection = self.webview_collection.borrow();
        collection.index_of(collection.active_id()?)
    }

    /// Activate the tab at `index`, giving a restored tab its [`WebView`] first.
    fn activate_tab(self: &Rc<Self>, state: &Rc<RunningAppState>, index: usize) {
        let tab = self.webview_collection.borrow().tabs().get(index).cloned();
        match tab {
            Some(Tab::Live(id)) => self.activate_webview(id),
            Some(Tab::Restored(saved)) => {
                let Some(url) = saved.url() else {
                    return;
                };
                let webview = self.create_toplevel_webview(
                    state.clone(),
                    TopLevelWebViewCreationRequest::InContainer(url, saved.container),
                );
                self.webview_collection_mut()
                    .move_tab(webview.id(), index, true);
                self.activate_webview(webview.id());
            },
            None => {},
        }
    }

    /// Remember a closed tab so that it can be reopened.
    fn remember_closed_tab(&self, index: usize, saved: Option<SessionTab>) {
        let Some(saved) = saved.filter(SessionTab::has_content) else {
            return;
        };
        let mut closed_tabs = self.closed_tabs.borrow_mut();
        if closed_tabs.len() == MAX_CLOSED_TABS {
            closed_tabs.remove(0);
        }
        closed_tabs.push((index, saved));
    }

    pub(crate) fn update_and_request_repaint_if_necessary(&self, state: &RunningAppState) {
        // Nothing is painted while the window is occluded; pending updates wait for it to be
        // visible again (a request here would only bring back a redraw that is skipped).
        if self.webview_collection.borrow().occluded() {
            return;
        }
        let updated_user_interface = self.needs_update.take() &&
            self.platform_window
                .update_user_interface_state(state, self);

        // Delegate handlers may have asked us to present or update painted WebView contents.
        // Currently, egui-file-dialog dialogs need to be constantly redrawn or animations aren't fluid.
        let needs_repaint = self.needs_repaint.take();
        if updated_user_interface || needs_repaint {
            self.platform_window.request_repaint(self);
        }
    }

    /// Close the given [`WebView`] via its [`WebViewId`].
    ///
    /// Note: This can happen because we can trigger a close with a UI action and then get
    /// the close notification via the [`WebViewDelegate`] later.
    pub(crate) fn close_webview(&self, webview_id: WebViewId) {
        let mut webview_collection = self.webview_collection.borrow_mut();
        let saved = webview_collection.saved_tab(webview_id);
        let Some(index) = webview_collection.index_of(webview_id) else {
            return;
        };
        webview_collection.remove(webview_id);
        let tab_count = webview_collection.tabs().len();
        if webview_collection.active_id().is_none() && tab_count > 0 {
            // The tab taking the closed tab's place has yet to be loaded.
            self.queue_user_interface_command(UserInterfaceCommand::ActivateTab(
                index.min(tab_count - 1),
            ));
        }
        drop(webview_collection);
        self.remember_closed_tab(index, saved);
        self.platform_window
            .dismiss_embedder_controls_for_webview(webview_id);

        self.set_needs_update();
        self.set_needs_repaint();
    }

    pub(crate) fn notify_favicon_changed(&self, webview: WebView) {
        self.pending_favicon_loads.borrow_mut().push(webview.id());
        self.set_needs_repaint();
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), expect(dead_code))]
    pub(crate) fn hidpi_scale_factor_changed(&self) {
        let new_scale_factor = self.platform_window.hidpi_scale_factor();
        for webview in self.webview_collection.borrow().values() {
            webview.set_hidpi_scale_factor(new_scale_factor);
        }
    }

    pub(crate) fn active_webview(&self) -> Option<WebView> {
        self.webview_collection.borrow().active().cloned()
    }

    #[cfg_attr(
        not(any(target_os = "android", target_env = "ohos")),
        expect(dead_code)
    )]
    pub(crate) fn active_or_newest_webview(&self) -> Option<WebView> {
        let webview_collection = self.webview_collection.borrow();
        webview_collection
            .active()
            .or(webview_collection.newest())
            .cloned()
    }

    /// Return a list of all webviews that have favicons that have not yet been loaded by egui.
    #[cfg_attr(any(target_os = "android", target_env = "ohos"), expect(dead_code))]
    pub(crate) fn take_pending_favicon_loads(&self) -> Vec<WebViewId> {
        std::mem::take(&mut *self.pending_favicon_loads.borrow_mut())
    }

    pub(crate) fn show_embedder_control(
        &self,
        webview: WebView,
        embedder_control: EmbedderControl,
    ) {
        self.platform_window
            .show_embedder_control(webview.id(), embedder_control);
        self.set_needs_update();
        self.set_needs_repaint();
    }

    pub(crate) fn hide_embedder_control(
        &self,
        webview: WebView,
        embedder_control: EmbedderControlId,
    ) {
        self.platform_window
            .hide_embedder_control(webview.id(), embedder_control);
        self.set_needs_update();
        self.set_needs_repaint();
    }

    pub(crate) fn queue_user_interface_command(&self, command: UserInterfaceCommand) {
        self.pending_commands.borrow_mut().push(command)
    }

    /// Takes any events generated during UI updates and performs their actions.
    pub(crate) fn handle_interface_commands(
        self: &Rc<Self>,
        state: &Rc<RunningAppState>,
        create_platform_window: Option<&dyn Fn(Url) -> Rc<dyn PlatformWindow>>,
    ) {
        let commands = std::mem::take(&mut *self.pending_commands.borrow_mut());
        for event in commands {
            match event {
                UserInterfaceCommand::Go(location) => {
                    self.set_needs_update();
                    let searchpage = if servo::pref!(shell_urlbar_search_enabled) {
                        servo::pref!(shell_searchpage)
                    } else {
                        String::new()
                    };
                    let Some(url) = location_bar_input_to_url(&location, &searchpage) else {
                        warn!("failed to parse location");
                        break;
                    };
                    if let Some(active_webview) = self.active_webview() {
                        active_webview.load(url.into_url());
                    }
                },
                UserInterfaceCommand::Back => {
                    if let Some(active_webview) = self.active_webview() {
                        active_webview.go_back(1);
                    }
                },
                UserInterfaceCommand::Forward => {
                    if let Some(active_webview) = self.active_webview() {
                        active_webview.go_forward(1);
                    }
                },
                UserInterfaceCommand::Reload => {
                    self.set_needs_update();
                    if let Some(active_webview) = self.active_webview() {
                        active_webview.reload();
                    }
                },
                UserInterfaceCommand::ReloadAll => {
                    for window in state.windows().iter() {
                        window.set_needs_update();
                        for (_, webview) in window.webviews() {
                            webview.reload();
                        }
                    }
                },
                UserInterfaceCommand::NewWebView => {
                    self.set_needs_update();
                    let url = crate::prefs::newtab_url();
                    self.create_and_activate_toplevel_webview(
                        state.clone(),
                        TopLevelWebViewCreationRequest::WithUrl(url),
                    );
                },
                UserInterfaceCommand::NewTabWithUrl(url) => {
                    self.set_needs_update();
                    self.create_and_activate_toplevel_webview(
                        state.clone(),
                        TopLevelWebViewCreationRequest::WithUrl(url),
                    );
                },
                UserInterfaceCommand::CloseTab(index) => {
                    self.set_needs_update();
                    let tab = self.webview_collection.borrow().tabs().get(index).cloned();
                    match tab {
                        Some(Tab::Live(id)) => self.close_webview(id),
                        Some(Tab::Restored(_)) => {
                            let saved = self.webview_collection_mut().remove_restored(index);
                            self.remember_closed_tab(index, saved);
                        },
                        None => {},
                    }
                },
                UserInterfaceCommand::ActivateTab(index) => {
                    self.activate_tab(state, index);
                },
                UserInterfaceCommand::ReopenClosedTab => {
                    let Some((index, saved)) = self.closed_tabs.borrow_mut().pop() else {
                        continue;
                    };
                    let Some(url) = saved.url() else {
                        continue;
                    };
                    let webview = self.create_and_activate_toplevel_webview(
                        state.clone(),
                        TopLevelWebViewCreationRequest::InContainer(url, saved.container),
                    );
                    self.webview_collection_mut()
                        .move_tab(webview.id(), index, false);
                },
                UserInterfaceCommand::NewWindow(creation_request) => {
                    let Some(create_platform_window) = create_platform_window else {
                        continue;
                    };
                    let url = match &creation_request {
                        TopLevelWebViewCreationRequest::WithUrl(url) |
                        TopLevelWebViewCreationRequest::InContainer(url, _) => url.clone(),
                        TopLevelWebViewCreationRequest::WithCreateRequest(..) => {
                            crate::prefs::homepage_url()
                        },
                    };
                    let platform_window = create_platform_window(url);
                    state.open_window(platform_window, creation_request, false);
                },
                UserInterfaceCommand::NewContainerTab(container, url) => {
                    self.set_needs_update();
                    let url = url.unwrap_or_else(crate::prefs::newtab_url);
                    self.create_and_activate_toplevel_webview(
                        state.clone(),
                        TopLevelWebViewCreationRequest::InContainer(url, container),
                    );
                },
                UserInterfaceCommand::ClearRecentHistory(since) => {
                    if let Some(places) = crate::places::get() {
                        places.clear_history(since);
                    }
                    let servo = state.servo();
                    if since == 0 {
                        servo.site_data_manager().clear_all_site_data();
                        servo.network_manager().clear_cache();
                    } else {
                        servo.site_data_manager().clear_cookies_since(
                            std::time::UNIX_EPOCH + std::time::Duration::from_micros(since as u64),
                        );
                    }
                },
                UserInterfaceCommand::NewPrivateWindow => {
                    let Some(create_platform_window) = create_platform_window else {
                        continue;
                    };
                    let url = crate::prefs::homepage_url();
                    state.open_window(
                        create_platform_window(url.clone()),
                        TopLevelWebViewCreationRequest::WithUrl(url),
                        true,
                    );
                },
            }
        }
    }

    #[cfg_attr(any(target_os = "android", target_env = "ohos"), expect(dead_code))]
    pub(crate) fn set_accessibility_active(self: &Rc<Self>, active: bool) {
        for (_, webview) in self.webviews() {
            // Activate accessibility in the WebView.
            // There are two sites like this; this is the a11y activation site.
            webview.set_accessibility_active(active);
        }
    }
}

/// A `PlatformWindow` abstracts away the differents kinds of platform windows that might
/// be used in a servoshell execution. This currently includes headed (winit) and headless
/// windows.
pub(crate) trait PlatformWindow {
    /// Whether or not the platform manages focus. This is used to decide whether
    /// servoshell should focus another window when one closes.
    fn platform_manages_focus(&self) -> bool {
        false
    }

    fn id(&self) -> ServoShellWindowId;
    fn screen_geometry(&self) -> ScreenGeometry;
    #[cfg_attr(any(target_os = "android", target_env = "ohos"), expect(dead_code))]
    fn device_hidpi_scale_factor(&self) -> Scale<f32, DeviceIndependentPixel, DevicePixel>;
    fn hidpi_scale_factor(&self) -> Scale<f32, DeviceIndependentPixel, DevicePixel>;
    #[cfg_attr(any(target_os = "android", target_env = "ohos"), expect(dead_code))]
    fn get_fullscreen(&self) -> bool;
    /// Inform the `Window` that the state of a `WebView` has changed and that it should
    /// do an incremental update of user interface state. Returns `true` if the user
    /// interface actually changed and a rebuild  and repaint is needed, `false` otherwise.
    fn update_user_interface_state(&self, _: &RunningAppState, _: &ServoShellWindow) -> bool {
        false
    }
    /// Request that the window redraw itself. It is up to the window to do this
    /// once the windowing system is ready. If this is a headless window, the redraw
    /// will happen immediately.
    fn request_repaint(&self, _: &ServoShellWindow);
    /// Request a new outer size for the window, including external decorations.
    /// This should be the same as `window.outerWidth` and `window.outerHeight``
    fn request_resize(&self, webview: &WebView, outer_size: DeviceIntSize)
    -> Option<DeviceIntSize>;
    fn set_position(&self, _point: DeviceIntPoint) {}
    fn set_fullscreen(&self, _state: bool) {}
    fn set_cursor(&self, _cursor: Cursor) {}
    #[cfg(all(
        feature = "webxr",
        not(any(target_os = "android", target_env = "ohos"))
    ))]
    fn new_glwindow(
        &self,
        event_loop: &winit::event_loop::ActiveEventLoop,
    ) -> Rc<dyn servo::webxr::GlWindow>;
    /// This returns [`RenderingContext`] matching the viewport.
    fn rendering_context(&self) -> Rc<dyn RenderingContext>;
    fn theme(&self) -> servo::Theme {
        servo::Theme::Light
    }
    fn window_rect(&self) -> DeviceIndependentIntRect;
    fn maximize(&self, _: &WebView) {}
    fn set_minimized(&self, _: bool) {}
    fn has_platform_focus(&self) -> bool {
        true
    }

    fn show_embedder_control(&self, _: WebViewId, _: EmbedderControl) {}
    fn hide_embedder_control(&self, _: WebViewId, _: EmbedderControlId) {}
    fn dismiss_embedder_controls_for_webview(&self, _: WebViewId) {}
    fn show_bluetooth_device_dialog(
        &self,
        _: WebViewId,
        _request: BluetoothDeviceSelectionRequest,
    ) {
    }
    fn show_permission_dialog(&self, _: WebViewId, _: PermissionRequest) {}
    fn show_http_authentication_dialog(&self, _: WebViewId, _: AuthenticationRequest) {}

    fn notify_input_event_handled(
        &self,
        _webview: &WebView,
        _id: InputEventId,
        _result: InputEventResult,
    ) {
    }

    fn notify_crashed(&self, _: WebView, _reason: String, _backtrace: Option<String>) {}
    fn show_console_message(&self, _level: ConsoleLogLevel, _message: &str) {}

    #[cfg(not(any(target_os = "android", target_env = "ohos")))]
    /// If this window is a headed window, access the concrete type.
    fn as_headed_window(&self) -> Option<&crate::desktop::headed_window::HeadedWindow> {
        None
    }

    #[cfg(any(target_os = "android", target_env = "ohos"))]
    /// If this window is a headed window, access the concrete type.
    fn as_headed_window(&self) -> Option<&crate::egl::app::EmbeddedPlatformWindow> {
        None
    }

    fn notify_accessibility_tree_update(&self, _: WebView, _: accesskit::TreeUpdate) {}

    fn notify_find_result(&self, _: WebView, _: Option<servo::FindResult>) {}
}
