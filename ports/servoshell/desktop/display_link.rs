/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! A [`RefreshDriver`] that starts frames at the display's vblank (CVDisplayLink), as Firefox's
//! and Chromium's macOS vsync sources do. The link runs only while frames are awaited, so an
//! idle window gets no vblank wakeups. Presents do not wait for the vblank
//! (`surfman::NON_BLOCKING_PRESENT`): frames are paced here instead.

use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex};

use dispatch2::DispatchQueue;
use objc2_core_foundation::CFRetained;
#[allow(deprecated)]
use objc2_core_video::{
    CVDisplayLink, CVDisplayLinkCreateWithCGDisplay, CVDisplayLinkSetOutputCallback,
    CVDisplayLinkStart, CVDisplayLinkStop, CVOptionFlags, CVReturn, CVTimeStamp,
    kCVReturnSuccess,
};
use servo::RefreshDriver;

#[derive(Default)]
struct State {
    callbacks: Vec<Box<dyn Fn() + Send>>,
    running: bool,
}

struct Shared {
    link: CFRetained<CVDisplayLink>,
    state: Mutex<State>,
}

// CVDisplayLink is a thread-safe CoreVideo object: it is started on the main thread and calls
// back on its own thread.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Shared {
    /// Stop the link if no frame was requested since the vblank that scheduled this. Runs on the
    /// main thread only, like `observe_next_frame`, so a stop and a start never race. The lock
    /// is released before stopping: CVDisplayLinkStop waits for a callback in flight, which may
    /// be waiting for the lock.
    #[allow(deprecated)]
    fn stop_if_idle(&self) {
        {
            let mut state = self.state.lock().unwrap();
            if !state.running || !state.callbacks.is_empty() {
                return;
            }
            state.running = false;
        }
        CVDisplayLinkStop(&self.link);
    }
}

pub(crate) struct DisplayLinkRefreshDriver(Arc<Shared>);

impl DisplayLinkRefreshDriver {
    /// `display_id` is the `CGDirectDisplayID` of the window's screen.
    // ponytail: bound to the screen the window opened on; follow screen changes
    // (CVDisplayLinkSetCurrentCGDisplay) if windows moved between displays of different rates matter.
    #[allow(deprecated)]
    pub(crate) fn new(display_id: u32) -> Option<Self> {
        let mut link = ptr::null_mut();
        if unsafe { CVDisplayLinkCreateWithCGDisplay(display_id, NonNull::from(&mut link)) } !=
            kCVReturnSuccess
        {
            return None;
        }
        let link = unsafe { CFRetained::from_raw(NonNull::new(link)?) };
        let shared = Arc::new(Shared {
            link,
            state: Mutex::default(),
        });
        unsafe {
            CVDisplayLinkSetOutputCallback(
                &shared.link,
                Some(vblank),
                Arc::as_ptr(&shared) as *mut c_void,
            )
        };
        surfman::NON_BLOCKING_PRESENT.store(true, std::sync::atomic::Ordering::Relaxed);
        Some(Self(shared))
    }
}

impl RefreshDriver for DisplayLinkRefreshDriver {
    #[allow(deprecated)]
    fn observe_next_frame(&self, callback: Box<dyn Fn() + Send + 'static>) {
        let mut state = self.0.state.lock().unwrap();
        state.callbacks.push(callback);
        if !state.running {
            state.running = true;
            CVDisplayLinkStart(&self.0.link);
        }
    }
}

impl Drop for DisplayLinkRefreshDriver {
    #[allow(deprecated)]
    fn drop(&mut self) {
        // After this no callback runs, so the context pointer is no longer used.
        CVDisplayLinkStop(&self.0.link);
    }
}

unsafe extern "C-unwind" fn vblank(
    _link: NonNull<CVDisplayLink>,
    _now: NonNull<CVTimeStamp>,
    _output_time: NonNull<CVTimeStamp>,
    _flags_in: CVOptionFlags,
    _flags_out: NonNull<CVOptionFlags>,
    context: *mut c_void,
) -> CVReturn {
    let shared = unsafe { &*(context as *const Shared) };
    let callbacks = std::mem::take(&mut shared.state.lock().unwrap().callbacks);
    if callbacks.is_empty() {
        // Nothing asked for this frame: stop until the next request.
        let shared = unsafe {
            Arc::increment_strong_count(context as *const Shared);
            Arc::from_raw(context as *const Shared)
        };
        DispatchQueue::main().exec_async(move || shared.stop_if_idle());
    }
    for callback in callbacks {
        callback();
    }
    kCVReturnSuccess
}
