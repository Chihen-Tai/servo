/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The `servoshell` test application.
//!
//! Creates a `Servo` instance with a example implementation of a working
//! web browser.
//!
//! This browser's implementation of `WindowMethods` is built on top
//! of [winit], the cross-platform windowing library.
//!
//! For the engine itself look next door in `components/servo/lib.rs`.
//!
//! [winit]: https://github.com/rust-windowing/winit

#[cfg(target_os = "windows")]
use windows_sys::Win32::System::Console;

fn main() {
    #[cfg(target_os = "windows")]
    // SAFETY: No safety related side effects or requirements.
    // See <https://learn.microsoft.com/en-au/windows/console/freeconsole#remarks>
    unsafe {
        // Free the console pop-up when started by double clicking.
        // If started from the command line, nothing would happen.
        let _ = Console::FreeConsole();
        // Try to attach to the console of the parent process.
        // If servo was started from the command line,
        // this would allow continous stdout/stderr output to be seen in the console.
        // Otherwise, the call will fail, which we can ignore.
        let _result = Console::AttachConsole(Console::ATTACH_PARENT_PROCESS);
    }
    #[cfg(target_os = "macos")]
    // SAFETY: this is the first thing `main` does; no other thread exists yet.
    unsafe {
        isolate_bundled_gstreamer();
    }
    // SAFETY: this is the first thing `main` does; no other thread exists yet.
    unsafe {
        use_playbin3();
    }
    cfg_if::cfg_if! {
        if #[cfg(not(any(target_os = "android", target_env = "ohos")))] {
            servoshell::main()
        } else {
            // Android: see ports/servoshell/egl/android/mod.rs.
            // OpenHarmony: see ports/servoshell/egl/ohos/mod.rs.
            println!(
                "Cannot run the servoshell `bin` executable on platforms such as \
                 Android or OpenHarmony. On these platforms you need to compile \
                 the servoshell library as a `cdylib` and integrate it with the \
                 platform app code into an `apk` (android) or `hap` (OpenHarmony).\
                 For Android `mach build` will do these steps automatically for you."
            );
        }
    }
}

/// Ferrate.app loads its GStreamer plugins by name from `Contents/MacOS/lib`. The bundled
/// libraries still carry the plugin, helper and GIO module paths of the machine that built them;
/// keep GStreamer and GIO from scanning those, and keep the plugin registry apart from
/// development builds.
#[cfg(target_os = "macos")]
unsafe fn isolate_bundled_gstreamer() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    if !exe
        .parent()
        .is_some_and(|dir| dir.ends_with("Contents/MacOS"))
    {
        return;
    }
    let missing = exe.with_file_name("lib").join("none");
    // SAFETY: the caller guarantees no other thread exists.
    unsafe {
        std::env::set_var("GST_PLUGIN_SYSTEM_PATH_1_0", &missing);
        std::env::set_var("GIO_MODULE_DIR", &missing);
        std::env::set_var("GST_REGISTRY_FORK", "no");
        if let Some(home) = std::env::var_os("HOME") {
            std::env::set_var(
                "GST_REGISTRY_1_0",
                std::path::Path::new(&home)
                    .join("Library/Caches/org.ferrate.Ferrate/gstreamer-registry.bin"),
            );
        }
    }
}

/// The Media Source Extensions source (`mse_source.rs`) expects playbin3 and decodebin3.
/// GstPlay uses playbin3 by default from GStreamer 1.24 on, but older versions, such as the
/// 1.22 that `mach bootstrap` installs on Windows, use playbin2 unless
/// `GST_PLAY_USE_PLAYBIN3` is set. With playbin2 every MSE stream fails with "not-linked",
/// so YouTube does not play. Ask for playbin3 everywhere, unless the user chose otherwise.
unsafe fn use_playbin3() {
    if std::env::var_os("GST_PLAY_USE_PLAYBIN3").is_none() {
        // SAFETY: the caller guarantees no other thread exists.
        unsafe {
            std::env::set_var("GST_PLAY_USE_PLAYBIN3", "1");
        }
    }
}
