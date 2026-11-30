/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, LazyCell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{RecvTimeoutError, Sender};
use embedder_traits::{EventLoopWaker, RefreshDriver};
use log::warn;
use servo_constellation_traits::EmbedderToConstellationMessage;
use timers::{BoxedTimerCallback, TimerEventRequest, TimerScheduler};

use crate::painter::Painter;
use crate::webview_renderer::WebViewRenderer;

/// The [`BaseRefreshDriver`] is a "base class" for [`RefreshDriver`] trait
/// implementations. It encapsulates shared behavior so that it does not have to be
/// implemented by all trait implementations. It is responsible for providing
/// [`RefreshDriver`] implementations with a callback that is used to wake up the event
/// loop and trigger frame readiness.
pub(crate) struct BaseRefreshDriver {
    /// Whether or not the [`BaseRefreshDriver`] is waiting for a frame. Once the [`RefreshDriver`]
    /// informs the base that a frame start happened, this becomes false.
    waiting_for_frame: Arc<AtomicBool>,
    /// An [`EventLooperWaker`] which alerts the main UI event loop when a frame start occurs.
    event_loop_waker: Box<dyn EventLoopWaker>,
    /// A list of internal observers that watch for frame starts.
    observers: RefCell<Vec<Rc<dyn RefreshDriverObserver>>>,
    /// The implementation of the [`RefreshDriver`]. By default this is a simple timer, but the
    /// embedder can install a custom driver, such as one that is run via the hardware vsync signal.
    refresh_driver: Rc<dyn RefreshDriver>,
    /// When the latest frame started, taken when the [`RefreshDriver`] signals it (at the
    /// vblank, with a display link), and how long frames last.
    frame_time: Arc<Mutex<FrameTime>>,
}

/// When a frame started and how long a frame lasts. See [`BaseRefreshDriver::frame_time`].
#[derive(Clone, Copy)]
pub(crate) struct FrameTime {
    pub(crate) start: Instant,
    pub(crate) interval: Duration,
}

impl FrameTime {
    /// Note a frame start signaled at `now`. The signal comes a scheduling delay after the
    /// vblank, never before it, and the delay varies by a millisecond or more, which made smooth
    /// scrolls move by uneven steps (7% at full speed). So the start is predicted from the last
    /// one at the interval; a signal before the prediction (closer to the vblank) moves it half
    /// way there, a later one only by a sixteenth of the difference.
    /// ponytail: guesses the vblank from the signal times; the display link's own timestamps
    /// would be exact if `RefreshDriver` passed them on.
    fn observe(&mut self, now: Instant) {
        let since = now.saturating_duration_since(self.start);
        // A second signal in the same frame.
        if since < Duration::from_millis(4) {
            return;
        }
        // A faster display.
        if since < self.interval * 3 / 4 {
            self.interval = since;
            self.start = now;
            return;
        }
        let frames = (since.as_secs_f64() / self.interval.as_secs_f64()).round();
        // Nothing observed frames for a while: start over.
        if frames > 4.0 {
            self.start = now;
            return;
        }
        let predicted = self.start + self.interval.mul_f64(frames);
        let start = match now.checked_duration_since(predicted) {
            Some(late) => predicted + late / 16,
            None => predicted - (predicted - now) / 2,
        };
        self.interval = (self.interval * 15 + (start - self.start).div_f64(frames)) / 16;
        self.start = start;
    }

    /// The start of the frame before this one.
    pub(crate) fn previous_start(&self) -> Instant {
        self.start.checked_sub(self.interval).unwrap_or(self.start)
    }
}

impl BaseRefreshDriver {
    pub(crate) fn new(
        event_loop_waker: Box<dyn EventLoopWaker>,
        refresh_driver: Option<Rc<dyn RefreshDriver>>,
        timer_refresh_driver: &LazyCell<Rc<TimerRefreshDriver>>,
    ) -> Self {
        let refresh_driver = refresh_driver.unwrap_or_else(|| (**timer_refresh_driver).clone());
        Self {
            waiting_for_frame: Arc::new(AtomicBool::new(false)),
            event_loop_waker,
            observers: Default::default(),
            refresh_driver,
            frame_time: Arc::new(Mutex::new(FrameTime {
                start: Instant::now(),
                interval: Duration::from_micros(16_667),
            })),
        }
    }

    /// When the latest frame started and how long frames last. Animations that Paint runs
    /// itself (smooth scrolls) are sampled at the frame start rather than at the time their
    /// step happens to run, which varies with what else the main thread is doing, so that
    /// they move by even steps from one display refresh to the next, as Gecko samples APZ
    /// animations with the vsync time.
    ///
    /// A paint can run a frame or more after the frame start it was woken for (a long task, or
    /// a present held for the next refresh), and frames that nothing observed were not signaled:
    /// the frame is then the latest one that started by now at the same interval.
    pub(crate) fn frame_time(&self) -> FrameTime {
        let mut frame_time = *self.frame_time.lock().unwrap();
        let frames = (Instant::now() - frame_time.start).as_secs_f64() /
            frame_time.interval.as_secs_f64();
        frame_time.start += frame_time.interval.mul_f64(frames.floor());
        frame_time
    }

    pub(crate) fn add_observer(&self, observer: Rc<dyn RefreshDriverObserver>) {
        let mut observers = self.observers.borrow_mut();
        let index = match observer.ticks_script() {
            true => observers.len(),
            false => observers
                .iter()
                .position(|observer| observer.ticks_script())
                .unwrap_or(observers.len()),
        };
        observers.insert(index, observer);

        // If this is the first observer, make sure to observe the next frame.
        if observers.len() == 1 {
            self.observe_next_frame();
        }
    }

    /// Notify the observers that a frame is about to be painted. Returns whether they were
    /// notified, which they are not while waiting for the next frame to start. When they
    /// are not notified, it is the caller's responsibility to ensure that a paint happens
    /// once the next frame starts, so that the observers are notified then.
    pub(crate) fn notify_will_paint(&self, painter: &mut Painter) -> bool {
        // If we are still waiting for the frame to timeout this paint was caused for some
        // non-animation related reason and we should wait until the frame start to notify the
        // observers.
        if self.wait_to_paint() {
            return false;
        }

        // Limit the borrow of `self.observers` to the minimum here.
        let still_has_observers = {
            let mut observers = self.observers.borrow_mut();
            observers.retain(|observer| observer.frame_started(painter));
            !observers.is_empty()
        };

        if still_has_observers {
            self.observe_next_frame();
        }
        true
    }

    fn observe_next_frame(&self) {
        self.waiting_for_frame.store(true, Ordering::Relaxed);

        let waiting_for_frame = self.waiting_for_frame.clone();
        let event_loop_waker = self.event_loop_waker.clone_box();
        let frame_time = self.frame_time.clone();
        self.refresh_driver.observe_next_frame(Box::new(move || {
            frame_time.lock().unwrap().observe(Instant::now());
            waiting_for_frame.store(false, Ordering::Relaxed);
            event_loop_waker.wake();
        }));
    }

    /// Whether or not the renderer should trigger a message to the embedder to request a
    /// repaint. This might be true if we are animating and we are still waiting for a new
    /// frame from the `RefreshDriver`.
    pub(crate) fn wait_to_paint(&self) -> bool {
        !self.observers.borrow().is_empty() && self.waiting_for_frame.load(Ordering::Relaxed)
    }

    /// Whether observers are waiting for a frame that has started but has not been painted.
    pub(crate) fn frame_started(&self) -> bool {
        !self.observers.borrow().is_empty() && !self.waiting_for_frame.load(Ordering::Relaxed)
    }
}

/// A [`RefreshDriverObserver`] is an internal subscriber to frame start signals from the
/// [`RefreshDriver`]. Examples of these kind of observers would be one that triggers new
/// animation frames right after vsync signals or one that handles touch interactions once
/// per frame.
pub(crate) trait RefreshDriverObserver {
    /// Informs the observer that a new frame has started. The observer should return
    /// `true` to keep observing or `false` if wants to stop observing and should be
    /// removed by the [`BaseRefreshDriver`].
    fn frame_started(&self, painter: &mut Painter) -> bool;

    /// Whether this observer sends script its animation tick. Such observers are notified after
    /// the others, so that the scroll offsets of a frame's smooth-scroll or fling step reach
    /// script before the tick that runs the frame's requestAnimationFrame callbacks: otherwise a
    /// callback could read the previous frame's scroll position, and the next one two frames'
    /// movement at once.
    fn ticks_script(&self) -> bool {
        false
    }
}

/// The [`AnimationRefreshDriverObserver`] is the default implementation of a
/// [`RefreshDriver`] on systems without vsync hardware integration. It has a very basic
/// way of triggering frames using a timer. It prevents new animation frames until the
/// timer has fired.
pub(crate) struct AnimationRefreshDriverObserver {
    /// The channel on which messages can be sent to the Constellation.
    pub(crate) constellation_sender: Sender<EmbedderToConstellationMessage>,

    /// Whether or not we are currently animating via a timer.
    pub(crate) animating: Cell<bool>,
}

impl AnimationRefreshDriverObserver {
    pub(crate) fn new(constellation_sender: Sender<EmbedderToConstellationMessage>) -> Self {
        Self {
            constellation_sender,
            animating: Default::default(),
        }
    }

    /// Returns whether this observer has to be added to the refresh driver. The animation is
    /// ticked at the next frame start, not now: a tick here, outside the display's frame starts,
    /// ran requestAnimationFrame callbacks requested outside a callback (from a timer, a promise
    /// or an event) at once, every time, as fast as the page asked again.
    pub(crate) fn notify_animation_state_changed(
        &self,
        webview_renderer: &WebViewRenderer,
    ) -> bool {
        // If no other WebView is animating we will officially stop animating at the next frame
        // start.
        webview_renderer.animating() && !self.animating.replace(true)
    }
}

impl RefreshDriverObserver for AnimationRefreshDriverObserver {
    fn ticks_script(&self) -> bool {
        true
    }

    fn frame_started(&self, painter: &mut Painter) -> bool {
        // If any WebViews are animating ask them to paint again for another animation tick.
        let animating_webviews = painter.animating_webviews();

        // If nothing is animating any longer, update our state and exit early without requesting
        // any new frames.
        if animating_webviews.is_empty() {
            self.animating.set(false);
            return false;
        }

        // Request new animation frames from all animating WebViews.
        if let Err(error) =
            self.constellation_sender
                .send(EmbedderToConstellationMessage::TickAnimation(
                    animating_webviews,
                ))
        {
            warn!("Sending tick to constellation failed ({error:?}).");
            return false;
        }

        self.animating.set(true);
        true
    }
}

enum TimerThreadMessage {
    Request(TimerEventRequest),
    Quit,
}

/// A thread that manages a [`TimerScheduler`] running in the background of the
/// [`RefreshDriver`]. This is necessary because we need a reliable way of waking up the
/// embedder's main thread, which may just be sleeping until the `EventLoopWaker` asks it
/// to wake up.
///
/// It would be nice to integrate this somehow into the embedder thread, but it would
/// require both some communication with the embedder and for all embedders to be well
/// behave respecting wakeup timeouts -- a bit too much to ask at the moment.
pub(crate) struct TimerRefreshDriver {
    sender: Sender<TimerThreadMessage>,
    join_handle: Option<JoinHandle<()>>,
}

impl Default for TimerRefreshDriver {
    fn default() -> Self {
        let (sender, receiver) = crossbeam_channel::unbounded::<TimerThreadMessage>();
        let join_handle = thread::Builder::new()
            .name(String::from("PaintTimerThread"))
            .spawn(move || {
                let mut scheduler = TimerScheduler::default();

                loop {
                    let recv_result = match scheduler.next_deadline() {
                        Some(deadline) => receiver.recv_deadline(deadline),
                        None => receiver.recv().map_err(|_| RecvTimeoutError::Disconnected),
                    };
                    match recv_result {
                        Ok(TimerThreadMessage::Request(request)) => {
                            scheduler.schedule_timer(request);
                        },
                        Err(RecvTimeoutError::Timeout) => scheduler.dispatch_completed_timers(),
                        Ok(TimerThreadMessage::Quit) | Err(RecvTimeoutError::Disconnected) => {
                            return;
                        },
                    }
                }
            })
            .expect("Could not create RefreshDriver timer thread.");

        Self {
            sender,
            join_handle: Some(join_handle),
        }
    }
}

impl TimerRefreshDriver {
    pub(crate) fn queue_timer(&self, duration: Duration, callback: BoxedTimerCallback) {
        let _ = self
            .sender
            .send(TimerThreadMessage::Request(TimerEventRequest {
                callback,
                duration,
            }));
    }
}

impl RefreshDriver for TimerRefreshDriver {
    fn observe_next_frame(&self, new_start_frame_callback: Box<dyn Fn() + Send + 'static>) {
        const FRAME_DURATION: Duration = Duration::from_millis(1000 / 120);
        self.queue_timer(FRAME_DURATION, new_start_frame_callback);
    }
}

impl Drop for TimerRefreshDriver {
    fn drop(&mut self) {
        let _ = self.sender.send(TimerThreadMessage::Quit);
        if let Some(join_handle) = self.join_handle.take() {
            let _ = join_handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_starts_follow_the_vblank_not_the_signal_delay() {
        let vblank = Duration::from_micros(16_667);
        let origin = Instant::now();
        let mut frame_time = FrameTime {
            start: origin,
            interval: Duration::from_micros(16_000),
        };
        let mut previous = origin;
        for frame in 1..200u32 {
            // Signals 0-2 ms late, unevenly.
            let delay = Duration::from_micros(u64::from(frame * 7919 % 2000));
            frame_time.observe(origin + vblank * frame + delay);
            if frame > 30 {
                let step = (frame_time.start - previous).as_secs_f64() * 1000.0;
                assert!((step - 16.667).abs() < 0.3, "{frame}: {step}");
            }
            previous = frame_time.start;
        }
    }
}
