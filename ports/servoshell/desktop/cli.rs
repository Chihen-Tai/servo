/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::{env, panic};

use crate::desktop::app::App;
use crate::desktop::event_loop::ServoShellEventLoop;
use crate::panic_hook;
use crate::prefs::{ArgumentParsingResult, parse_command_line_arguments};

pub fn main() {
    #[cfg(target_os = "macos")]
    disable_app_nap();
    crate::crash_handler::install();
    crate::init_crypto();

    // TODO: once log-panics is released, can this be replaced by
    // log_panics::init()?
    panic::set_hook(Box::new(panic_hook::panic_hook));

    // Skip the first argument, which is the binary name.
    let args: Vec<String> = env::args().skip(1).collect();
    let (opts, preferences, servoshell_preferences) = match parse_command_line_arguments(&*args) {
        #[cfg(not(feature = "multiprocess"))]
        ArgumentParsingResult::ContentProcess(_) => {
            log::error!("IPC not enabled, cannot use contentprocesses");
            return;
        },
        #[cfg(feature = "multiprocess")]
        ArgumentParsingResult::ContentProcess(token) => {
            return servo::run_content_process(token);
        },
        ArgumentParsingResult::ChromeProcess(opts, preferences, servoshell_preferences) => {
            (opts, preferences, servoshell_preferences)
        },
        ArgumentParsingResult::Exit => {
            std::process::exit(0);
        },
        ArgumentParsingResult::ErrorParsing => {
            std::process::exit(1);
        },
    };

    crate::init_tracing(servoshell_preferences.tracing_filter.as_deref());

    let clean_shutdown = servoshell_preferences.clean_shutdown;
    let event_loop = match servoshell_preferences.headless {
        true => ServoShellEventLoop::headless(),
        false => ServoShellEventLoop::headed(),
    };

    let config_dir = opts.config_dir.clone();
    crate::desktop::update::start(config_dir.as_deref(), &preferences);
    {
        let mut app = App::new(opts, preferences, servoshell_preferences, &event_loop);
        event_loop.run_app(&mut app);
    }

    crate::desktop::update::install_staged(config_dir.as_deref());
    crate::platform::deinit(clean_shutdown)
}

/// Keep macOS App Nap off, as Firefox does (`RegisterEarlyUserDefaults` in Gecko's
/// MacApplicationDelegate.mm). App Nap starts about 30 s after the window is occluded or not
/// frontmost and then gives every timer up to 100 ms of slack, which throttles the visible tab
/// to ~8 frames and ~10 timer callbacks a second. Hidden tabs have their own throttling
/// (aligned 1 s timers, utility QoS, freezing), so App Nap only ever hit the tab the user
/// left on screen. Must run before AppKit reads the defaults.
#[cfg(target_os = "macos")]
fn disable_app_nap() {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    use objc2_foundation::NSString;

    let key = NSString::from_str("NSAppSleepDisabled");
    // SAFETY: plain Foundation calls with valid arguments; the autoreleased objects outlive
    // the calls that use them.
    unsafe {
        let yes: *mut AnyObject = msg_send![class!(NSNumber), numberWithBool: true];
        let defaults: *mut AnyObject = msg_send![class!(NSDictionary), dictionaryWithObject: yes, forKey: &*key];
        let user_defaults: *mut AnyObject = msg_send![class!(NSUserDefaults), standardUserDefaults];
        let _: () = msg_send![user_defaults, registerDefaults: defaults];
    }
}
