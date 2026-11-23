/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::DocumentBinding::DocumentMethods;
use script_bindings::codegen::GenericBindings::WindowBinding::WindowMethods;
use script_bindings::inheritance::Castable;
use script_bindings::reflector::reflect_dom_object_with_proto;
use script_bindings::root::DomRoot;
use stylo_atoms::Atom;

use crate::dom::animationeffect::AnimationEffect;
use crate::dom::bindings::codegen::Bindings::AnimationBinding::{
    AnimationMethods, AnimationPlayState, AnimationReplaceState,
};
use crate::dom::bindings::error::{Error, ErrorResult};
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::document::RenderingUpdateReason;
use crate::dom::element::Element;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise, TracedPromise};
use crate::dom::types::{AnimationTimeline, KeyframeEffect};
use crate::dom::window::Window;
use crate::realms::enter_auto_realm;
use crate::runtime::job_queue::MicrotaskRunnable;

/// <https://drafts.csswg.org/web-animations-1/#animation>
///
/// ponytail: this is the timing model only (play state, current time, promises, events and
/// `getAnimations()`). The keyframes are not applied to the target's style, so `animate()`
/// leaves the element at its base style; applying them needs script-driven animations in
/// Stylo's `ElementAnimationSet`.
#[dom_struct]
pub(crate) struct Animation {
    event_target: EventTarget,

    /// <https://drafts.csswg.org/web-animations-1/#timeline>
    timeline: MutNullableDom<AnimationTimeline>,

    /// <https://drafts.csswg.org/web-animations-1/#animation-associated-effect>
    associated_effect: MutNullableDom<AnimationEffect>,

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-id>
    id: DomRefCell<DOMString>,

    /// <https://drafts.csswg.org/web-animations-1/#animation-start-time>, in milliseconds.
    start_time: Cell<Option<f64>>,

    /// <https://drafts.csswg.org/web-animations-1/#animation-hold-time>, in milliseconds.
    hold_time: Cell<Option<f64>>,

    /// <https://drafts.csswg.org/web-animations-1/#playback-rate>
    playback_rate: Cell<f64>,

    /// <https://drafts.csswg.org/web-animations-1/#current-ready-promise>
    ready_promise: DomRefCell<Option<TracedPromise>>,

    /// <https://drafts.csswg.org/web-animations-1/#current-finished-promise>
    finished_promise: DomRefCell<Option<TracedPromise>>,

    /// Whether the finished promise and the finish event have been delivered for the current run.
    finish_notified: Cell<bool>,

    /// A finish notification microtask is queued.
    finish_microtask_pending: Cell<bool>,

    /// <https://drafts.csswg.org/web-animations-1/#pending-play-task>, or pause task.
    pending_task: Cell<Option<PendingTask>>,

    /// Bumped on every change to the timing, so that a scheduled finish check that is out of
    /// date does nothing.
    generation: Cell<u32>,
}

/// Runs the finish notification steps of an animation in a microtask.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct FinishNotificationMicrotask {
    animation: Dom<Animation>,
}

impl MicrotaskRunnable for FinishNotificationMicrotask {
    fn handler(&self, cx: &mut JSContext) {
        let mut realm = enter_auto_realm(cx, &*self.animation);
        let cx = &mut realm;
        self.animation.finish_microtask_pending.set(false);
        self.animation.finish_notification_steps(cx);
    }
}

/// A play or pause waiting for the next rendering update, which commits it at the then current
/// timeline time.
#[derive(Clone, Copy, JSTraceable, MallocSizeOf, PartialEq)]
enum PendingTask {
    Play,
    Pause,
}

impl Animation {
    pub(crate) fn new_inherited() -> Self {
        Self {
            event_target: EventTarget::new_inherited(),
            timeline: Default::default(),
            associated_effect: Default::default(),
            id: Default::default(),
            start_time: Default::default(),
            hold_time: Default::default(),
            playback_rate: Cell::new(1.),
            ready_promise: Default::default(),
            finished_promise: Default::default(),
            finish_notified: Default::default(),
            finish_microtask_pending: Default::default(),
            pending_task: Default::default(),
            generation: Default::default(),
        }
    }

    fn new_with_proto(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
    ) -> DomRoot<Self> {
        reflect_dom_object_with_proto(cx, Box::new(Self::new_inherited()), global, proto)
    }

    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<Self> {
        Self::new_with_proto(cx, global, None)
    }

    /// <https://drafts.csswg.org/web-animations-1/#animation-set-the-timeline-of-an-animation>
    fn set_the_timeline(&self, timeline: Option<&AnimationTimeline>) {
        // FIXME: Implement this fully
        self.timeline.set(timeline);
    }

    /// <https://drafts.csswg.org/web-animations-1/#animation-set-the-associated-effect-of-an-animation>
    fn set_the_associated_effect(&self, effect: Option<&AnimationEffect>) {
        // FIXME: Implement this fully
        self.associated_effect.set(effect);
    }

    fn window(&self) -> DomRoot<Window> {
        DomRoot::downcast::<Window>(self.global()).expect("Animation is only exposed on Window")
    }

    /// The target element of the associated keyframe effect.
    pub(crate) fn target(&self) -> Option<DomRoot<Element>> {
        self.associated_effect
            .get()?
            .downcast::<KeyframeEffect>()?
            .target()
    }

    /// <https://drafts.csswg.org/web-animations-1/#associated-effect-end>
    fn effect_end(&self) -> f64 {
        self.associated_effect
            .get()
            .map_or(0., |effect| effect.end_time())
    }

    /// The timeline's current time in milliseconds. Document timelines advance once per
    /// rendering update.
    fn timeline_time(&self) -> Option<f64> {
        Some(self.timeline.get()?.current_time_in_seconds() * 1000.)
    }

    /// <https://drafts.csswg.org/web-animations-1/#animation-current-time>
    fn current_time(&self) -> Option<f64> {
        if let Some(hold_time) = self.hold_time.get() {
            return Some(hold_time);
        }
        let start_time = self.start_time.get()?;
        Some((self.timeline_time()? - start_time) * self.playback_rate.get())
    }

    /// <https://drafts.csswg.org/web-animations-1/#silently-set-the-current-time>
    fn silently_set_the_current_time(&self, seek_time: f64) {
        let rate = self.playback_rate.get();
        let timeline_time = self.timeline_time();
        if self.hold_time.get().is_some()
            || self.start_time.get().is_none()
            || timeline_time.is_none()
            || rate == 0.
        {
            self.hold_time.set(Some(seek_time));
        } else {
            self.start_time
                .set(timeline_time.map(|time| time - seek_time / rate));
        }
        if timeline_time.is_none() {
            self.start_time.set(None);
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#play-states>
    fn play_state(&self) -> AnimationPlayState {
        let current_time = self.current_time();
        if current_time.is_none()
            && self.start_time.get().is_none()
            && self.pending_task.get().is_none()
        {
            return AnimationPlayState::Idle;
        }
        if self.pending_task.get() == Some(PendingTask::Pause)
            || (self.start_time.get().is_none() && self.pending_task.get().is_none())
        {
            return AnimationPlayState::Paused;
        }
        let rate = self.playback_rate.get();
        if let Some(current_time) = current_time
            && ((rate > 0. && current_time >= self.effect_end())
                || (rate < 0. && current_time <= 0.))
        {
            return AnimationPlayState::Finished;
        }
        AnimationPlayState::Running
    }

    /// <https://drafts.csswg.org/web-animations-1/#relevant-animation>, approximated: playing,
    /// paused, or finished with a fill that keeps it in effect.
    pub(crate) fn is_relevant(&self) -> bool {
        match self.play_state() {
            AnimationPlayState::Idle => false,
            AnimationPlayState::Finished => self
                .associated_effect
                .get()
                .is_some_and(|effect| effect.fills_forwards()),
            _ => true,
        }
    }

    /// The promise in `slot`. A missing ready promise is a resolved one; a missing finished
    /// promise is pending.
    fn promise(
        &self,
        cx: &mut JSContext,
        slot: &DomRefCell<Option<TracedPromise>>,
    ) -> RootedPromise {
        if let Some(promise) = slot.borrow().as_ref() {
            return promise.root(cx);
        }
        let promise = Promise::new(cx, &self.global());
        if std::ptr::eq(slot, &self.ready_promise) {
            promise.resolve_native(cx, &DomRoot::from_ref(self));
        }
        *slot.borrow_mut() = Some(promise.to_traced());
        promise
    }

    /// Replaces the promise in `slot` with a new pending one, unless it is pending already.
    fn pending_promise(&self, cx: &mut JSContext, slot: &DomRefCell<Option<TracedPromise>>) {
        let pending = slot
            .borrow()
            .as_ref()
            .is_some_and(|promise| promise.root(cx).is_pending());
        if !pending {
            let promise = Promise::new(cx, &self.global());
            *slot.borrow_mut() = Some(promise.to_traced());
        }
    }

    fn resolve_ready_promise(&self, cx: &mut JSContext) {
        let promise = self.promise(cx, &self.ready_promise);
        if promise.is_pending() {
            promise.resolve_native(cx, &DomRoot::from_ref(self));
        }
    }

    fn timing_changed(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
    }

    /// Asks for a rendering update, where pending tasks run and the finished state is checked.
    fn request_update(&self) {
        let document = self.window().Document();
        document.add_script_animation(self);
        document.add_rendering_update_reason(RenderingUpdateReason::ScriptAnimationUpdate);
    }

    /// Asks for a rendering update when the animation is due to finish, so that it finishes on
    /// time even when nothing else renders.
    fn schedule_finish_check(&self) {
        let rate = self.playback_rate.get();
        let (Some(current_time), Some(_)) = (self.current_time(), self.start_time.get()) else {
            return;
        };
        let remaining = if rate > 0. {
            (self.effect_end() - current_time) / rate
        } else if rate < 0. {
            current_time / -rate
        } else {
            return;
        };
        if !remaining.is_finite() {
            return;
        }
        let this = Trusted::new(self);
        let generation = self.generation.get();
        self.global().run_steps_after_a_timeout(
            DOMString::from_static("animation"),
            remaining.max(0.).ceil() as i64,
            move |_, _| {
                let this = this.root();
                if this.generation.get() == generation {
                    this.request_update();
                }
            },
        );
    }

    /// Runs the pending task and checks the finished state. Called from
    /// <https://drafts.csswg.org/web-animations-1/#update-animations-and-send-events>.
    pub(crate) fn update(&self, cx: &mut JSContext) {
        let ready_time = self.timeline_time();
        match (self.pending_task.take(), ready_time) {
            // <https://drafts.csswg.org/web-animations-1/#playing-an-animation-section>, the
            // pending play task.
            (Some(PendingTask::Play), Some(ready_time)) => {
                let rate = self.playback_rate.get();
                if let Some(hold_time) = self.hold_time.get()
                    && rate != 0.
                {
                    self.start_time.set(Some(ready_time - hold_time / rate));
                    self.hold_time.set(None);
                } else if self.hold_time.get().is_some() {
                    self.start_time.set(Some(ready_time));
                }
                self.resolve_ready_promise(cx);
                self.timing_changed();
            },
            // The pending pause task.
            (Some(PendingTask::Pause), Some(ready_time)) => {
                if let (Some(start_time), None) = (self.start_time.get(), self.hold_time.get()) {
                    self.hold_time
                        .set(Some((ready_time - start_time) * self.playback_rate.get()));
                }
                self.start_time.set(None);
                self.resolve_ready_promise(cx);
                self.timing_changed();
            },
            // Without an active timeline, the task waits.
            (task, None) => self.pending_task.set(task),
            (None, _) => {},
        }
        self.update_the_finished_state(cx, false, false);
    }

    /// <https://drafts.csswg.org/web-animations-1/#update-an-animations-finished-state>
    fn update_the_finished_state(
        &self,
        cx: &mut JSContext,
        did_seek: bool,
        synchronously_notify: bool,
    ) {
        let rate = self.playback_rate.get();
        let end = self.effect_end();
        // Step 2. If the animation has a resolved start time and no pending play task, and its
        // current time is past the end in the direction of playback, clamp it through the hold
        // time.
        if let (Some(current_time), Some(_), None) = (
            self.current_time(),
            self.start_time.get(),
            self.pending_task.get(),
        ) {
            if rate > 0. && current_time >= end {
                let previous = self.hold_time.get().unwrap_or(f64::NEG_INFINITY);
                self.hold_time.set(Some(if did_seek {
                    current_time
                } else {
                    end.max(previous)
                }));
            } else if rate < 0. && current_time <= 0. {
                self.hold_time
                    .set(Some(if did_seek { current_time } else { 0. }));
            } else if rate != 0. && did_seek && self.hold_time.get().is_some() {
                if let Some(timeline_time) = self.timeline_time() {
                    self.start_time
                        .set(Some(timeline_time - current_time / rate));
                }
                self.hold_time.set(None);
            } else if self.hold_time.get().is_none() {
                self.schedule_finish_check();
            }
        }
        if self.play_state() != AnimationPlayState::Finished {
            if self.finish_notified.replace(false) {
                // Left the finished state: the next finish gets a new promise.
                self.pending_promise(cx, &self.finished_promise);
            }
            return;
        }
        // Steps 5-6. Run the finish notification steps now, or in a microtask.
        if self.finish_notified.get() {
            return;
        }
        if synchronously_notify {
            self.finish_notification_steps(cx);
        } else if !self.finish_microtask_pending.replace(true) {
            self.global().enqueue_microtask(
                cx,
                Box::new(FinishNotificationMicrotask {
                    animation: Dom::from_ref(self),
                }),
            );
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#finish-notification-steps>: resolve the
    /// finished promise and queue a finish event, once per run.
    fn finish_notification_steps(&self, cx: &mut JSContext) {
        if self.play_state() != AnimationPlayState::Finished || self.finish_notified.replace(true) {
            return;
        }
        let promise = self.promise(cx, &self.finished_promise);
        if promise.is_pending() {
            promise.resolve_native(cx, &DomRoot::from_ref(self));
        }
        self.queue_event(Atom::from("finish"));
    }

    // ponytail: a plain Event rather than AnimationPlaybackEvent (no currentTime/timelineTime).
    fn queue_event(&self, name: Atom) {
        self.global()
            .task_manager()
            .dom_manipulation_task_source()
            .queue_simple_event(self.upcast(), name);
    }

    /// <https://drafts.csswg.org/web-animations-1/#play-an-animation>
    pub(crate) fn play_an_animation(&self, cx: &mut JSContext, auto_rewind: bool) -> ErrorResult {
        let rate = self.playback_rate.get();
        let end = self.effect_end();
        let current_time = self.current_time();
        // Step 1. Let aborted pause be a boolean flag that is true if animation has a pending
        // pause task, and false otherwise.
        let aborted_pause = self.pending_task.get() == Some(PendingTask::Pause);
        // Steps 4-5. Let seek time be the time to rewind to, if any.
        let seek_time =
            if rate > 0. && auto_rewind && current_time.is_none_or(|time| time < 0. || time >= end)
            {
                Some(0.)
            } else if rate < 0.
                && auto_rewind
                && current_time.is_none_or(|time| time <= 0. || time > end)
            {
                if end == f64::INFINITY {
                    return Err(Error::InvalidState(None));
                }
                Some(end)
            } else if rate == 0. && current_time.is_none() {
                Some(0.)
            } else {
                None
            };
        // Step 6. If seek time is resolved, set the hold time to it.
        if let Some(seek_time) = seek_time {
            self.hold_time.set(Some(seek_time));
        }
        // Step 7. If the hold time is resolved, make the start time unresolved.
        if self.hold_time.get().is_some() {
            self.start_time.set(None);
        }
        // Step 8. If there is a pending play or pause task, cancel it.
        let had_pending_task = self.pending_task.take().is_some();
        // Step 9. Nothing to do if the animation is already playing.
        if self.hold_time.get().is_none()
            && seek_time.is_none()
            && !aborted_pause
            && !had_pending_task
        {
            return Ok(());
        }
        // Step 10. A new ready promise, unless the cancelled task's one is still pending.
        if !had_pending_task {
            self.pending_promise(cx, &self.ready_promise);
        }
        // Step 11. Schedule a pending play task.
        self.pending_task.set(Some(PendingTask::Play));
        self.timing_changed();
        self.request_update();
        // Step 12. Run the procedure to update an animation's finished state.
        self.update_the_finished_state(cx, false, false);
        Ok(())
    }

    /// <https://drafts.csswg.org/web-animations-1/#pause-an-animation>
    fn pause_an_animation(&self, cx: &mut JSContext) -> ErrorResult {
        // Step 1. If animation has a pending pause task, abort these steps.
        if self.pending_task.get() == Some(PendingTask::Pause) {
            return Ok(());
        }
        // Steps 3-4. Seek if the current time is unresolved.
        if self.current_time().is_none() {
            let seek_time = if self.playback_rate.get() >= 0. {
                0.
            } else {
                let end = self.effect_end();
                if end == f64::INFINITY {
                    return Err(Error::InvalidState(None));
                }
                end
            };
            self.hold_time.set(Some(seek_time));
        }
        // Steps 5-6. A cancelled pending play keeps its ready promise; otherwise make a new one.
        if self.pending_task.take() != Some(PendingTask::Play) {
            self.pending_promise(cx, &self.ready_promise);
        }
        // Step 7. Schedule a pending pause task.
        self.pending_task.set(Some(PendingTask::Pause));
        self.timing_changed();
        self.request_update();
        self.update_the_finished_state(cx, false, false);
        Ok(())
    }
}

impl AnimationMethods<crate::DomTypeHolder> for Animation {
    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-animation>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        _object: Option<HandleObject>,
        effect: Option<&AnimationEffect>,
        timeline: Option<Option<&AnimationTimeline>>,
    ) -> DomRoot<Self> {
        // Step 1. Let animation be a new Animation object.
        let animation = Animation::new(cx, window.upcast());

        // Step 2. Run the procedure to set the timeline of an animation on animation passing timeline
        // as the new timeline; or, if the timeline argument is missing, passing the default document
        // timeline of the Document associated with the Window that is the current global object.
        if let Some(timeline) = timeline.flatten() {
            animation.set_the_timeline(Some(timeline));
        } else {
            let document = window.document_unrooted(cx.no_gc());
            let timeline = document.Timeline();
            animation.set_the_timeline(Some(timeline.upcast()));
        }

        // Step 3. Run the procedure to set the associated effect of an animation on animation passing
        // source as the new effect.
        animation.set_the_associated_effect(effect);

        animation
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-id>
    fn Id(&self) -> DOMString {
        self.id.borrow().clone()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-id>
    fn SetId(&self, id: DOMString) {
        *self.id.borrow_mut() = id;
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-effect>
    fn GetEffect(&self) -> Option<DomRoot<AnimationEffect>> {
        self.associated_effect.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-effect>
    fn SetEffect(&self, effect: Option<&AnimationEffect>) {
        // > Setting this attribute updates the object’s associated effect using
        // > the procedure to set the associated effect of an animation.
        self.set_the_associated_effect(effect);
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-animation-effect-timeline-timeline>
    fn GetTimeline(&self) -> Option<DomRoot<AnimationTimeline>> {
        self.timeline.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-animation-effect-timeline-timeline>
    fn SetTimeline(&self, timeline: Option<&AnimationTimeline>) {
        // > Setting this attribute updates the object’s timeline using the procedure
        // > to set the timeline of an animation.
        self.set_the_timeline(timeline);
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-starttime>
    fn GetStartTime(&self) -> Option<Finite<f64>> {
        self.start_time.get().and_then(Finite::new)
    }

    /// <https://drafts.csswg.org/web-animations-1/#set-the-start-time>
    fn SetStartTime(&self, cx: &mut JSContext, start_time: Option<Finite<f64>>) {
        let start_time = start_time.map(|time| *time);
        let previous_current_time = self.current_time();
        // Setting the start time cancels a pending task and resolves the ready promise.
        if self.pending_task.take().is_some() {
            self.resolve_ready_promise(cx);
        }
        self.start_time.set(start_time);
        if start_time.is_some() {
            if self.playback_rate.get() != 0. {
                self.hold_time.set(None);
            }
        } else {
            self.hold_time.set(previous_current_time);
        }
        self.timing_changed();
        self.update_the_finished_state(cx, true, false);
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-currenttime>
    fn GetCurrentTime(&self) -> Option<Finite<f64>> {
        self.current_time().and_then(Finite::new)
    }

    /// <https://drafts.csswg.org/web-animations-1/#set-the-current-time>
    fn SetCurrentTime(&self, cx: &mut JSContext, current_time: Option<Finite<f64>>) -> ErrorResult {
        let current_time = current_time.map(|time| *time);
        // Step 1. If seek time is unresolved and the current time is resolved, throw a TypeError.
        let Some(seek_time) = current_time else {
            if self.current_time().is_some() {
                return Err(Error::Type(c"currentTime cannot be unset".to_owned()));
            }
            return Ok(());
        };
        self.silently_set_the_current_time(seek_time);
        self.timing_changed();
        self.update_the_finished_state(cx, true, false);
        Ok(())
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-playbackrate>
    fn PlaybackRate(&self) -> Finite<f64> {
        Finite::wrap(self.playback_rate.get())
    }

    /// <https://drafts.csswg.org/web-animations-1/#set-the-playback-rate>
    fn SetPlaybackRate(&self, cx: &mut JSContext, rate: Finite<f64>) {
        let rate = *rate;
        let previous_time = self.current_time();
        self.playback_rate.set(rate);
        if let Some(previous_time) = previous_time {
            self.silently_set_the_current_time(previous_time);
        }
        self.timing_changed();
        self.update_the_finished_state(cx, false, false);
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-playstate>
    fn PlayState(&self) -> AnimationPlayState {
        self.play_state()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-replacestate>
    fn ReplaceState(&self) -> AnimationReplaceState {
        AnimationReplaceState::Active
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-pending>
    fn Pending(&self) -> bool {
        self.pending_task.get().is_some()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-ready>
    fn Ready(&self, cx: &mut JSContext) -> RootedPromise {
        self.promise(cx, &self.ready_promise)
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-finished>
    fn Finished(&self, cx: &mut JSContext) -> RootedPromise {
        self.promise(cx, &self.finished_promise)
    }

    // <https://drafts.csswg.org/web-animations-1/#dom-animation-onfinish>
    event_handler!(finish, GetOnfinish, SetOnfinish);

    // <https://drafts.csswg.org/web-animations-1/#dom-animation-oncancel>
    event_handler!(cancel, GetOncancel, SetOncancel);

    // <https://drafts.csswg.org/web-animations-1/#dom-animation-onremove>
    event_handler!(remove, GetOnremove, SetOnremove);

    /// <https://drafts.csswg.org/web-animations-1/#cancel-an-animation>
    fn Cancel(&self, cx: &mut JSContext) {
        if self.play_state() != AnimationPlayState::Idle {
            // Step 1.1. Reset any pending tasks: reject the ready promise and replace it with a
            // resolved one.
            if self.pending_task.take().is_some() {
                let promise = self.promise(cx, &self.ready_promise);
                if promise.is_pending() {
                    promise.reject_error(cx, Error::Abort(None));
                    promise.set_promise_is_handled(cx);
                }
                self.ready_promise.borrow_mut().take();
            }
            // Steps 1.2-1.4. Reject the finished promise, marked as handled, and replace it.
            let promise = self.promise(cx, &self.finished_promise);
            if promise.is_pending() {
                promise.reject_error(cx, Error::Abort(None));
                promise.set_promise_is_handled(cx);
            }
            self.finished_promise.borrow_mut().take();
            // Step 1.5. Queue a cancel event.
            self.queue_event(atom!("cancel"));
        }
        // Steps 3-4. Make the hold time and the start time unresolved.
        self.hold_time.set(None);
        self.start_time.set(None);
        self.finish_notified.set(false);
        self.timing_changed();
    }

    /// <https://drafts.csswg.org/web-animations-1/#finish-an-animation>
    fn Finish(&self, cx: &mut JSContext) -> ErrorResult {
        let rate = self.playback_rate.get();
        let end = self.effect_end();
        // Step 1. If the playback rate is zero, or the playback rate is positive and the
        // associated effect end is infinity, throw an InvalidStateError.
        if rate == 0. || (rate > 0. && end == f64::INFINITY) {
            return Err(Error::InvalidState(None));
        }
        // Steps 3-4. Seek to the end in the direction of playback.
        self.silently_set_the_current_time(if rate > 0. { end } else { 0. });
        // Step 5. If the start time is unresolved and the timeline is active, resolve it.
        if self.start_time.get().is_none()
            && let Some(timeline_time) = self.timeline_time()
        {
            let limit = if rate > 0. { end } else { 0. };
            self.start_time.set(Some(timeline_time - limit / rate));
        }
        // Step 6. A pending task is cancelled and its ready promise resolved.
        if self.pending_task.take() == Some(PendingTask::Pause) && self.start_time.get().is_some() {
            self.hold_time.set(None);
        }
        self.resolve_ready_promise(cx);
        self.timing_changed();
        // Step 7. Update the finished state with did seek set to true and synchronously notify.
        self.update_the_finished_state(cx, true, true);
        Ok(())
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-play>
    fn Play(&self, cx: &mut JSContext) -> ErrorResult {
        self.play_an_animation(cx, true)
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-pause>
    fn Pause(&self, cx: &mut JSContext) -> ErrorResult {
        self.pause_an_animation(cx)
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-updateplaybackrate>
    fn UpdatePlaybackRate(&self, cx: &mut JSContext, rate: Finite<f64>) {
        self.SetPlaybackRate(cx, rate);
    }

    /// <https://drafts.csswg.org/web-animations-1/#reverse-an-animation>
    fn Reverse(&self, cx: &mut JSContext) -> ErrorResult {
        let rate = self.playback_rate.get();
        self.SetPlaybackRate(cx, Finite::wrap(-rate));
        let result = self.play_an_animation(cx, true);
        if result.is_err() {
            self.SetPlaybackRate(cx, Finite::wrap(rate));
        }
        result
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-persist>
    fn Persist(&self) {}

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-commitstyles>
    fn CommitStyles(&self) {
        // Nothing to commit: the effect's values are not computed (see the struct comment).
    }
}
