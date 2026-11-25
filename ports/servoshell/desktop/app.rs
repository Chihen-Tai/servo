/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Application entry point, runs the event loop.

use std::path::Path;
use std::rc::Rc;
use std::time::Instant;
use std::{env, fs};

use servo::protocol_handler::ProtocolRegistry;
use servo::{
    EventLoopWaker, Opts, Preferences, ServoBuilder, ServoUrl, UserContentManager, UserScript,
};
use url::Url;
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy};
use winit::window::WindowId;

use super::event_loop::AppEvent;
use crate::desktop::event_loop::ServoShellEventLoop;
use crate::desktop::headed_window::HeadedWindow;
use crate::desktop::headless_window::HeadlessWindow;
use crate::desktop::protocols;
use crate::desktop::tracing::trace_winit_event;
use crate::parser::get_default_url;
use crate::prefs::ServoShellPreferences;
use crate::running_app_state::RunningAppState;
#[cfg(feature = "gamepad")]
use crate::running_app_state::ServoshellGamepadDelegate;
use crate::window::{PlatformWindow, ServoShellWindowId, TopLevelWebViewCreationRequest};

pub(crate) enum AppState {
    Initializing,
    Running(Rc<RunningAppState>),
    /// A state were we are in the process of shutting down but still need the reference to the [`RunningAppState`].
    Teardown(Rc<RunningAppState>),
    ShuttingDown,
}

pub struct App {
    opts: Opts,
    preferences: Preferences,
    servoshell_preferences: ServoShellPreferences,
    waker: Box<dyn EventLoopWaker>,
    event_loop_proxy: Option<EventLoopProxy<AppEvent>>,
    initial_url: ServoUrl,
    t_start: Instant,
    t: Instant,
    state: AppState,
}

impl App {
    pub fn new(
        opts: Opts,
        preferences: Preferences,
        servo_shell_preferences: ServoShellPreferences,
        event_loop: &ServoShellEventLoop,
    ) -> Self {
        let initial_url = get_default_url(
            servo_shell_preferences.url.as_deref(),
            env::current_dir().unwrap(),
            |path| fs::metadata(path).is_ok(),
            &servo_shell_preferences,
        );

        let t = Instant::now();
        App {
            opts,
            preferences,
            servoshell_preferences: servo_shell_preferences,
            waker: event_loop.create_event_loop_waker(),
            event_loop_proxy: event_loop.event_loop_proxy(),
            initial_url,
            t_start: t,
            t,
            state: AppState::Initializing,
        }
    }

    /// Initialize Application once event loop start running.
    pub fn init(&mut self, active_event_loop: Option<&ActiveEventLoop>) {
        if let Some(path) = &self.servoshell_preferences.places_file {
            crate::places::init(path.clone(), self.waker.clone());
        }
        crate::content::init(
            self.servoshell_preferences
                .places_file
                .as_deref()
                .and_then(std::path::Path::parent),
            self.waker.clone(),
        );
        let mut protocol_registry = ProtocolRegistry::default();
        let _ = protocol_registry.register(
            "urlinfo",
            protocols::urlinfo::UrlInfoProtocolHander::default(),
        );
        let _ =
            protocol_registry.register("servo", protocols::servo::ServoProtocolHandler::default());
        let _ = protocol_registry.register(
            "resource",
            protocols::resource::ResourceProtocolHandler::default(),
        );
        for scheme in ["chrome-extension", "moz-extension"] {
            let _ = protocol_registry
                .register(scheme, crate::extensions::ExtensionProtocolHandler);
        }
        crate::extensions::init(
            self.opts.config_dir.as_deref(),
            &self.servoshell_preferences.install_extensions,
            self.waker.clone(),
        );

        let servo_builder = ServoBuilder::default()
            .opts(self.opts.clone())
            .preferences(self.preferences.clone())
            .protocol_registry(protocol_registry)
            .event_loop_waker(self.waker.clone());

        let servo = servo_builder.build();
        if let Some(config_dir) = &self.opts.config_dir {
            crate::prefs::persist_preference_changes(config_dir);
        }

        servo.setup_logging();

        let user_content_manager = Rc::new(UserContentManager::new(&servo));
        for script in load_userscripts(self.servoshell_preferences.userscripts_directory.as_deref())
            .expect("Loading userscripts failed")
        {
            user_content_manager.add_script(Rc::new(script));
        }

        for user_stylesheet in &self.servoshell_preferences.user_stylesheets {
            user_content_manager.add_stylesheet(user_stylesheet.clone());
        }

        let running_state = Rc::new(RunningAppState::new(
            servo,
            self.servoshell_preferences.clone(),
            self.waker.clone(),
            user_content_manager,
            self.preferences.clone(),
            #[cfg(feature = "gamepad")]
            self.event_loop_proxy
                .clone()
                .map(ServoshellGamepadDelegate::new)
                .map(Rc::new),
        ));
        if let Some(proxy) = &self.event_loop_proxy {
            super::menubar::install(proxy.clone(), &running_state);
        }
        let session = running_state.load_session();
        let restored_windows = session.as_ref().map_or(&[][..], |session| &session.windows);
        let initial_url = restored_windows
            .first()
            .and_then(|window| window.tabs[window.active].url())
            .unwrap_or_else(|| self.initial_url.as_url().clone());
        let platform_window = self.create_platform_window(initial_url.clone(), active_event_loop);

        #[cfg(feature = "webxr")]
        running_state.servo().register_webxr_registry(
            super::webxr::XrDiscoveryWebXrRegistry::new_boxed(
                platform_window.clone(),
                active_event_loop,
                &self.preferences,
            ),
        );

        if restored_windows.is_empty() {
            running_state.open_window(
                platform_window,
                TopLevelWebViewCreationRequest::WithUrl(initial_url),
                self.servoshell_preferences.private_window,
            );
        } else {
            running_state.open_restored_window(platform_window, &restored_windows[0]);
            for saved in &restored_windows[1..] {
                let url = saved.tabs[saved.active]
                    .url()
                    .expect("Checked by Session::load");
                let platform_window = self.create_platform_window(url, active_event_loop);
                running_state.open_restored_window(platform_window, saved);
            }
        }

        self.state = AppState::Running(running_state);
        super::exit_signals::install(self.waker.clone());
    }

    #[servo::servo_tracing::instrument(level = "debug", skip_all)]
    fn create_platform_window(
        &self,
        url: Url,
        active_event_loop: Option<&ActiveEventLoop>,
    ) -> Rc<dyn PlatformWindow> {
        assert_eq!(
            self.servoshell_preferences.headless,
            active_event_loop.is_none()
        );

        let Some(active_event_loop) = active_event_loop else {
            return HeadlessWindow::new(&self.servoshell_preferences);
        };

        HeadedWindow::new(
            &self.servoshell_preferences,
            active_event_loop,
            self.event_loop_proxy
                .clone()
                .expect("Should always have event loop proxy in headed mode."),
            url,
        )
    }

    /// Block until the next event, or until a background tab is due to be unloaded or the
    /// session is due to be saved.
    fn control_flow(&self) -> ControlFlow {
        match &self.state {
            AppState::Running(state) => [state.unload_idle_tabs(), state.save_session_when_idle()]
                .into_iter()
                .flatten()
                .min()
                .map_or(ControlFlow::Wait, ControlFlow::WaitUntil),
            _ => ControlFlow::Wait,
        }
    }

    pub fn pump_servo_event_loop(&mut self, active_event_loop: Option<&ActiveEventLoop>) -> bool {
        let AppState::Running(state) = &self.state else {
            return false;
        };

        if super::exit_signals::take_exit_request() {
            state.schedule_exit();
        }

        let create_platform_window = |url: Url| self.create_platform_window(url, active_event_loop);
        if !state.spin_event_loop(Some(&create_platform_window)) {
            if let Some(places) = crate::places::get() {
                places.shutdown();
            }
            crate::content::pdf::shutdown();
            self.state = AppState::Teardown(state.clone());
            return false;
        }
        true
    }
}

impl ApplicationHandler<AppEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        self.init(Some(event_loop));
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        window_event: WindowEvent,
    ) {
        let now = Instant::now();
        let _jank = JankScope("W", now);
        trace_winit_event!(
            window_event,
            "@{:?} (+{:?}) {window_event:?}",
            now - self.t_start,
            now - self.t
        );
        self.t = now;

        let AppState::Running(state) = &self.state else {
            return;
        };

        if let Some(window) = state.window(ServoShellWindowId::from(u64::from(window_id))) &&
            let Some(headed_window) = window.platform_window().as_headed_window()
        {
            headed_window.handle_winit_window_event(state.clone(), window, window_event);
        }

        if !self.pump_servo_event_loop(event_loop.into()) {
            event_loop.exit();
        }
        // Block until the window gets an event
        event_loop.set_control_flow(self.control_flow());
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, app_event: AppEvent) {
        let _jank = JankScope("U", Instant::now());
        let AppState::Running(state) = &self.state else {
            return;
        };

        match app_event {
            AppEvent::Waker => (),
            AppEvent::Accessibility(ref event) => {
                if let Some(window) =
                    state.window(ServoShellWindowId::from(u64::from(event.window_id))) &&
                    let Some(headed_window) = window.platform_window().as_headed_window()
                {
                    headed_window.handle_winit_app_event(state.clone(), app_event);
                }
            },
            AppEvent::RequestRepaint(window_id) => {
                if let Some(window) = state.window(window_id) {
                    window.set_needs_repaint();
                }
            },
            AppEvent::Menu(action) => super::menubar::perform(state, action),
            #[cfg(feature = "gamepad")]
            AppEvent::Gamepad(event, gamepad_name, gamepad_index) => {
                state.handle_gamepad_events(event, gamepad_name, gamepad_index);
            },
        }

        if !self.pump_servo_event_loop(event_loop.into()) {
            event_loop.exit();
        }

        // Block until the window gets an event
        event_loop.set_control_flow(self.control_flow());
    }

    fn new_events(&mut self, event_loop: &ActiveEventLoop, cause: winit::event::StartCause) {
        if matches!(cause, winit::event::StartCause::ResumeTimeReached { .. }) {
            let _jank = JankScope("N", Instant::now());
            if !self.pump_servo_event_loop(event_loop.into()) {
                event_loop.exit();
            }
            event_loop.set_control_flow(self.control_flow());
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        if !self.preferences.network_http_disk_cache.is_empty() &&
            let AppState::Teardown(state) = &self.state
        {
            state.servo.network_manager().store_http_cache_to_disk();
        }
        self.state = AppState::ShuttingDown;
    }
}

/// Logs a main-thread event handler that ran for 8 ms or more (`FERRATE_JANK_LOG`).
struct JankScope(&'static str, Instant);

impl Drop for JankScope {
    fn drop(&mut self) {
        super::tracing::jank::log(self.0, &[self.1], 8.0);
    }
}

fn load_userscripts(userscripts_directory: Option<&Path>) -> std::io::Result<Vec<UserScript>> {
    let mut userscripts = Vec::new();
    if let Some(userscripts_directory) = &userscripts_directory {
        let mut files = std::fs::read_dir(userscripts_directory)?
            .map(|e| e.map(|entry| entry.path()))
            .collect::<Result<Vec<_>, _>>()?;
        files.sort_unstable();
        for file in files {
            let script = std::fs::read_to_string(&file)?;
            userscripts.push(UserScript::new(script, Some(file)));
        }
    }
    Ok(userscripts)
}
