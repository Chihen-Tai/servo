/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::collections::hash_map::Entry;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::Sender;
use embedder_traits::{
    AnimationState, InputEvent, InputEventAndId, InputEventId, InputEventResult,
    PaintHitTestResult, Scroll, TouchEvent, TouchEventType, ViewportDetails, WebViewPoint,
    WheelEvent, WheelMode,
};
use euclid::{Box2D, Rect, Scale, Size2D, Vector2D};
use log::{debug, warn};
use malloc_size_of::MallocSizeOf;
use paint_api::display_list::{ScrollTree, ScrollType};
use paint_api::viewport_description::{
    DEFAULT_PAGE_ZOOM, MAX_PAGE_ZOOM, MIN_PAGE_ZOOM, ViewportDescription,
};
use paint_api::{PipelineExitSource, SendableFrameTree, WebViewTrait};
use rustc_hash::FxHashMap;
use servo_base::id::{PipelineId, WebViewId};
use servo_constellation_traits::{
    EmbedderToConstellationMessage, ScrollStateUpdate, WindowSizeType,
};
use servo_geometry::{DeviceIndependentPixel, FastLayoutTransform, au_rect_to_f32_rect};
use style_traits::CSSPixel;
use webrender::RenderApi;
use webrender_api::units::{
    Au, DevicePixel, DevicePoint, DeviceRect, DeviceVector2D, LayoutTransform, LayoutVector2D,
    RectExt,
};
use webrender_api::{
    ApiHitTester, DocumentId, ExternalScrollId, PropertyBindingKey, ScrollLocation,
};

use crate::paint::RepaintReason;
use crate::painter::Painter;
use crate::pinch_zoom::PinchZoom;
use crate::pipeline_details::PipelineDetails;
use crate::refresh_driver::{BaseRefreshDriver, FrameTime};
use crate::touch::{
    PanPolicyInput, PendingTouchInputEvent, TouchHandler, TouchIdMoveTracking, TouchMoveAllowed,
    TouchSequenceState,
};

#[derive(Clone, Copy)]
pub(crate) struct ScrollEvent {
    /// Scroll by this offset, or to Start or End
    pub scroll: Scroll,
    /// Scroll the scroll node that is found at this point.
    pub point: DevicePoint,
    /// The kind of input that originated this scroll. `Touch` respects `touch-action`
    /// restrictions; `InputEvents` (mouse wheel, keyboard) does not.
    pub scroll_type: ScrollType,
}

#[derive(Clone, Copy)]
pub(crate) enum ScrollZoomEvent {
    /// A pinch zoom event that magnifies the view by the given factor from the given
    /// center point.
    PinchZoom(f32, DevicePoint),
    /// A scroll event that scrolls the scroll node at the given location by the
    /// given amount.
    Scroll(ScrollEvent),
}

#[derive(Clone, Debug)]
pub(crate) struct ScrollResult {
    pub hit_test_result: PaintHitTestResult,
    /// The [`ExternalScrollId`] of the node that was actually scrolled.
    ///
    /// Note that this is an inclusive ancestor of `external_scroll_id` in
    /// [`Self::hit_test_result`].
    pub external_scroll_id: ExternalScrollId,
    pub offset: LayoutVector2D,
}

#[derive(Debug, PartialEq)]
pub(crate) enum PinchZoomResult {
    DidPinchZoom,
    DidNotPinchZoom,
}

/// A renderer for a libservo `WebView`. This is essentially the [`ServoRenderer`]'s interface to a
/// libservo `WebView`, but the code here cannot depend on libservo in order to prevent circular
/// dependencies, which is why we store a `dyn WebViewTrait` here instead of the `WebView` itself.
pub(crate) struct WebViewRenderer {
    /// The [`WebViewId`] of the `WebView` associated with this [`WebViewDetails`].
    pub id: WebViewId,
    /// The renderer's view of the embedding layer `WebView` as a trait implementation,
    /// so that the renderer doesn't need to depend on the embedding layer. This avoids
    /// a dependency cycle.
    pub webview: Box<dyn WebViewTrait>,
    /// The root [`PipelineId`] of the currently displayed page in this WebView.
    pub root_pipeline_id: Option<PipelineId>,
    /// The rectangle of the [`WebView`] in device pixels, which is the viewport.
    pub rect: DeviceRect,
    /// Tracks details about each active pipeline that `Paint` knows about.
    pub pipelines: FxHashMap<PipelineId, PipelineDetails>,
    /// Pending scroll/zoom events.
    pending_scroll_zoom_events: Vec<ScrollZoomEvent>,
    /// A map of pending wheel events. These are events that have been sent to script,
    /// but are waiting for processing. When they are handled by script, they may trigger
    /// scroll events depending on whether `preventDefault()` was called on the event.
    /// The `bool` is whether the event scrolls smoothly (it came from a mouse wheel's notch).
    pending_wheel_events: FxHashMap<InputEventId, (WheelEvent, bool)>,
    /// The wheel gesture in progress over a document with non-passive wheel listeners.
    wheel_transaction: Option<WheelTransaction>,
    /// See [`Painter::hit_test_last_frame`].
    hit_tester: Arc<dyn ApiHitTester>,
    /// The smooth scrolls still animating: at most one keyboard or mouse-wheel scroll (see
    /// [`Self::start_smooth_scroll`]) and any number of script scrolls, one per scroll node (see
    /// [`Self::start_script_smooth_scroll`]).
    smooth_scrolls: Vec<SmoothScroll>,
    /// Whether [`Self::smooth_scroll_step`] is applying a step of a smooth scroll that has not
    /// ended, which [`Self::send_scroll_positions_to_layout_for_pipeline`] tells script.
    smooth_scroll_step_running: bool,
    /// Whether a smooth scroll started while none was running, so `Painter` has to start
    /// driving [`Self::smooth_scroll_step`] at frame starts.
    pub(crate) smooth_scroll_started: bool,
    /// Touch input state machine
    touch_handler: TouchHandler,
    /// "Desktop-style" zoom that resizes the viewport to fit the window.
    pub page_zoom: Scale<f32, CSSPixel, DeviceIndependentPixel>,
    /// "Mobile-style" zoom that does not reflow the page. When there is no [`PinchZoom`] a
    /// zoom factor of 1.0 is implied and the [`PinchZoom::transform`] will be the identity.
    pinch_zoom: PinchZoom,
    /// The HiDPI scale factor for the `WebView` associated with this renderer. This is controlled
    /// by the embedding layer.
    hidpi_scale_factor: Scale<f32, DeviceIndependentPixel, DevicePixel>,
    /// Whether or not this [`WebViewRenderer`] is hidden.
    hidden: bool,
    /// Whether or not this [`WebViewRenderer`] isn't throttled and has a pipeline with
    /// active animations or animation frame callbacks.
    animating: bool,
    /// A [`ViewportDescription`] for this [`WebViewRenderer`], which contains the limitations
    /// and initial values for zoom derived from the `viewport` meta tag in web content.
    viewport_description: ViewportDescription,
    /// The dimensions of the screen on which this WebView is rendering.
    screen_size: Size2D<f32, DevicePixel>,
    /// The [`PropertyBindingKey`] that this [`WebViewRenderer`] uses for pinch zoom.
    pinch_zoom_property_binding_key: PropertyBindingKey<LayoutTransform>,

    //
    // Data that is shared with the parent renderer.
    //
    /// The channel on which messages can be sent to the constellation.
    embedder_to_constellation_sender: Sender<EmbedderToConstellationMessage>,
    /// The [`BaseRefreshDriver`] which manages the painting of `WebView`s during animations.
    refresh_driver: Rc<BaseRefreshDriver>,
    /// The active webrender document.
    webrender_document: DocumentId,
}

impl WebViewRenderer {
    pub(crate) fn new(
        renderer_webview: Box<dyn WebViewTrait>,
        viewport_details: ViewportDetails,
        embedder_to_constellation_sender: Sender<EmbedderToConstellationMessage>,
        refresh_driver: Rc<BaseRefreshDriver>,
        webrender_document: DocumentId,
        pinch_zoom_property_binding_key: PropertyBindingKey<LayoutTransform>,
        hit_tester: Arc<dyn ApiHitTester>,
    ) -> Self {
        let hidpi_scale_factor = viewport_details.hidpi_scale_factor;
        let size = viewport_details.size * viewport_details.hidpi_scale_factor;
        let rect = DeviceRect::from_origin_and_size(DevicePoint::origin(), size);
        let webview_id = renderer_webview.id();
        Self {
            id: webview_id,
            webview: renderer_webview,
            root_pipeline_id: None,
            rect,
            pipelines: Default::default(),
            touch_handler: TouchHandler::new(webview_id),
            pending_scroll_zoom_events: Default::default(),
            pending_wheel_events: Default::default(),
            wheel_transaction: None,
            hit_tester,
            smooth_scrolls: Vec::new(),
            smooth_scroll_step_running: false,
            smooth_scroll_started: false,
            page_zoom: DEFAULT_PAGE_ZOOM,
            pinch_zoom: PinchZoom::new(rect),
            hidpi_scale_factor: Scale::new(hidpi_scale_factor.0),
            hidden: false,
            animating: false,
            viewport_description: Default::default(),
            screen_size: viewport_details.device_size,
            embedder_to_constellation_sender,
            refresh_driver,
            webrender_document,
            pinch_zoom_property_binding_key,
        }
    }

    fn hit_test(&self, webrender_api: &RenderApi, point: DevicePoint) -> Vec<PaintHitTestResult> {
        Painter::hit_test_at_point_with_api_and_document(
            webrender_api,
            self.webrender_document,
            point,
        )
    }

    pub(crate) fn animation_callbacks_running(&self) -> bool {
        self.pipelines
            .values()
            .any(PipelineDetails::animation_callbacks_running)
    }

    /// Whether this [`WebViewRenderer`] is animating. Note that hidden `WebView`s
    /// are never considered to be animating.
    pub(crate) fn animating(&self) -> bool {
        self.animating && !self.hidden()
    }

    pub(crate) fn hidden(&self) -> bool {
        self.hidden
    }

    /// Set whether this [`WebViewRenderer`] is in the hidden state or not. Return `true` if the
    /// value changed or `false` otherwise.
    pub(crate) fn set_hidden(&mut self, new_value: bool) -> bool {
        let old_value = std::mem::replace(&mut self.hidden, new_value);
        if new_value == old_value {
            return false;
        }

        let _ = self.embedder_to_constellation_sender.send(
            EmbedderToConstellationMessage::SetWebViewHidden(self.id, new_value),
        );
        self.update_animation_state();
        true
    }

    /// Returns the [`PipelineDetails`] for the given [`PipelineId`], creating it if needed.
    pub(crate) fn ensure_pipeline_details(
        &mut self,
        pipeline_id: PipelineId,
    ) -> &mut PipelineDetails {
        self.pipelines
            .entry(pipeline_id)
            .or_insert_with(PipelineDetails::new)
    }

    /// Record that `source` has reported `pipeline_id` as exited. Returns `true`
    /// once every source has done so and the pipeline details have been discarded,
    /// so that the caller can also drop the pipeline's scene state in WebRender.
    pub(crate) fn pipeline_exited(
        &mut self,
        pipeline_id: PipelineId,
        source: PipelineExitSource,
    ) -> bool {
        let pipeline = self.pipelines.entry(pipeline_id);
        let Entry::Occupied(mut pipeline) = pipeline else {
            return false;
        };

        pipeline.get_mut().exited.insert(source);

        // Do not remove pipeline details until both the Constellation and Script have
        // finished processing the pipeline shutdown. This prevents any followup messges
        // from re-adding the pipeline details and creating a zombie.
        if !pipeline.get().exited.is_all() {
            return false;
        }

        // Flush the LCP candidates when exiting pipeline.
        pipeline.get_mut().lcp_candidates.clear();

        pipeline.remove_entry();
        true
    }

    pub(crate) fn set_frame_tree(&mut self, frame_tree: &SendableFrameTree) {
        let pipeline_id = frame_tree.pipeline.id;
        let old_pipeline_id = self.root_pipeline_id.replace(pipeline_id);

        if old_pipeline_id != self.root_pipeline_id {
            debug!(
                "Updating webview ({:?}) from pipeline {:?} to {:?}",
                3, old_pipeline_id, self.root_pipeline_id
            );
        }

        self.set_frame_tree_on_pipeline_details(frame_tree, None);
    }

    pub(crate) fn send_scroll_positions_to_layout_for_pipeline(
        &self,
        pipeline_id: PipelineId,
        scrolled_node: ExternalScrollId,
    ) {
        let Some(details) = self.pipelines.get(&pipeline_id) else {
            return;
        };

        let offsets = details.scroll_tree.scroll_offsets();
        let script_scroll_generation = details.script_scroll_generation;

        // This might be true if we have not received a display list from the layout
        // associated with this pipeline yet. In that case, the layout is not ready to
        // receive scroll offsets anyway, so just save time and prevent other issues by
        // not sending them.
        if offsets.is_empty() {
            return;
        }

        let _ = self.embedder_to_constellation_sender.send(
            EmbedderToConstellationMessage::SetScrollStates(
                pipeline_id,
                ScrollStateUpdate {
                    scrolled_node,
                    offsets,
                    smooth_scrolling: self.smooth_scroll_step_running,
                    script_scroll_generation,
                },
            ),
        );
    }

    pub(crate) fn set_frame_tree_on_pipeline_details(
        &mut self,
        frame_tree: &SendableFrameTree,
        parent_pipeline_id: Option<PipelineId>,
    ) {
        let pipeline_id = frame_tree.pipeline.id;
        let pipeline_details = self.ensure_pipeline_details(pipeline_id);
        pipeline_details.pipeline = Some(frame_tree.pipeline.clone());
        pipeline_details.parent_pipeline_id = parent_pipeline_id;
        pipeline_details.children = frame_tree
            .children
            .iter()
            .map(|frame_tree| frame_tree.pipeline.id)
            .collect();

        for kid in &frame_tree.children {
            self.set_frame_tree_on_pipeline_details(kid, Some(pipeline_id));
        }
    }

    /// Sets or unsets the animations-running flag for the given pipeline. Returns
    /// true if the pipeline has started animating.
    pub(crate) fn change_pipeline_running_animations_state(
        &mut self,
        pipeline_id: PipelineId,
        animation_state: AnimationState,
    ) -> bool {
        let pipeline_details = self.ensure_pipeline_details(pipeline_id);
        let was_animating = pipeline_details.animating();
        match animation_state {
            AnimationState::AnimationsPresent => {
                pipeline_details.animations_running = true;
            },
            AnimationState::AnimationCallbacksPresent => {
                pipeline_details.animation_callbacks_running = true;
            },
            AnimationState::NoAnimationsPresent => {
                pipeline_details.animations_running = false;
            },
            AnimationState::AnimationCallbacksAbsent => {
                pipeline_details.animation_callbacks_running = false;
            },
        }
        let started_animating = !was_animating && pipeline_details.animating();

        self.update_animation_state();

        // It's important that an animation tick is triggered even if the
        // WebViewRenderer's overall animation state hasn't changed. It's possible that
        // the WebView was animating, but not producing new display lists. In that case,
        // no repaint will happen and thus no repaint will trigger the next animation tick.
        started_animating
    }

    /// Sets or unsets the throttled flag for the given pipeline. Returns
    /// true if the pipeline has started animating.
    pub(crate) fn set_throttled(&mut self, pipeline_id: PipelineId, throttled: bool) -> bool {
        let pipeline_details = self.ensure_pipeline_details(pipeline_id);
        let was_animating = pipeline_details.animating();
        pipeline_details.throttled = throttled;
        let started_animating = !was_animating && pipeline_details.animating();

        // Throttling a pipeline can cause it to be taken into the "not-animating" state.
        self.update_animation_state();

        // It's important that an animation tick is triggered even if the
        // WebViewRenderer's overall animation state hasn't changed. It's possible that
        // the WebView was animating, but not producing new display lists. In that case,
        // no repaint will happen and thus no repaint will trigger the next animation tick.
        started_animating
    }

    fn update_animation_state(&mut self) {
        self.animating = self.pipelines.values().any(PipelineDetails::animating);
        self.webview.set_animating(self.animating());
    }

    pub(crate) fn for_each_connected_pipeline(&self, callback: &mut impl FnMut(&PipelineDetails)) {
        if let Some(root_pipeline_id) = self.root_pipeline_id {
            self.for_each_connected_pipeline_internal(root_pipeline_id, callback);
        }
    }

    fn for_each_connected_pipeline_internal(
        &self,
        pipeline_id: PipelineId,
        callback: &mut impl FnMut(&PipelineDetails),
    ) {
        let Some(pipeline) = self.pipelines.get(&pipeline_id) else {
            return;
        };
        callback(pipeline);
        for child_pipeline_id in &pipeline.children {
            self.for_each_connected_pipeline_internal(*child_pipeline_id, callback);
        }
    }

    /// Update touch-based animations (currently just fling) during a `RefreshDriver`-based
    /// frame tick. Returns `true` if we should continue observing frames (the fling is ongoing)
    /// or `false` if we should stop observing frames (the fling has finished).
    pub(crate) fn update_touch_handling_at_new_frame_start(&mut self) -> bool {
        let Some(fling_action) = self.touch_handler.notify_new_frame_start() else {
            return false;
        };

        self.on_scroll_window_event(
            Scroll::Delta((-fling_action.delta).into()),
            fling_action.cursor,
            // Fling is a continuation of a touch pan, so it must respect
            // `touch-action` like the originating touch gesture.
            ScrollType::Touch,
        );
        true
    }

    fn dispatch_input_event_with_hit_testing(
        &mut self,
        render_api: &RenderApi,
        mut event: InputEventAndId,
    ) -> bool {
        let event_point = event
            .event
            .point()
            .map(|point| point.as_device_point(self.device_pixels_per_page_pixel()));
        let is_touch_down = matches!(
            &event.event,
            InputEvent::Touch(TouchEvent {
                event_type: TouchEventType::Down,
                ..
            })
        );
        let hit_test_result = match event_point {
            Some(point) => {
                let hit_test_result = match event.event {
                    InputEvent::Touch(_) => self.touch_handler.get_hit_test_result_cache_value(),
                    InputEvent::Wheel(_) | InputEvent::MouseMove(_) => {
                        Painter::hit_test_last_frame(&*self.hit_tester, point)
                            .into_iter()
                            .nth(0)
                    },
                    _ => None,
                }
                .or_else(|| self.hit_test(render_api, point).into_iter().nth(0));
                if hit_test_result.is_none() {
                    warn!("Empty hit test result for input event, ignoring.");
                    return false;
                }
                hit_test_result
            },
            None => None,
        };

        // For touch-down, capture the hit node's `touch-action` and scrollable
        // axes from the scroll tree so the pan axis-lock policy can be decided
        // at pan-start.
        if is_touch_down && let Some(hit) = &hit_test_result {
            let policy_input = self
                .pipelines
                .get(&hit.pipeline_id)
                .and_then(|pipeline_details| {
                    pipeline_details
                        .scroll_tree
                        .touch_action_and_scrollable_axes_for(hit.external_scroll_id)
                })
                .map(
                    |(touch_action, scrollable_x, scrollable_y)| PanPolicyInput {
                        touch_action,
                        scrollable_x,
                        scrollable_y,
                    },
                );
            if let Some(input) = policy_input {
                self.touch_handler.set_pan_policy_input(input);
            }
        }

        // Like other browsers' compositors, scroll right away unless a non-passive wheel
        // listener could cancel the scroll; script still gets the (then uncancelable) event.
        // Over a document with such a listener only the first event of a wheel gesture waits
        // for script (see `WheelTransaction`).
        if let (InputEvent::Wheel(wheel), Some(hit)) = (&mut event.event, &hit_test_result) {
            if !self
                .pipelines
                .get(&hit.pipeline_id)
                .is_some_and(|pipeline| pipeline.has_non_passive_wheel_listeners)
            {
                if let Some(wheel_event) = self.pending_wheel_events.remove(&event.id) {
                    self.scroll_for_wheel_event(wheel_event);
                }
            } else if WheelTransaction::scrolls_at_once(&mut self.wheel_transaction, event.id) {
                wheel.uncancelable = true;
                // With this event, any held back since the gesture's first one (on a timeout).
                self.scroll_for_held_wheel_events();
            }
        }

        if let Err(error) = self.embedder_to_constellation_sender.send(
            EmbedderToConstellationMessage::ForwardInputEvent(self.id, event, hit_test_result),
        ) {
            warn!("Sending event to constellation failed ({error:?}).");
            false
        } else {
            true
        }
    }

    pub(crate) fn notify_input_event(
        &mut self,
        render_api: &RenderApi,
        repaint_reason: &Cell<RepaintReason>,
        mut event_and_id: InputEventAndId,
    ) -> bool {
        if let InputEvent::Touch(touch_event) = event_and_id.event {
            return self.on_touch_event(render_api, repaint_reason, touch_event, event_and_id.id);
        }

        if let InputEvent::Wheel(wheel_event) = &mut event_and_id.event {
            // Line deltas come from the notches of a mouse wheel, already converted to pixels by
            // the embedder. They scroll smoothly, as in Firefox and Safari, and the page sees
            // pixel deltas, as for other wheels.
            let smooth = wheel_event.delta.mode == WheelMode::DeltaLine;
            wheel_event.delta.mode = WheelMode::DeltaPixel;
            self.pending_wheel_events
                .insert(event_and_id.id, (*wheel_event, smooth));
        }

        self.dispatch_input_event_with_hit_testing(render_api, event_and_id)
    }

    fn send_touch_event(
        &mut self,
        render_api: &RenderApi,
        event: TouchEvent,
        id: InputEventId,
    ) -> bool {
        let cancelable = event.is_cancelable();
        let event_type = event.event_type;

        let input_event_and_id = InputEventAndId {
            event: InputEvent::Touch(event),
            id,
        };

        let result = self.dispatch_input_event_with_hit_testing(render_api, input_event_and_id);

        // We only post-process events that are actually cancelable. Uncancelable ones
        // are processed immediately and can be ignored once they have been sent to the
        // Constellation.
        if cancelable && result {
            self.touch_handler
                .add_pending_touch_input_event(id, event.touch_id, event_type);
        }

        result
    }

    pub(crate) fn on_touch_event(
        &mut self,
        render_api: &RenderApi,
        repaint_reason: &Cell<RepaintReason>,
        event: TouchEvent,
        id: InputEventId,
    ) -> bool {
        let result = match event.event_type {
            TouchEventType::Down => self.on_touch_down(render_api, event, id),
            TouchEventType::Move => self.on_touch_move(render_api, event, id),
            TouchEventType::Up => self.on_touch_up(render_api, event, id),
            TouchEventType::Cancel => self.on_touch_cancel(render_api, event, id),
        };

        self.touch_handler
            .add_touch_move_refresh_observer_if_necessary(
                self.refresh_driver.clone(),
                repaint_reason,
            );
        result
    }

    fn on_touch_down(
        &mut self,
        render_api: &RenderApi,
        event: TouchEvent,
        id: InputEventId,
    ) -> bool {
        let point = event
            .point
            .as_device_point(self.device_pixels_per_page_pixel());
        self.touch_handler.on_touch_down(event.touch_id, point);
        self.send_touch_event(render_api, event, id)
    }

    fn on_touch_move(
        &mut self,
        render_api: &RenderApi,
        mut event: TouchEvent,
        id: InputEventId,
    ) -> bool {
        let point = event
            .point
            .as_device_point(self.device_pixels_per_page_pixel());
        let action = self.touch_handler.on_touch_move(
            event.touch_id,
            point,
            self.device_pixels_per_page_pixel_not_including_pinch_zoom()
                .get(),
        );
        if let Some(action) = action {
            // if first move processed and allowed, we directly process the move event,
            // without waiting for the script handler.
            if self
                .touch_handler
                .move_allowed(self.touch_handler.current_sequence_id)
            {
                // https://w3c.github.io/touch-events/#cancelability
                event.disable_cancelable();
                self.pending_scroll_zoom_events.push(action);
            }
        }
        let mut reached_constellation = false;
        // When the event is touchmove, if the script thread is processing the touch
        // move event, we skip sending the event to the script thread.
        // This prevents the script thread from stacking up for a large amount of time.
        if !self.touch_handler.is_handling_touch_move_for_touch_id(
            self.touch_handler.current_sequence_id,
            event.touch_id,
        ) {
            reached_constellation = self.send_touch_event(render_api, event, id);
            if reached_constellation && event.is_cancelable() {
                self.touch_handler.set_handling_touch_move_for_touch_id(
                    self.touch_handler.current_sequence_id,
                    event.touch_id,
                    TouchIdMoveTracking::Track,
                );
            }
        }
        reached_constellation
    }

    fn on_touch_up(
        &mut self,
        render_api: &RenderApi,
        mut event: TouchEvent,
        id: InputEventId,
    ) -> bool {
        let point = event
            .point
            .as_device_point(self.device_pixels_per_page_pixel());
        // Tag taps so script can generate the compatibility mouse events.
        if self.touch_handler.on_touch_up(event.touch_id, point) {
            event.can_synthesize_mouse_events = true;
        }
        self.send_touch_event(render_api, event, id)
    }

    fn on_touch_cancel(
        &mut self,
        render_api: &RenderApi,
        event: TouchEvent,
        id: InputEventId,
    ) -> bool {
        let point = event
            .point
            .as_device_point(self.device_pixels_per_page_pixel());
        self.touch_handler.on_touch_cancel(event.touch_id, point);
        self.send_touch_event(render_api, event, id)
    }

    fn on_touch_event_processed(
        &mut self,
        pending_touch_input_event: PendingTouchInputEvent,
        result: InputEventResult,
    ) {
        let PendingTouchInputEvent {
            sequence_id,
            event_type,
            touch_id,
        } = pending_touch_input_event;

        // A touch is left to the compositor only if neither script nor a user agent widget
        // process it.
        if result.intersects(InputEventResult::DefaultPrevented | InputEventResult::Consumed) {
            debug!(
                "Touch event {:?} in sequence {:?} prevented or consumed",
                event_type, sequence_id
            );
            match event_type {
                TouchEventType::Down => {
                    // prevents both click and move
                    self.touch_handler.prevent_click(sequence_id);
                    self.touch_handler.prevent_move(sequence_id);
                    self.touch_handler
                        .remove_pending_touch_move_actions(sequence_id);
                },
                TouchEventType::Move => {
                    // script thread processed the touch move event, mark this false.
                    if let Some(info) = self.touch_handler.get_touch_sequence_mut(sequence_id) {
                        info.prevent_move = TouchMoveAllowed::Prevented;
                        if let TouchSequenceState::PendingFling { .. } = info.state {
                            info.state = TouchSequenceState::Finished;
                        }
                        self.touch_handler.set_handling_touch_move_for_touch_id(
                            self.touch_handler.current_sequence_id,
                            touch_id,
                            TouchIdMoveTracking::Remove,
                        );
                        self.touch_handler
                            .remove_pending_touch_move_actions(sequence_id);
                    }
                },
                TouchEventType::Up => {
                    // Note: We don't have to consider PendingFling here, since we handle that
                    // in the DefaultAllowed case of the touch_move event.
                    // Note: Removing can and should fail, if we still have an active Fling,
                    let Some(info) = &mut self.touch_handler.get_touch_sequence_mut(sequence_id)
                    else {
                        // The sequence ID could already be removed, e.g. if Fling finished,
                        // before the touch_up event was handled (since fling can start
                        // immediately if move was previously allowed, and clicks are anyway not
                        // happening from fling).
                        return;
                    };
                    match info.state {
                        TouchSequenceState::PendingClick => {
                            info.state = TouchSequenceState::Finished;
                            self.touch_handler.remove_touch_sequence(sequence_id);
                        },
                        TouchSequenceState::Flinging { .. } => {
                            // We can't remove the touch sequence yet
                        },
                        TouchSequenceState::Finished => {
                            self.touch_handler.remove_touch_sequence(sequence_id);
                        },
                        TouchSequenceState::Touching |
                        TouchSequenceState::Panning { .. } |
                        TouchSequenceState::Pinching |
                        TouchSequenceState::MultiTouch |
                        TouchSequenceState::PendingFling { .. } => {
                            // It's possible to transition from Pinch to pan, Which means that
                            // a touch_up event for a pinch might have arrived here, but we
                            // already transitioned to pan or even PendingFling.
                            // We don't need to do anything in these cases though.
                        },
                    }
                },
                TouchEventType::Cancel => {
                    // We could still have pending event handlers, so we remove the pending
                    // actions, and try to remove the touch sequence.
                    self.touch_handler
                        .remove_pending_touch_move_actions(sequence_id);
                    self.touch_handler.try_remove_touch_sequence(sequence_id);
                },
            }
        } else {
            debug!(
                "Touch event {:?} in sequence {:?} allowed",
                event_type, sequence_id
            );
            match event_type {
                TouchEventType::Down => {},
                TouchEventType::Move => {
                    self.pending_scroll_zoom_events.extend(
                        self.touch_handler
                            .take_pending_touch_move_actions(sequence_id),
                    );
                    self.touch_handler.set_handling_touch_move_for_touch_id(
                        self.touch_handler.current_sequence_id,
                        touch_id,
                        TouchIdMoveTracking::Remove,
                    );
                    if let Some(info) = self.touch_handler.get_touch_sequence_mut(sequence_id) &&
                        info.prevent_move == TouchMoveAllowed::Pending
                    {
                        info.prevent_move = TouchMoveAllowed::Allowed;
                        if let TouchSequenceState::PendingFling { velocity, point } = info.state {
                            info.state = TouchSequenceState::Flinging { velocity, point }
                        }
                    }
                },
                TouchEventType::Up => {
                    let Some(info) = self.touch_handler.get_touch_sequence_mut(sequence_id) else {
                        // The sequence was already removed because there is no default action.
                        return;
                    };
                    match info.state {
                        TouchSequenceState::PendingClick => {
                            info.state = TouchSequenceState::Finished;
                            self.touch_handler.remove_touch_sequence(sequence_id);
                        },
                        TouchSequenceState::Flinging { .. } => {
                            // We can't remove the touch sequence yet
                        },
                        TouchSequenceState::Finished => {
                            self.touch_handler.remove_touch_sequence(sequence_id);
                        },
                        TouchSequenceState::Panning { .. } |
                        TouchSequenceState::Pinching |
                        TouchSequenceState::PendingFling { .. } => {
                            // It's possible to transition from Pinch to pan, Which means that
                            // a touch_up event for a pinch might have arrived here, but we
                            // already transitioned to pan or even PendingFling.
                            // We don't need to do anything in these cases though.
                        },
                        TouchSequenceState::MultiTouch | TouchSequenceState::Touching => {
                            // We transitioned to touching from multi-touch or pinching.
                        },
                    }
                },
                TouchEventType::Cancel => {
                    self.touch_handler
                        .remove_pending_touch_move_actions(sequence_id);
                    self.touch_handler.try_remove_touch_sequence(sequence_id);
                },
            }
        }
    }

    pub(crate) fn notify_scroll_event(&mut self, scroll: Scroll, point: WebViewPoint) {
        let point = point.as_device_point(self.device_pixels_per_page_pixel());
        self.on_scroll_window_event(scroll, point, ScrollType::InputEvents);
    }

    fn on_scroll_window_event(
        &mut self,
        scroll: Scroll,
        cursor: DevicePoint,
        scroll_type: ScrollType,
    ) {
        self.pending_scroll_zoom_events
            .push(ScrollZoomEvent::Scroll(ScrollEvent {
                scroll,
                point: cursor,
                scroll_type,
            }));
    }

    /// Process pending scroll events for this [`WebViewRenderer`]. Returns a tuple containing:
    ///
    ///  - A boolean that is true if a zoom occurred.
    ///  - An optional [`ScrollResult`] if a scroll occurred.
    ///
    /// It is up to the caller to ensure that these events update the rendering appropriately.
    pub(crate) fn process_pending_scroll_and_pinch_zoom_events(
        &mut self,
    ) -> (PinchZoomResult, Option<ScrollResult>) {
        if self.pending_scroll_zoom_events.is_empty() {
            return (PinchZoomResult::DidNotPinchZoom, None);
        }

        // Batch up all scroll events and changes to pinch zoom into a single change, or
        // else we'll do way too much painting.
        let mut combined_scroll_event: Option<ScrollEvent> = None;
        let mut new_pinch_zoom = self.pinch_zoom;
        let device_pixels_per_page_pixel = self.device_pixels_per_page_pixel();

        for scroll_event in self.pending_scroll_zoom_events.drain(..) {
            match scroll_event {
                ScrollZoomEvent::PinchZoom(magnification, center) => {
                    let new_factor = self
                        .viewport_description
                        .clamp_zoom(self.pinch_zoom.zoom_factor().0 * magnification);
                    new_pinch_zoom.set_zoom(new_factor, center);
                },
                ScrollZoomEvent::Scroll(scroll_event_info) => {
                    let combined_event = match combined_scroll_event.as_mut() {
                        None => {
                            combined_scroll_event = Some(scroll_event_info);
                            continue;
                        },
                        Some(combined_event) => combined_event,
                    };

                    match (combined_event.scroll, scroll_event_info.scroll) {
                        (Scroll::Delta(old_delta), Scroll::Delta(new_delta)) => {
                            let old_delta =
                                old_delta.as_device_vector(device_pixels_per_page_pixel);
                            let new_delta =
                                new_delta.as_device_vector(device_pixels_per_page_pixel);
                            combined_event.scroll = Scroll::Delta((old_delta + new_delta).into());
                        },
                        (Scroll::Start, _) | (Scroll::End, _) => {
                            // Once we see Start or End, we shouldn't process any more events.
                            break;
                        },
                        (_, Scroll::Start) | (_, Scroll::End) => {
                            // If this is an event which is scrolling to the start or end of the page,
                            // disregard other pending events and exit the loop.
                            *combined_event = scroll_event_info;
                            break;
                        },
                    }
                },
            }
        }

        // When zoomed in via pinch zoom, first try to move the center of the zoom and use the rest
        // of the delta for scrolling. This allows moving the zoomed into viewport around in the
        // unzoomed viewport before actually scrolling the underlying layers.
        if let Some(combined_scroll_event) = combined_scroll_event.as_mut() {
            new_pinch_zoom.pan(
                &mut combined_scroll_event.scroll,
                self.device_pixels_per_page_pixel(),
            )
        }

        let scroll_result = combined_scroll_event.and_then(|combined_event| {
            self.scroll_node_at_device_point(
                combined_event.point.to_f32(),
                combined_event.scroll,
                combined_event.scroll_type,
            )
        });
        if let Some(ref scroll_result) = scroll_result {
            self.cancel_script_smooth_scroll(
                scroll_result.hit_test_result.pipeline_id,
                scroll_result.external_scroll_id,
            );
            self.send_scroll_positions_to_layout_for_pipeline(
                scroll_result.hit_test_result.pipeline_id,
                scroll_result.external_scroll_id,
            );
        } else {
            self.touch_handler.stop_fling_if_needed();
        }

        // Additionally notify pinch zoom update to the script.
        let pinch_zoom_result = self.set_pinch_zoom(new_pinch_zoom);
        if pinch_zoom_result == PinchZoomResult::DidPinchZoom {
            self.send_pinch_zoom_infos_to_script();
            // Pinch zoom changes the viewport transform without touching the pipeline, so no reflow
            // will occur. Notify the embedding layer so it can refresh the accessibility root node,
            // whose transform scales by the pinch zoom.
            self.webview.notify_viewport_updated();
        }

        (pinch_zoom_result, scroll_result)
    }

    /// Perform a hit test at the given [`DevicePoint`] and apply the [`Scroll`]
    /// scrolling to the applicable scroll node under that point. If a scroll was
    /// performed, returns the hit test result contains [`PipelineId`] of the node
    /// scrolled, the id, and the final scroll delta.
    fn scroll_node_at_device_point(
        &mut self,
        cursor: DevicePoint,
        scroll: Scroll,
        scroll_type: ScrollType,
    ) -> Option<ScrollResult> {
        let scroll_location = match scroll {
            Scroll::Delta(delta) => {
                let device_pixels_per_page = self.device_pixels_per_page_pixel();
                let calculate_delta =
                    delta.as_device_vector(device_pixels_per_page) / device_pixels_per_page;
                ScrollLocation::Delta(calculate_delta.cast_unit())
            },
            Scroll::Start => ScrollLocation::Start,
            Scroll::End => ScrollLocation::End,
        };

        let hit_test_results: Vec<_> = self
            .touch_handler
            .get_hit_test_result_cache_value()
            .map(|result| vec![result])
            .unwrap_or_else(|| Painter::hit_test_last_frame(&*self.hit_tester, cursor));

        // Iterate through all hit test results, processing only the first node of each pipeline.
        // This is needed to propagate the scroll events from a pipeline representing an iframe to
        // its ancestor pipelines.
        let mut previous_pipeline_id = None;
        for hit_test_result in hit_test_results {
            let pipeline_details = self.pipelines.get_mut(&hit_test_result.pipeline_id)?;
            if previous_pipeline_id.replace(hit_test_result.pipeline_id) !=
                Some(hit_test_result.pipeline_id)
            {
                let scroll_result = pipeline_details.scroll_tree.scroll_node_or_ancestor(
                    hit_test_result.external_scroll_id,
                    scroll_location,
                    scroll_type,
                );
                if let Some((external_scroll_id, offset)) = scroll_result {
                    // We would like to cache the hit test for the node that that actually scrolls
                    // while panning, which we don't know until right now (as some nodes
                    // might be at the end of their scroll area). In particular, directionality of
                    // scroll matters. That's why this is done here and not as soon as the touch
                    // starts.
                    self.touch_handler.set_hit_test_result_cache_value(
                        hit_test_result.clone(),
                        self.device_pixels_per_page_pixel(),
                    );
                    return Some(ScrollResult {
                        hit_test_result,
                        external_scroll_id,
                        offset,
                    });
                }
            }
        }
        None
    }

    /// Scroll the viewport (root pipeline, root scroll node) of this WebView, but first
    /// attempting to pan the pinch zoom viewport. This is called when processing
    /// key-based scrolling from script.
    pub(crate) fn scroll_viewport_by_delta(
        &mut self,
        delta: LayoutVector2D,
    ) -> (PinchZoomResult, Vec<ScrollResult>) {
        let device_pixels_per_page_pixel = self.device_pixels_per_page_pixel();
        let delta_in_device_pixels = delta.cast_unit() * device_pixels_per_page_pixel;
        let remaining = self.pinch_zoom.pan_with_device_scroll(
            Scroll::Delta(delta_in_device_pixels.into()),
            device_pixels_per_page_pixel,
        );

        let pinch_zoom_result = match remaining == delta_in_device_pixels {
            true => PinchZoomResult::DidNotPinchZoom,
            false => PinchZoomResult::DidPinchZoom,
        };
        if remaining == Vector2D::zero() {
            return (pinch_zoom_result, vec![]);
        }

        let Some(root_pipeline_id) = self.root_pipeline_id else {
            return (pinch_zoom_result, vec![]);
        };
        let Some(root_pipeline) = self.pipelines.get_mut(&root_pipeline_id) else {
            return (pinch_zoom_result, vec![]);
        };

        let remaining = remaining / device_pixels_per_page_pixel;
        let Some((external_scroll_id, offset)) = root_pipeline.scroll_tree.scroll_node_or_ancestor(
            ExternalScrollId(0, root_pipeline_id.into()),
            ScrollLocation::Delta(remaining.cast_unit()),
            // These are initiated only by keyboard events currently.
            ScrollType::InputEvents,
        ) else {
            return (pinch_zoom_result, vec![]);
        };

        let hit_test_result = PaintHitTestResult {
            pipeline_id: root_pipeline_id,
            // It's difficult to get a good value for this as it needs to be piped
            // all the way through script and back here.
            point_in_viewport: Default::default(),
            external_scroll_id,
        };

        self.cancel_script_smooth_scroll(root_pipeline_id, external_scroll_id);
        self.send_scroll_positions_to_layout_for_pipeline(root_pipeline_id, external_scroll_id);

        if pinch_zoom_result == PinchZoomResult::DidPinchZoom {
            self.send_pinch_zoom_infos_to_script();
        }

        let scroll_result = ScrollResult {
            hit_test_result,
            external_scroll_id,
            offset,
        };
        (pinch_zoom_result, vec![scroll_result])
    }

    /// Scroll by `delta` along [`BezierMotion`], as Firefox animates keyboard and mouse-wheel
    /// scrolling, instead of jumping there. A new scroll of the same target while one is
    /// animating continues from where it is, at the speed it has, towards the sum of both.
    /// `delta` is in CSS pixels for [`SmoothScrollTarget::Viewport`] and device pixels otherwise.
    pub(crate) fn start_smooth_scroll(&mut self, target: SmoothScrollTarget, delta: LayoutVector2D) {
        let none_running = self.smooth_scrolls.is_empty();
        let now = Instant::now();
        let previous = self
            .smooth_scrolls
            .iter()
            .position(|smooth_scroll| smooth_scroll.target.requested().is_none())
            .map(|index| self.smooth_scrolls.remove(index));
        let previous = match previous {
            Some(previous) if previous.target.same_kind(&target) => Some(previous),
            Some(previous) => {
                self.report_smooth_scroll_end(&previous);
                None
            },
            None => None,
        };
        let remaining = previous
            .as_ref()
            .map_or(LayoutVector2D::zero(), |previous| previous.total - previous.applied);
        let motion = BezierMotion::new(
            &target,
            now,
            previous.as_ref().and_then(|previous| previous.bezier.as_ref()),
            previous
                .as_ref()
                .map_or(LayoutVector2D::zero(), SmoothScroll::bezier_velocity),
            remaining + delta,
        );
        self.smooth_scroll_started |= none_running;
        self.smooth_scrolls.push(SmoothScroll {
            target,
            requested_at: now,
            start: None,
            sampled: 0.0,
            total: remaining + delta,
            applied: LayoutVector2D::zero(),
            velocity: LayoutVector2D::zero(),
            bezier: Some(motion),
            scrolled: previous.and_then(|previous| previous.scrolled),
            started: true,
        });
    }

    /// Smoothly scroll the scroll node `scroll_id` of `pipeline_id` to `requested` (CSS
    /// pixels), for a script or CSS `scroll-behavior: smooth` scroll. A scroll of the same node
    /// that is still animating is retargeted from where it is, keeping its velocity, so it does
    /// not jump; one to the same place goes on undisturbed. The motion is Firefox's for
    /// CSSOM-View smooth scrolls (see [`spring`]), so it lasts longer for longer distances.
    pub(crate) fn start_script_smooth_scroll(
        &mut self,
        pipeline_id: PipelineId,
        scroll_id: ExternalScrollId,
        requested: LayoutVector2D,
    ) {
        let none_running = self.smooth_scrolls.is_empty();
        let previous = self
            .smooth_scrolls
            .iter()
            .position(|smooth_scroll| smooth_scroll.target.is_node(pipeline_id, scroll_id))
            .map(|index| self.smooth_scrolls.remove(index));
        let smallest_visible_increment = 1.0 / self.device_pixels_per_page_pixel().get();
        let Some(scroll_tree) = self
            .pipelines
            .get(&pipeline_id)
            .map(|details| &details.scroll_tree)
        else {
            return;
        };
        let Some(current) = scroll_tree.scroll_offset(scroll_id) else {
            // The node has not been displayed yet (script scrolled during load): start once it
            // is. See `smooth_scroll_step`.
            self.smooth_scroll_started |= none_running;
            self.smooth_scrolls.push(SmoothScroll {
                target: SmoothScrollTarget::Node {
                    pipeline_id,
                    scroll_id,
                    destination: requested,
                    requested,
                },
                requested_at: Instant::now(),
                start: None,
                sampled: 0.0,
                total: LayoutVector2D::zero(),
                applied: LayoutVector2D::zero(),
                velocity: LayoutVector2D::zero(),
                bezier: None,
                scrolled: Some((pipeline_id, scroll_id)),
                started: false,
            });
            return;
        };
        let destination = script_scroll_destination(scroll_tree, scroll_id, requested);
        let mut smooth_scroll = match previous {
            Some(previous) if previous.target.requested() == Some(requested) => {
                self.smooth_scrolls.push(previous);
                return;
            },
            Some(previous) => previous,
            None => SmoothScroll {
                target: SmoothScrollTarget::Viewport,
                requested_at: Instant::now(),
                start: None,
                sampled: 0.0,
                total: LayoutVector2D::zero(),
                applied: LayoutVector2D::zero(),
                velocity: LayoutVector2D::zero(),
                bezier: None,
                scrolled: Some((pipeline_id, scroll_id)),
                started: true,
            },
        };
        smooth_scroll.started = true;
        smooth_scroll.target = SmoothScrollTarget::Node {
            pipeline_id,
            scroll_id,
            destination,
            requested,
        };
        let total = destination - current;
        if total.x.abs() < smallest_visible_increment &&
            total.y.abs() < smallest_visible_increment &&
            destination == requested
        {
            // Nothing to animate: go exactly there and report the end.
            if self
                .scroll_node_to(pipeline_id, scroll_id, destination)
                .is_none()
            {
                self.send_scroll_positions_to_layout_for_pipeline(pipeline_id, scroll_id);
            }
            return;
        }
        smooth_scroll.retarget_spring(current, destination);
        self.smooth_scroll_started |= none_running;
        self.smooth_scrolls.push(smooth_scroll);
    }

    /// Stop the smooth scroll that script started on a scroll node, when script scrolls it
    /// instantly or the user scrolls it (as in Firefox and Chromium; a user scroll of another
    /// node leaves it running).
    pub(crate) fn cancel_script_smooth_scroll(
        &mut self,
        pipeline_id: PipelineId,
        scroll_id: ExternalScrollId,
    ) {
        if let Some(index) = self
            .smooth_scrolls
            .iter()
            .position(|smooth_scroll| smooth_scroll.target.is_node(pipeline_id, scroll_id))
        {
            let smooth_scroll = self.smooth_scrolls.remove(index);
            self.report_smooth_scroll_end(&smooth_scroll);
        }
    }

    /// Tell script that a smooth scroll ended before reaching its end (see
    /// [`ScrollStateUpdate::smooth_scrolling`]), so it fires `scrollend`.
    fn report_smooth_scroll_end(&self, smooth_scroll: &SmoothScroll) {
        if let Some((pipeline_id, scroll_id)) = smooth_scroll.scrolled {
            self.send_scroll_positions_to_layout_for_pipeline(pipeline_id, scroll_id);
        }
    }

    /// Advance the smooth scrolls at the start of the frame `frame`: keyboard and mouse-wheel
    /// scrolls along an ease-out curve, so the page moves at once and settles gently, script
    /// scrolls along [`spring`]. Each is sampled at the frame's start, so that it moves by
    /// even steps from one display refresh to the next, and starts one frame before its
    /// first frame (keyboard and wheel scrolls: up to two), so that the first refresh shows
    /// a frame's worth of motion. Before, the first sample was taken from the input event
    /// plus a frame (29-45 ms into a 150 ms scroll: two thirds of a Page Down in the first
    /// refresh). The `bool` is whether any is still running.
    pub(crate) fn smooth_scroll_step(
        &mut self,
        frame: FrameTime,
    ) -> (PinchZoomResult, Vec<ScrollResult>, bool) {
        let mut pinch_zoom_result = PinchZoomResult::DidNotPinchZoom;
        let mut scroll_results = vec![];
        let smallest_visible_increment = 1.0 / self.device_pixels_per_page_pixel().get();
        for mut smooth_scroll in std::mem::take(&mut self.smooth_scrolls) {
            if let SmoothScrollTarget::Node {
                pipeline_id,
                scroll_id,
                destination,
                requested,
            } = smooth_scroll.target
            {
                let scroll_tree = self
                    .pipelines
                    .get(&pipeline_id)
                    .map(|details| &details.scroll_tree);
                let Some((scroll_tree, current)) = scroll_tree.and_then(|scroll_tree| {
                    Some((scroll_tree, scroll_tree.scroll_offset(scroll_id)?))
                }) else {
                    // Not displayed yet: wait for a display list with the node, for a while.
                    if !smooth_scroll.started &&
                        smooth_scroll.requested_at.elapsed() < STALE_SCROLL_TREE_WAIT
                    {
                        self.smooth_scrolls.push(smooth_scroll);
                    }
                    continue;
                };
                // The scroll range may have been out of date (script changed the content
                // just before scrolling) or may have changed since.
                let new_destination = script_scroll_destination(scroll_tree, scroll_id, requested);
                if !smooth_scroll.started || new_destination != destination {
                    smooth_scroll.started = true;
                    smooth_scroll.target = SmoothScrollTarget::Node {
                        pipeline_id,
                        scroll_id,
                        destination: new_destination,
                        requested,
                    };
                    smooth_scroll.retarget_spring(current, new_destination);
                }
            }
            let start = *smooth_scroll.start.get_or_insert_with(|| match smooth_scroll.bezier {
                // From the key or wheel event, as the frame shows where the scroll is when the
                // frame is displayed, about a frame after it starts (Gecko samples APZ animations
                // at the composite's presentation time), but at most two frames before the
                // first frame (a display link that was idle takes a while to start).
                Some(_) => {
                    let start = smooth_scroll.requested_at.max(frame.previous_start());
                    start.checked_sub(frame.interval).unwrap_or(start)
                },
                None => frame.previous_start(),
            });
            let elapsed = frame.start.saturating_duration_since(start).as_secs_f32();
            smooth_scroll.sampled = elapsed;
            let (applied, running) = match smooth_scroll.target {
                SmoothScrollTarget::Node {
                    destination,
                    requested,
                    ..
                } => {
                    let (remaining, velocity) =
                        spring(smooth_scroll.total, smooth_scroll.velocity, elapsed);
                    // Gecko's AxisPhysicsMSDModel::IsFinished, with APZ's threshold of one
                    // pixel on screen.
                    // Gives a destination outside the known scroll range a moment for a newer
                    // display list to widen the range.
                    let finished = remaining.x.abs() < smallest_visible_increment &&
                        remaining.y.abs() < smallest_visible_increment &&
                        velocity.x.abs() <= 2.0 * smallest_visible_increment &&
                        velocity.y.abs() <= 2.0 * smallest_visible_increment &&
                        (destination == requested || elapsed > STALE_SCROLL_RANGE_GRACE);
                    match finished {
                        true => (smooth_scroll.total, false),
                        false => (smooth_scroll.total - remaining, true),
                    }
                },
                _ => match smooth_scroll.bezier {
                    Some(ref motion) => {
                        let progress = motion.progress(elapsed);
                        (motion.position(smooth_scroll.total, progress), progress < 1.0)
                    },
                    None => (smooth_scroll.total, false),
                },
            };
            let step = applied - smooth_scroll.applied;
            smooth_scroll.applied = applied;
            self.smooth_scroll_step_running = running;
            let (step_pinch_zoom_result, step_scroll_results) = match smooth_scroll.target {
                SmoothScrollTarget::Viewport => self.scroll_viewport_by_delta(step),
                SmoothScrollTarget::NodeAt(point) => {
                    self.on_scroll_window_event(
                        Scroll::Delta(step.cast_unit::<DevicePixel>().into()),
                        point,
                        ScrollType::InputEvents,
                    );
                    let (pinch_zoom_result, scroll_result) =
                        self.process_pending_scroll_and_pinch_zoom_events();
                    (pinch_zoom_result, scroll_result.into_iter().collect())
                },
                SmoothScrollTarget::Node {
                    pipeline_id,
                    scroll_id,
                    destination,
                    ..
                } => {
                    let remaining = smooth_scroll.total - applied;
                    let scroll_result =
                        self.scroll_node_to(pipeline_id, scroll_id, destination - remaining);
                    (PinchZoomResult::DidNotPinchZoom, scroll_result.into_iter().collect())
                },
            };
            self.smooth_scroll_step_running = false;
            if !running && step_scroll_results.is_empty() {
                self.report_smooth_scroll_end(&smooth_scroll);
            }
            if step_pinch_zoom_result == PinchZoomResult::DidPinchZoom {
                pinch_zoom_result = PinchZoomResult::DidPinchZoom;
            }
            if let Some(scroll_result) = step_scroll_results.last() {
                smooth_scroll.scrolled = Some((
                    scroll_result.hit_test_result.pipeline_id,
                    scroll_result.external_scroll_id,
                ));
            }
            scroll_results.extend(step_scroll_results);
            if running {
                self.smooth_scrolls.push(smooth_scroll);
            }
        }
        let running = !self.smooth_scrolls.is_empty();
        (pinch_zoom_result, scroll_results, running)
    }

    /// Scroll a node to `offset` for a script smooth scroll and tell script.
    fn scroll_node_to(
        &mut self,
        pipeline_id: PipelineId,
        scroll_id: ExternalScrollId,
        offset: LayoutVector2D,
    ) -> Option<ScrollResult> {
        let offset = self
            .pipelines
            .get_mut(&pipeline_id)?
            .scroll_tree
            .set_scroll_offset_for_node_with_external_scroll_id(
                scroll_id,
                offset,
                ScrollType::Script,
            )?;
        self.send_scroll_positions_to_layout_for_pipeline(pipeline_id, scroll_id);
        Some(ScrollResult {
            hit_test_result: PaintHitTestResult {
                pipeline_id,
                point_in_viewport: Default::default(),
                external_scroll_id: scroll_id,
            },
            external_scroll_id: scroll_id,
            offset,
        })
    }

    /// Send [`PinchZoom`] update to the script's root pipeline.
    fn send_pinch_zoom_infos_to_script(&self) {
        // Pinch-zoom is applicable only to the root pipeline.
        let Some(pipeline_id) = self.root_pipeline_id else {
            return;
        };

        let pinch_zoom_infos = self.pinch_zoom.get_pinch_zoom_infos_for_script(
            self.device_pixels_per_page_pixel_not_including_pinch_zoom(),
        );

        let _ = self.embedder_to_constellation_sender.send(
            EmbedderToConstellationMessage::UpdatePinchZoomInfos(pipeline_id, pinch_zoom_infos),
        );
    }

    pub(crate) fn pinch_zoom(&self) -> PinchZoom {
        self.pinch_zoom
    }

    fn set_pinch_zoom(&mut self, requested_pinch_zoom: PinchZoom) -> PinchZoomResult {
        if requested_pinch_zoom == self.pinch_zoom {
            return PinchZoomResult::DidNotPinchZoom;
        }

        self.pinch_zoom = requested_pinch_zoom;
        PinchZoomResult::DidPinchZoom
    }

    pub(crate) fn pinch_zoom_property_binding_key(&self) -> PropertyBindingKey<LayoutTransform> {
        self.pinch_zoom_property_binding_key
    }

    /// Set the page zoom for this renderer, returning `true` if the value actually changed.
    pub(crate) fn set_page_zoom(
        &mut self,
        new_page_zoom: Scale<f32, CSSPixel, DeviceIndependentPixel>,
    ) -> bool {
        let new_page_zoom = new_page_zoom.clamp(MIN_PAGE_ZOOM, MAX_PAGE_ZOOM);
        let old_zoom = std::mem::replace(&mut self.page_zoom, new_page_zoom);
        if old_zoom == self.page_zoom {
            return false;
        }
        self.send_window_size_message();
        true
    }

    /// The scale to use when displaying this [`WebViewRenderer`] in WebRender
    /// including both viewport scale (page zoom and hidpi scale) as well as any
    /// pinch zoom applied. This is based on the latest display list received,
    /// as page zoom changes are applied asynchronously and the rendered view
    /// should reflect the latest display list.
    pub(crate) fn device_pixels_per_page_pixel(&self) -> Scale<f32, CSSPixel, DevicePixel> {
        let viewport_scale = self
            .root_pipeline_id
            .and_then(|pipeline_id| self.pipelines.get(&pipeline_id))
            .and_then(|pipeline| pipeline.viewport_scale)
            .unwrap_or_else(|| self.page_zoom * self.hidpi_scale_factor);
        viewport_scale * self.pinch_zoom.zoom_factor()
    }

    /// The current viewport scale (hidpi scale and page zoom and not pinch
    /// zoom) based on the current setting of the WebView. Note that this may
    /// not be the rendered viewport zoom as that is based on the latest display
    /// list and zoom changes are applied asynchronously.
    pub(crate) fn device_pixels_per_page_pixel_not_including_pinch_zoom(
        &self,
    ) -> Scale<f32, CSSPixel, DevicePixel> {
        self.page_zoom * self.hidpi_scale_factor
    }

    /// Adjust the pinch zoom of the [`WebView`] by the given zoom delta.
    pub(crate) fn adjust_pinch_zoom(&mut self, magnification: f32, center: DevicePoint) {
        if magnification == 1.0 {
            return;
        }

        self.pending_scroll_zoom_events
            .push(ScrollZoomEvent::PinchZoom(magnification, center));
    }

    fn send_window_size_message(&self) {
        // The device pixel ratio used by the style system should include the scale from page pixels
        // to device pixels, but not including any pinch zoom.
        let device_pixel_ratio = self.device_pixels_per_page_pixel_not_including_pinch_zoom();
        // From <https://www.w3.org/TR/css-viewport-1/#actual-viewport>:
        // This is the viewport you get after processing the viewport <meta> tag.
        let layout_viewport = self.rect.size().to_f32() /
            (device_pixel_ratio * Scale::new(self.viewport_description.initial_scale.get()));
        let _ = self.embedder_to_constellation_sender.send(
            EmbedderToConstellationMessage::ChangeViewportDetails(
                self.id,
                ViewportDetails {
                    hidpi_scale_factor: device_pixel_ratio,
                    size: layout_viewport,
                    device_size: self.screen_size,
                },
                WindowSizeType::Resize,
            ),
        );
    }

    /// Set the `hidpi_scale_factor` for this renderer, returning `true` if the value actually changed.
    pub(crate) fn set_hidpi_scale_factor(
        &mut self,
        new_scale: Scale<f32, DeviceIndependentPixel, DevicePixel>,
    ) -> bool {
        let old_scale_factor = std::mem::replace(&mut self.hidpi_scale_factor, new_scale);
        if self.hidpi_scale_factor == old_scale_factor {
            return false;
        }

        self.send_window_size_message();
        true
    }

    /// Set the `screen_size` for this renderer, returning `true` if the value actually changed.
    pub(crate) fn set_screen_size(&mut self, new_size: Size2D<f32, DevicePixel>) -> bool {
        if self.screen_size == new_size {
            return false;
        }
        self.screen_size = new_size;

        self.send_window_size_message();
        true
    }

    /// Set the `rect` for this renderer, returning `true` if the value actually changed.
    pub(crate) fn set_rect(&mut self, new_rect: DeviceRect) -> bool {
        let old_rect = std::mem::replace(&mut self.rect, new_rect);
        if old_rect.size() != self.rect.size() {
            self.send_window_size_message();
            self.pinch_zoom.resize_unscaled_viewport(new_rect);
            self.send_pinch_zoom_infos_to_script();
        }
        old_rect != self.rect
    }

    pub fn set_viewport_description(&mut self, viewport_description: ViewportDescription) {
        self.viewport_description = viewport_description;
        self.send_window_size_message();
        self.adjust_pinch_zoom(
            self.viewport_description.initial_scale.get(),
            DevicePoint::origin(),
        );
    }

    pub(crate) fn scroll_trees_memory_usage(
        &self,
        ops: &mut malloc_size_of::MallocSizeOfOps,
    ) -> usize {
        self.pipelines
            .values()
            .map(|pipeline| pipeline.scroll_tree.size_of(ops))
            .sum::<usize>()
    }

    pub(crate) fn notify_input_event_handled(
        &mut self,
        repaint_reason: &Cell<RepaintReason>,
        id: InputEventId,
        result: InputEventResult,
    ) {
        if let Some(pending_touch_input_event) =
            self.touch_handler.take_pending_touch_input_event(id)
        {
            self.on_touch_event_processed(pending_touch_input_event, result);
            self.touch_handler
                .add_touch_move_refresh_observer_if_necessary(
                    self.refresh_driver.clone(),
                    repaint_reason,
                );
        }

        if let Some(wheel_event) = self.pending_wheel_events.remove(&id) &&
            !result.contains(InputEventResult::DefaultPrevented)
        {
            self.scroll_for_wheel_event(wheel_event);
        }
        if WheelTransaction::first_event_handled(&mut self.wheel_transaction, id, result) {
            self.scroll_for_held_wheel_events();
        }
    }

    /// Scroll for the wheel events of a gesture that were waiting for script's answer to its
    /// first event. Script still answers them, but they no longer wait.
    fn scroll_for_held_wheel_events(&mut self) {
        let held: Vec<_> = self.pending_wheel_events.drain().map(|(_, e)| e).collect();
        for wheel_event in held {
            self.scroll_for_wheel_event(wheel_event);
        }
    }

    fn scroll_for_wheel_event(&mut self, (wheel_event, smooth): (WheelEvent, bool)) {
        // A scroll delta for a wheel event is the inverse of the wheel delta.
        let scroll_delta =
            DeviceVector2D::new(-wheel_event.delta.x as f32, -wheel_event.delta.y as f32);
        if smooth {
            let point = wheel_event
                .point
                .as_device_point(self.device_pixels_per_page_pixel());
            self.start_smooth_scroll(
                SmoothScrollTarget::NodeAt(point),
                scroll_delta.cast_unit(),
            );
            return;
        }
        self.notify_scroll_event(Scroll::Delta(scroll_delta.into()), wheel_event.point);
    }

    /// Get the transform from page to device pixels of this [`WebViewRenderer`]
    /// incorporating the device pixel ratio, page zoom, and pinch zoom.
    pub(crate) fn root_transform(&self) -> LayoutTransform {
        let pinch_zoom_transform = self.pinch_zoom.transform().to_untyped();
        let device_pixels_per_page_pixel_not_including_pinch_zoom = self
            .device_pixels_per_page_pixel_not_including_pinch_zoom()
            .get();

        LayoutTransform::scale(
            device_pixels_per_page_pixel_not_including_pinch_zoom,
            device_pixels_per_page_pixel_not_including_pinch_zoom,
            1.0,
        )
        .then(&LayoutTransform::from_untyped(
            &pinch_zoom_transform.to_3d(),
        ))
    }

    /// If the pipeline is in the current frame tree, find its parent [`PipelineId`] and
    /// [`PipelineDetails`]. If it is not in the current frame tree return `None`.
    pub(crate) fn parent_pipeline(
        &self,
        pipeline_id: PipelineId,
    ) -> Option<(PipelineId, &PipelineDetails)> {
        let parent_id = self.pipelines.get(&pipeline_id)?.parent_pipeline_id?;
        let parent = self.pipelines.get(&parent_id)?;
        parent
            .children
            .contains(&pipeline_id)
            .then_some((parent_id, parent))
    }

    /// Map a rectangle in pipeline viewport coordinates in the pipeline specified by the given
    /// [`PipelineId`] into device coordinates relative to the WebView origin.
    pub(crate) fn map_rect_to_device_pixel(
        &self,
        mut pipeline_id: PipelineId,
        rect: Rect<Au, CSSPixel>,
    ) -> DeviceRect {
        let mut transform = FastLayoutTransform::identity();
        while Some(pipeline_id) != self.root_pipeline_id {
            let Some((parent_pipeline_id, parent_details)) = self.parent_pipeline(pipeline_id)
            else {
                break;
            };
            let Some((iframe_spatial_node, iframe_rect)) =
                parent_details.iframes.get(&(pipeline_id.into()))
            else {
                break;
            };

            let pipeline_transform = &parent_details
                .scroll_tree
                .cumulative_node_to_root_transform(*iframe_spatial_node);
            transform = transform
                .then_translate(iframe_rect.top_left().to_vector())
                .then(pipeline_transform);

            pipeline_id = parent_pipeline_id;
        }

        let transform = transform.to_transform().then(&self.root_transform());
        let rect = transform
            .outer_transformed_rect(&au_rect_to_f32_rect(rect.cast_unit()))
            .unwrap_or_default()
            .to_box2d()
            .cast_unit();
        let webview_max_point = DevicePoint::zero() + self.rect.size().to_vector();
        Box2D::new(
            rect.min.clamp(DevicePoint::zero(), webview_max_point),
            rect.max.clamp(DevicePoint::zero(), webview_max_point),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UnknownWebView(pub WebViewId);

/// How long a keyboard or mouse-wheel scroll animates: Firefox's
/// `general.smoothScroll.{lines,pages,mouseWheel}.durationMaxMS`.

/// The stiffness of the spring that script smooth scrolls follow: Firefox's
/// The motion of Firefox's keyboard and mouse-wheel smooth scrolls (Gecko's
/// ScrollAnimationBezierPhysics, MPL-2.0; Firefox's `general.smoothScroll.msdPhysics.enabled`
/// is on in Nightly only): each axis follows the cubic Bézier timing function (x1, y1, 0.6, 1)
/// from where it is to where it goes, x1 and y1 tilted towards the velocity it already has
/// (`general.smoothScroll.currentVelocityWeighting` 0.25, `stopDecelerationWeighting` 0.4), so
/// a scroll from rest eases in and out and a scroll added to a running one carries on at the
/// same speed. It lasts `general.smoothScroll.{lines,pages,other}.duration{Min,Max}MS` 150 ms
/// for keys and between `general.smoothScroll.mouseWheel.durationMinMS` 50 and `MaxMS` 200 ms
/// for wheel notches: twice (`durationToIntervalRatio` 200) the average interval of the last
/// three, so a fast spin is snappier. A Page Down moves over 9 refreshes at 60 Hz, as in
/// Firefox; the ease-out it replaces moved 30% of the distance in the first refresh.
#[derive(Clone, Copy)]
struct BezierMotion {
    /// Seconds.
    duration: f32,
    x: KeySpline,
    y: KeySpline,
    /// The times of the scroll's last three requests, for the duration.
    request_times: [Instant; 3],
}

impl BezierMotion {
    const CURRENT_VELOCITY_WEIGHTING: f32 = 0.25;
    const STOP_DECELERATION_WEIGHTING: f32 = 0.4;
    const DURATION_TO_INTERVAL_RATIO: f32 = 2.0;

    /// The motion of a scroll of `target` by `total`, requested at `now`, continuing `previous`
    /// (if any) that moves at `velocity` (per second, in the units of `total`).
    fn new(
        target: &SmoothScrollTarget,
        now: Instant,
        previous: Option<&Self>,
        velocity: LayoutVector2D,
        total: LayoutVector2D,
    ) -> Self {
        let (min_ms, max_ms) = match target {
            SmoothScrollTarget::NodeAt(_) => (50.0, 200.0),
            _ => (150.0, 150.0),
        };
        let request_times = previous.map_or_else(
            || {
                // Gecko's InitializeHistory: imaginary earlier requests at the longest
                // relevant interval, which gives the longest duration.
                let gap =
                    Duration::from_secs_f32(max_ms / Self::DURATION_TO_INTERVAL_RATIO / 1000.0);
                let first = now.checked_sub(gap).unwrap_or(now);
                [
                    first,
                    first.checked_sub(gap).unwrap_or(first),
                    first.checked_sub(gap * 2).unwrap_or(first),
                ]
            },
            |previous| previous.request_times,
        );
        let average_interval_ms = (now - request_times[2]).as_secs_f32() * 1000.0 / 3.0;
        let duration =
            (average_interval_ms * Self::DURATION_TO_INTERVAL_RATIO).clamp(min_ms, max_ms) / 1000.0;
        let spline = |velocity: f32, total: f32| {
            let x2 = 1.0 - Self::STOP_DECELERATION_WEIGHTING;
            if total == 0.0 {
                return KeySpline::new(0.0, 0.0, x2, 1.0);
            }
            let slope = velocity * duration / total;
            let normalization = (1.0 + slope * slope).sqrt();
            KeySpline::new(
                Self::CURRENT_VELOCITY_WEIGHTING / normalization,
                Self::CURRENT_VELOCITY_WEIGHTING * slope / normalization,
                x2,
                1.0,
            )
        };
        Self {
            duration,
            x: spline(velocity.x, total.x),
            y: spline(velocity.y, total.y),
            request_times: [now, request_times[0], request_times[1]],
        }
    }

    /// How far through its duration it is `seconds` after it started, from 0 to 1.
    fn progress(&self, seconds: f32) -> f32 {
        (seconds / self.duration).clamp(0.0, 1.0)
    }

    /// The distance covered of `total` at `progress`.
    fn position(&self, total: LayoutVector2D, progress: f32) -> LayoutVector2D {
        LayoutVector2D::new(
            total.x * self.x.value(progress),
            total.y * self.y.value(progress),
        )
    }

    /// The velocity at `progress` (per second).
    fn velocity(&self, total: LayoutVector2D, progress: f32) -> LayoutVector2D {
        if progress >= 1.0 {
            return LayoutVector2D::zero();
        }
        LayoutVector2D::new(
            total.x * self.x.slope(progress),
            total.y * self.y.slope(progress),
        ) / self.duration
    }
}

/// A cubic Bézier timing function from (0, 0) to (1, 1) with control points (x1, y1) and
/// (x2, y2), as CSS's cubic-bezier() and Gecko's SMILKeySpline.
#[derive(Clone, Copy)]
struct KeySpline {
    x1: f32,
    y1: f32,
    x2: f32,
    y2: f32,
}

impl KeySpline {
    fn new(x1: f32, y1: f32, x2: f32, y2: f32) -> Self {
        Self { x1, y1, x2, y2 }
    }

    fn bezier(t: f32, p1: f32, p2: f32) -> f32 {
        let u = 1.0 - t;
        3.0 * u * u * t * p1 + 3.0 * u * t * t * p2 + t * t * t
    }

    fn derivative(t: f32, p1: f32, p2: f32) -> f32 {
        let u = 1.0 - t;
        3.0 * u * u * p1 + 6.0 * u * t * (p2 - p1) + 3.0 * t * t * (1.0 - p2)
    }

    /// The curve parameter at which it reaches `x`: Newton's method, falling back to bisection
    /// (x is monotonic in t because x1 and x2 are within 0 and 1).
    fn parameter(&self, x: f32) -> f32 {
        let mut t = x;
        for _ in 0..8 {
            let error = Self::bezier(t, self.x1, self.x2) - x;
            if error.abs() < 1e-6 {
                return t;
            }
            let slope = Self::derivative(t, self.x1, self.x2);
            if slope.abs() < 1e-6 {
                break;
            }
            t -= error / slope;
        }
        let (mut low, mut high) = (0.0, 1.0);
        t = x;
        for _ in 0..30 {
            if Self::bezier(t, self.x1, self.x2) < x {
                low = t;
            } else {
                high = t;
            }
            t = (low + high) / 2.0;
        }
        t
    }

    fn value(&self, x: f32) -> f32 {
        Self::bezier(self.parameter(x), self.y1, self.y2)
    }

    /// dy/dx at `x`.
    fn slope(&self, x: f32) -> f32 {
        let t = self.parameter(x);
        let dx = Self::derivative(t, self.x1, self.x2);
        match dx {
            0.0 => 0.0,
            _ => Self::derivative(t, self.y1, self.y2) / dx,
        }
    }
}

/// `layout.css.scroll-snap.spring-constant` ("Tuning of the smooth scroll motion used by
/// CSSOM-View scroll-behavior"), with its `layout.css.scroll-snap.damping-ratio` of 1.
const SPRING_CONSTANT: f32 = 250.0;

/// The distance still to go and the velocity, `seconds` into a script smooth scroll that had
/// `total` to go and started at `velocity` (CSS pixels per second). This is the motion of
/// Firefox's CSSOM-View smooth scrolls (Gecko's AxisPhysicsMSDModel, MPL-2.0): a unit mass on
/// a critically damped spring pulling it to the destination, here in closed form where Gecko
/// integrates it with RK4 at 120 Hz. Nine tenths of any distance are covered in 0.25 s; the
/// rest settles, so a longer distance ends later: on a 2x display after 0.61 s for 100 pixels
/// and 0.82 s for 2000.
fn spring(total: LayoutVector2D, velocity: LayoutVector2D, seconds: f32) -> (LayoutVector2D, LayoutVector2D) {
    let omega = SPRING_CONSTANT.sqrt();
    let decay = (-omega * seconds).exp();
    let b = total * omega - velocity;
    (
        (total + b * seconds) * decay,
        (velocity + b * (omega * seconds)) * decay,
    )
}

/// What a smooth scroll moves. See [`WebViewRenderer::start_smooth_scroll`] and
/// [`WebViewRenderer::start_script_smooth_scroll`].
#[derive(Clone, Copy)]
pub(crate) enum SmoothScrollTarget {
    /// The viewport, as keyboard scrolling does (see [`WebViewRenderer::scroll_viewport_by_delta`]).
    Viewport,
    /// The scroll node at a point, as wheel scrolling does.
    NodeAt(DevicePoint),
    /// A scroll node that script scrolls, the offset it scrolls it to, and the offset script
    /// asked for (which may be out of the scroll range known here).
    Node {
        pipeline_id: PipelineId,
        scroll_id: ExternalScrollId,
        destination: LayoutVector2D,
        requested: LayoutVector2D,
    },
}

impl SmoothScrollTarget {
    fn same_kind(&self, other: &Self) -> bool {
        matches!(
            (self, other),
            (Self::Viewport, Self::Viewport) | (Self::NodeAt(_), Self::NodeAt(_))
        )
    }

    fn is_node(&self, pipeline: PipelineId, node: ExternalScrollId) -> bool {
        matches!(self, Self::Node { pipeline_id, scroll_id, .. }
            if *pipeline_id == pipeline && *scroll_id == node)
    }

    /// The offset script asked for, for a script smooth scroll.
    fn requested(&self) -> Option<LayoutVector2D> {
        match self {
            Self::Node { requested, .. } => Some(*requested),
            _ => None,
        }
    }
}

/// How long a script smooth scroll to an offset outside the scroll range waits for a display
/// list with a larger range before it ends. See [`WebViewRenderer::smooth_scroll_step`].
const STALE_SCROLL_RANGE_GRACE: f32 = 0.1;

/// How long a script smooth scroll of a scroll node that has not been displayed yet waits for
/// a display list with it before it is dropped.
const STALE_SCROLL_TREE_WAIT: Duration = Duration::from_secs(2);

/// Where a script smooth scroll of `scroll_id` to `requested` goes. A viewport's offset script
/// has already clamped with its newer layout; an element's is clamped here.
fn script_scroll_destination(
    scroll_tree: &ScrollTree,
    scroll_id: ExternalScrollId,
    requested: LayoutVector2D,
) -> LayoutVector2D {
    if scroll_id.is_root() {
        return requested;
    }
    scroll_tree
        .clamp_scroll_offset(scroll_id, requested)
        .unwrap_or(requested)
}

/// See [`WebViewRenderer::start_smooth_scroll`].
struct SmoothScroll {
    target: SmoothScrollTarget,
    /// When it was asked for.
    requested_at: Instant,
    /// When its motion starts: the start of the frame before its first frame, set at its
    /// first frame. See [`WebViewRenderer::smooth_scroll_step`].
    start: Option<Instant>,
    /// The time since `start` it was last sampled at, in seconds.
    sampled: f32,
    total: LayoutVector2D,
    applied: LayoutVector2D,
    /// The velocity a script smooth scroll started with. See [`spring`].
    velocity: LayoutVector2D,
    /// The motion of a keyboard or mouse-wheel smooth scroll.
    bezier: Option<BezierMotion>,
    /// The scroll node it moved last, whose end script has to hear about.
    scrolled: Option<(PipelineId, ExternalScrollId)>,
    /// Whether it has started moving; a script smooth scroll of a node not displayed yet
    /// waits for it.
    started: bool,
}

impl SmoothScroll {
    /// The velocity of a keyboard or mouse-wheel smooth scroll where it was last sampled.
    fn bezier_velocity(&self) -> LayoutVector2D {
        match (&self.bezier, self.start) {
            (Some(motion), Some(_)) => motion.velocity(self.total, motion.progress(self.sampled)),
            _ => LayoutVector2D::zero(),
        }
    }

    /// Restart a script smooth scroll from `current` (where it was last sampled) towards
    /// `destination`, keeping the velocity it has there.
    fn retarget_spring(&mut self, current: LayoutVector2D, destination: LayoutVector2D) {
        let velocity = match self.start {
            Some(_) => spring(self.total, self.velocity, self.sampled).1,
            None => self.velocity,
        };
        self.total = destination - current;
        // Gecko's ClampVelocityToMaximum (ScrollAnimationMSDPhysics.cpp): no faster than the
        // spring could move from here, so the retargeted scroll does not overshoot.
        let limit = self.total.abs() * SPRING_CONSTANT.sqrt();
        self.velocity = LayoutVector2D::new(
            velocity.x.clamp(-limit.x, limit.x),
            velocity.y.clamp(-limit.y, limit.y),
        );
        self.start = None;
        self.sampled = 0.0;
        self.applied = LayoutVector2D::zero();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spring_settles_monotonically_and_takes_longer_for_longer_distances() {
        let settle_time = |distance: f32| {
            let total = LayoutVector2D::new(0.0, distance);
            let mut previous = distance;
            for millisecond in 0..3000 {
                let (remaining, velocity) =
                    spring(total, LayoutVector2D::zero(), millisecond as f32 / 1000.0);
                assert!(remaining.y <= previous && remaining.y >= 0.0, "overshoot or reversal");
                previous = remaining.y;
                if remaining.y < 0.5 && velocity.y.abs() <= 1.0 {
                    return millisecond;
                }
            }
            panic!("did not settle");
        };
        let short = settle_time(100.0);
        let long = settle_time(2000.0);
        assert!((400..700).contains(&short), "{short}");
        assert!(long > short && long < 1000, "{long}");
    }

    #[test]
    fn page_down_moves_as_in_firefox() {
        let now = Instant::now();
        let total = LayoutVector2D::new(0.0, 764.0);
        let motion = BezierMotion::new(
            &SmoothScrollTarget::Viewport,
            now,
            None,
            LayoutVector2D::zero(),
            total,
        );
        assert!((motion.duration - 0.15).abs() < 1e-6);
        // Firefox on a 60 Hz display (bench-new/smoothfeel.py), a Page Down of 764 px, its
        // first refresh sampled 25 ms after the key.
        let firefox = [76.0, 110.0, 124.0, 130.0, 114.0, 96.0, 70.0, 38.0, 6.0];
        let mut previous = 0.0;
        for (frame, expected) in firefox.iter().enumerate() {
            let seconds = 0.025 + frame as f32 / 60.0;
            let position = motion.position(total, motion.progress(seconds)).y;
            assert!((position - previous - expected).abs() < 10.0, "{frame}: {position}");
            previous = position;
        }
        assert_eq!(motion.position(total, 1.0).y, 764.0);
    }

    #[test]
    fn wheel_notches_are_shorter_when_spun_fast() {
        let now = Instant::now();
        let target = SmoothScrollTarget::NodeAt(DevicePoint::zero());
        let delta = LayoutVector2D::new(0.0, 100.0);
        let first = BezierMotion::new(&target, now, None, LayoutVector2D::zero(), delta);
        assert!((first.duration - 0.2).abs() < 1e-6);
        let mut motion = first;
        for notch in 1..4 {
            let at = now + Duration::from_millis(30 * notch);
            motion = BezierMotion::new(&target, at, Some(&motion), LayoutVector2D::zero(), delta);
        }
        assert!(motion.duration < 0.1, "{}", motion.duration);
    }

    #[test]
    fn added_scroll_carries_on_at_the_same_speed() {
        let now = Instant::now();
        let total = LayoutVector2D::new(0.0, 500.0);
        let target = SmoothScrollTarget::Viewport;
        let first = BezierMotion::new(&target, now, None, LayoutVector2D::zero(), total);
        let velocity = first.velocity(total, 0.4);
        let remaining = total - first.position(total, 0.4) + total;
        let second = BezierMotion::new(&target, now, Some(&first), velocity, remaining);
        let carried = second.velocity(remaining, 1e-4);
        assert!((carried.y - velocity.y).abs() < 0.02 * velocity.y, "{carried:?} {velocity:?}");
    }

    #[test]
    fn spring_keeps_its_velocity_when_retargeted() {
        let total = LayoutVector2D::new(0.0, 500.0);
        let (_, velocity) = spring(total, LayoutVector2D::new(0.0, 800.0), 0.0);
        assert_eq!(velocity.y, 800.0);
    }
}

/// A wheel gesture over a document with a non-passive wheel listener: wheel events less than
/// [`Self::GAP`] apart, as Gecko's wheel input blocks and Chromium's scroll latching. Only its first
/// event waits for script; if script does not cancel it, the rest of the gesture scrolls at
/// once and script gets those events as not cancelable, as in Chromium. A listener added
/// anywhere in the document (YouTube has one) made every wheel event wait for a busy script
/// thread: scrolling stood still for 80-120 ms at a time.
struct WheelTransaction {
    first_event: InputEventId,
    started: Instant,
    last_event: Instant,
    state: WheelTransactionState,
}

#[derive(PartialEq)]
enum WheelTransactionState {
    /// Waiting for script's answer to the first event.
    Waiting,
    /// Script did not cancel the first event, or did not answer within [`WheelTransaction::TIMEOUT`].
    Scrolling,
    /// Script canceled the first event: every event waits for script.
    Prevented,
}

impl WheelTransaction {
    /// Trackpad events come every 8 ms, also during momentum, and mouse wheel notches of one
    /// spin are well under this apart.
    const GAP: Duration = Duration::from_millis(500);
    /// Gecko's `apz.content_response_timeout`.
    const TIMEOUT: Duration = Duration::from_millis(400);

    /// Whether the wheel event `id` scrolls without waiting for script, starting a new gesture
    /// if the last one ended.
    fn scrolls_at_once(transaction: &mut Option<Self>, id: InputEventId) -> bool {
        let now = Instant::now();
        match transaction {
            Some(current) if now - current.last_event < Self::GAP => {
                current.last_event = now;
                if current.state == WheelTransactionState::Waiting &&
                    now - current.started > Self::TIMEOUT
                {
                    current.state = WheelTransactionState::Scrolling;
                }
                current.state == WheelTransactionState::Scrolling
            },
            _ => {
                *transaction = Some(Self {
                    first_event: id,
                    started: now,
                    last_event: now,
                    state: WheelTransactionState::Waiting,
                });
                false
            },
        }
    }

    /// Note script's answer to an input event. Returns true if it lets a waiting gesture scroll.
    fn first_event_handled(
        transaction: &mut Option<Self>,
        id: InputEventId,
        result: InputEventResult,
    ) -> bool {
        let Some(current) = transaction else {
            return false;
        };
        if current.first_event != id || current.state != WheelTransactionState::Waiting {
            return false;
        }
        current.state = if result.contains(InputEventResult::DefaultPrevented) {
            WheelTransactionState::Prevented
        } else {
            WheelTransactionState::Scrolling
        };
        current.state == WheelTransactionState::Scrolling
    }
}
