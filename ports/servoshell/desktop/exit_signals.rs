/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Exit gracefully, as if the user quit, on SIGTERM and SIGINT, so that the session is saved.

use std::sync::atomic::{AtomicBool, Ordering};

use servo::EventLoopWaker;

static EXIT_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Whether a termination signal arrived since the last call.
pub(crate) fn take_exit_request() -> bool {
    EXIT_REQUESTED.swap(false, Ordering::Relaxed)
}

/// Deliver SIGTERM and SIGINT through a libdispatch source, whose handler runs outside of signal
/// context on a system worker thread, records the request and wakes the event loop.
#[cfg(target_os = "macos")]
#[expect(unsafe_code)]
pub(crate) fn install(waker: Box<dyn EventLoopWaker>) {
    use std::ffi::c_void;

    #[repr(C)]
    struct DispatchObject {
        _private: [u8; 0],
    }

    unsafe extern "C" {
        static _dispatch_source_type_signal: DispatchObject;
        fn dispatch_get_global_queue(identifier: isize, flags: usize) -> *mut DispatchObject;
        fn dispatch_source_create(
            source_type: *const DispatchObject,
            handle: usize,
            mask: usize,
            queue: *mut DispatchObject,
        ) -> *mut DispatchObject;
        fn dispatch_set_context(object: *mut DispatchObject, context: *mut c_void);
        fn dispatch_source_set_event_handler_f(
            source: *mut DispatchObject,
            handler: extern "C" fn(*mut c_void),
        );
        fn dispatch_resume(object: *mut DispatchObject);
    }

    extern "C" fn on_signal(context: *mut c_void) {
        EXIT_REQUESTED.store(true, Ordering::Relaxed);
        // SAFETY: `context` is the leaked waker set below, which lives for the whole process.
        unsafe { &*(context as *const Box<dyn EventLoopWaker>) }.wake();
    }

    let context = Box::into_raw(Box::new(waker)) as *mut c_void;
    for signal in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: The default action must be ignored for a dispatch signal source to see the
        // signal. The source and its context are never released.
        unsafe {
            libc::signal(signal, libc::SIG_IGN);
            let source = dispatch_source_create(
                &_dispatch_source_type_signal,
                signal as usize,
                0,
                dispatch_get_global_queue(0, 0),
            );
            dispatch_set_context(source, context);
            dispatch_source_set_event_handler_f(source, on_signal);
            dispatch_resume(source);
        }
    }
}

#[cfg(all(target_os = "linux", not(target_env = "ohos")))]
#[expect(unsafe_code)]
pub(crate) fn install(waker: Box<dyn EventLoopWaker>) {
    let waker: &'static dyn EventLoopWaker = Box::leak(waker);
    for signal in [libc::SIGTERM, libc::SIGINT] {
        // ponytail: waking the event loop from the signal handler is not strictly
        // async-signal-safe; a signalfd watched by the event loop would be.
        // SAFETY: The action only stores a flag and wakes the event loop.
        let _ = unsafe {
            signal_hook_registry::register(signal, move || {
                EXIT_REQUESTED.store(true, Ordering::Relaxed);
                waker.wake();
            })
        };
    }
}

#[cfg(not(any(
    target_os = "macos",
    all(target_os = "linux", not(target_env = "ohos"))
)))]
pub(crate) fn install(_: Box<dyn EventLoopWaker>) {}
