/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::reflect_dom_object;
use stylo_atoms::Atom;

use crate::dom::audio::audiotrack::AudioTrack;
use crate::dom::audio::audiotracklist::AudioTrackList;
use crate::dom::bindings::buffer_source::get_buffer_source_copy;
use crate::dom::bindings::codegen::Bindings::MediaSourceBinding::ReadyState;
use crate::dom::bindings::codegen::Bindings::SourceBufferBinding::{
    AppendMode, SourceBufferMethods,
};
use crate::dom::bindings::codegen::UnionTypes::ArrayBufferViewOrArrayBuffer;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::eventtarget::EventTarget;
use crate::dom::media::mediasource::MediaSource;
use crate::dom::media::videotrack::VideoTrack;
use crate::dom::media::videotracklist::VideoTrackList;
use crate::dom::timeranges::{TimeRanges, TimeRangesContainer};
use crate::dom::webvtt::texttracklist::TextTrackList;
use servo_media::player::mse::{
    ByteStreamFormat, CodedFrame, Demuxer, InitializationSegment, MediaSourceStore, TrackKind,
};

/// <https://w3c.github.io/media-source/#sourcebuffer>
#[dom_struct]
pub(crate) struct SourceBuffer {
    eventtarget: EventTarget,

    /// The media source this object belongs to, cleared once it is removed from the
    /// `sourceBuffers` attribute of its parent media source.
    media_source: MutNullableDom<MediaSource>,

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-mode>
    mode: Cell<AppendMode>,

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-updating>
    updating: Cell<bool>,

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-timestampoffset>
    timestamp_offset: Cell<f64>,

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowstart>
    append_window_start: Cell<f64>,

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowend>
    append_window_end: Cell<f64>,

    /// The track buffer in the media source store of each track of this source buffer,
    /// keyed by the track identifier the byte stream uses.
    ///
    /// <https://w3c.github.io/media-source/#track-buffer>
    track_buffers: DomRefCell<Vec<(u32, usize)>>,

    /// The largest presentation timestamp a coded frame of this source buffer has, used
    /// by the duration change algorithm.
    highest_presentation_timestamp: Cell<f64>,

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-audiotracks>
    audio_tracks: Dom<AudioTrackList>,

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-videotracks>
    video_tracks: Dom<VideoTrackList>,

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-texttracks>
    text_tracks: Dom<TextTrackList>,

    /// <https://w3c.github.io/media-source/#dfn-input-buffer>
    input_buffer: DomRefCell<Vec<u8>>,

    #[no_trace]
    #[ignore_malloc_size_of = "Holds at most one partial segment"]
    parser: DomRefCell<Demuxer>,

    /// Bumped whenever an in flight append or range removal is aborted, so that the task
    /// running it knows to stop.
    generation: Cell<u32>,

    /// <https://w3c.github.io/media-source/#dfn-first-initialization-segment-received-flag>
    first_initialization_segment_received: Cell<bool>,
}

impl SourceBuffer {
    fn new_inherited(
        media_source: &MediaSource,
        format: ByteStreamFormat,
        audio_tracks: &AudioTrackList,
        video_tracks: &VideoTrackList,
        text_tracks: &TextTrackList,
    ) -> SourceBuffer {
        SourceBuffer {
            eventtarget: EventTarget::new_inherited(),
            media_source: MutNullableDom::new(Some(media_source)),
            mode: Cell::new(AppendMode::Segments),
            updating: Cell::new(false),
            timestamp_offset: Cell::new(0.),
            append_window_start: Cell::new(0.),
            append_window_end: Cell::new(f64::INFINITY),
            track_buffers: DomRefCell::new(Vec::new()),
            highest_presentation_timestamp: Cell::new(f64::NAN),
            audio_tracks: Dom::from_ref(audio_tracks),
            video_tracks: Dom::from_ref(video_tracks),
            text_tracks: Dom::from_ref(text_tracks),
            input_buffer: DomRefCell::new(Vec::new()),
            parser: DomRefCell::new(Demuxer::new(format)),
            generation: Cell::new(0),
            first_initialization_segment_received: Cell::new(false),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        media_source: &MediaSource,
        format: ByteStreamFormat,
    ) -> DomRoot<SourceBuffer> {
        let global = media_source.global();
        let window = global.as_window();
        let audio_tracks = AudioTrackList::new(cx, window, &[], None);
        let video_tracks = VideoTrackList::new(cx, window, &[], None);
        let media_element = media_source
            .media_element()
            .expect("An open media source is attached to a media element");
        let text_tracks = TextTrackList::new(cx, &media_element, window, &[]);

        reflect_dom_object(
            cx,
            Box::new(SourceBuffer::new_inherited(
                media_source,
                format,
                &audio_tracks,
                &video_tracks,
                &text_tracks,
            )),
            window,
        )
    }

    pub(crate) fn updating(&self) -> bool {
        self.updating.get()
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-buffered>
    ///
    /// Steps 3 to 6: the intersection of the track buffer ranges of every track, since a
    /// frame is only playable where every track has one.
    pub(crate) fn buffered_ranges(&self) -> TimeRangesContainer {
        let mut track_ranges = self.track_ranges().into_iter();
        let Some(mut ranges) = track_ranges.next() else {
            return TimeRangesContainer::default();
        };
        for other in track_ranges {
            ranges = ranges.intersection(&other);
        }
        ranges
    }

    fn store(&self) -> Option<std::sync::Arc<std::sync::Mutex<MediaSourceStore>>> {
        self.media_source
            .get()
            .map(|media_source| media_source.store().clone())
    }

    fn track_ranges(&self) -> Vec<TimeRangesContainer> {
        let Some(store) = self.store() else {
            return vec![];
        };
        let mut store = store.lock().unwrap();
        self.track_buffers
            .borrow()
            .iter()
            .map(|(_, index)| {
                let mut ranges = TimeRangesContainer::default();
                for range in store.buffered(*index) {
                    let _ = ranges.add(range.start, range.end);
                }
                ranges
            })
            .collect()
    }

    pub(crate) fn initialized(&self) -> bool {
        self.first_initialization_segment_received.get()
    }

    /// The largest end time across the track buffers, which the duration change algorithm
    /// uses rather than the intersection.
    ///
    /// <https://w3c.github.io/media-source/#dfn-duration-change>
    pub(crate) fn highest_track_end_time(&self) -> Option<f64> {
        self.track_ranges()
            .iter()
            .filter_map(|ranges| ranges.end_time())
            .reduce(f64::max)
    }

    pub(crate) fn highest_presentation_timestamp(&self) -> Option<f64> {
        let timestamp = self.highest_presentation_timestamp.get();
        (!timestamp.is_nan()).then_some(timestamp)
    }

    /// Whether this source buffer belongs in `activeSourceBuffers`.
    ///
    /// <https://w3c.github.io/media-source/#dfn-active-track-flag>
    pub(crate) fn has_audio(&self) -> bool {
        self.audio_tracks.len() > 0
    }

    pub(crate) fn is_active(&self) -> bool {
        self.audio_tracks.enabled_index().is_some() || self.video_tracks.selected_index().is_some()
    }

    /// Detaches this source buffer from its media source, which the specification
    /// describes as removing it from the `sourceBuffers` attribute.
    pub(crate) fn detach(&self) {
        self.abort_append();
        self.audio_tracks.clear();
        self.video_tracks.clear();
        if let Some(store) = self.store() {
            let mut store = store.lock().unwrap();
            for (_, index) in self.track_buffers.borrow().iter() {
                store.remove(*index, 0., f64::INFINITY);
            }
        }
        self.track_buffers.borrow_mut().clear();
        self.media_source.set(None);
        self.input_buffer.borrow_mut().clear();
    }

    /// Aborts an in flight append, firing the events the specification asks for when a
    /// source buffer is removed or `abort()` is called while updating.
    pub(crate) fn abort_append(&self) {
        if !self.updating.get() {
            return;
        }

        // Step 2.1. Abort the buffer append algorithm if it is running.
        self.generation.set(self.generation.get().wrapping_add(1));
        self.input_buffer.borrow_mut().clear();

        // Step 2.2. Set the updating attribute to false.
        self.updating.set(false);

        // Step 2.3. Queue a task to fire an event named abort at this SourceBuffer object.
        self.queue_event(atom!("abort"));

        // Step 2.4. Queue a task to fire an event named updateend at this SourceBuffer
        // object.
        self.queue_event(Atom::from("updateend"));
    }

    fn parent_media_source(&self) -> Option<DomRoot<MediaSource>> {
        self.media_source.get()
    }

    /// The specification tests for removal from `sourceBuffers` in almost every method.
    fn require_attached(&self) -> Fallible<DomRoot<MediaSource>> {
        self.media_source.get().ok_or_else(|| {
            Error::InvalidState(Some(
                "The source buffer has been removed from the media source".into(),
            ))
        })
    }

    /// <https://w3c.github.io/media-source/#dfn-prepare-append>
    fn prepare_append(&self, incoming: usize) -> ErrorResult {
        // Step 1. If the SourceBuffer has been removed from the sourceBuffers attribute of
        // the parent media source then throw an InvalidStateError exception and abort
        // these steps.
        let media_source = self.require_attached()?;

        // Step 2. If the updating attribute equals true, then throw an InvalidStateError
        // exception and abort these steps.
        if self.updating.get() {
            return Err(Error::InvalidState(Some(
                "The source buffer is still updating".into(),
            )));
        }

        // Step 3. Let recent element error be determined by the media element error.
        // Step 4. If recent element error is true, then throw an InvalidStateError
        // exception and abort these steps.
        if let Some(media_element) = media_source.media_element()
            && media_element.in_error_state()
        {
            return Err(Error::InvalidState(Some(
                "The media element is in an error state".into(),
            )));
        }

        // Step 5. If the readyState attribute of the parent media source is in the "ended"
        // state then run the following steps.
        Self::reopen_media_source(&media_source);

        // Step 6. Run the coded frame eviction algorithm.
        // Step 7. If the buffer full flag equals true, then throw a QuotaExceededError
        // exception and abort these steps.
        let current_time = media_source.media_element().map_or(0., |media_element| {
            media_element.current_playback_position()
        });
        let tracks: Vec<usize> = self
            .track_buffers
            .borrow()
            .iter()
            .map(|(_, index)| *index)
            .collect();
        let fits = media_source
            .store()
            .lock()
            .unwrap()
            .evict(&tracks, current_time, incoming);
        if !fits {
            return Err(Error::QuotaExceeded {
                quota: None,
                requested: None,
            });
        }

        Ok(())
    }

    /// Moves the parent media source back to `"open"`, which several methods do when they
    /// are called while it is `"ended"`.
    fn reopen_media_source(media_source: &MediaSource) {
        if media_source.ready_state() == ReadyState::Ended {
            media_source.reopen();
        }
    }

    /// <https://w3c.github.io/media-source/#sourcebuffer-segment-parser-loop>
    fn buffer_append(&self, cx: &mut JSContext, generation: u32) {
        let data = std::mem::take(&mut *self.input_buffer.borrow_mut());

        let parsed = self.parser.borrow_mut().parse(&data);
        let Ok(parsed) = parsed else {
            // Step 2. If the input buffer contains bytes that violate the byte stream
            // format specification, then run the append error algorithm and abort this
            // algorithm.
            self.append_error(cx);
            return;
        };

        if let Some(initialization) = parsed.initialization
            && !self.initialization_segment_received(cx, initialization)
        {
            return;
        }

        // Step 6. Run the coded frame processing algorithm.
        self.process_coded_frames(parsed.frames);

        // Coded frame processing step 5: extend the duration to the highest end time.
        if let Some(media_source) = self.parent_media_source()
            && let Some(end) = self.highest_track_end_time()
            && (media_source.duration().is_nan() || end > media_source.duration())
        {
            let _ = media_source.duration_change(end);
        }

        if generation != self.generation.get() {
            return;
        }

        if let Some(media_source) = self.parent_media_source() {
            media_source.media_data_appended();
        }

        // Step 7. Set the updating attribute to false.
        self.updating.set(false);

        // Step 8. Queue a task to fire an event named update at this SourceBuffer object.
        self.queue_event(Atom::from("update"));

        // Step 9. Queue a task to fire an event named updateend at this SourceBuffer
        // object.
        self.queue_event(Atom::from("updateend"));
    }

    /// <https://w3c.github.io/media-source/#sourcebuffer-coded-frame-processing>
    fn process_coded_frames(&self, frames: Vec<CodedFrame>) {
        let Some(store) = self.store() else {
            return;
        };
        if frames.is_empty() {
            return;
        }
        let window = self.append_window_start.get()..self.append_window_end.get();
        let mut highest = self.highest_presentation_timestamp.get();
        {
            let mut store = store.lock().unwrap();
            for (id, index) in self.track_buffers.borrow().iter() {
                let track_frames: Vec<CodedFrame> = frames
                    .iter()
                    .filter(|frame| frame.track == *id)
                    .cloned()
                    .collect();
                if track_frames.is_empty() {
                    continue;
                }
                if let Some(pts) = store.process_frames(
                    *index,
                    track_frames,
                    self.timestamp_offset.get(),
                    window.clone(),
                ) {
                    highest = if highest.is_nan() {
                        pts
                    } else {
                        highest.max(pts)
                    };
                }
            }
        }
        self.highest_presentation_timestamp.set(highest);
        MediaSourceStore::notify(&store);
    }

    /// <https://w3c.github.io/media-source/#dfn-initialization-segment-received>
    ///
    /// Returns whether the segment was accepted.
    fn initialization_segment_received(
        &self,
        cx: &mut JSContext,
        initialization: InitializationSegment,
    ) -> bool {
        let Some(media_source) = self.parent_media_source() else {
            return false;
        };

        // Step 1. Update the duration attribute if it currently equals NaN.
        if media_source.duration().is_nan() {
            let duration = initialization.duration.unwrap_or(f64::INFINITY);
            let _ = media_source.duration_change(duration);
        }

        // Step 2. If the initialization segment has no audio, video, or text tracks, then
        // run the append error algorithm and abort these steps.
        if initialization.tracks.is_empty() {
            self.append_error(cx);
            return false;
        }

        // Step 3. If the first initialization segment received flag is true, then verify
        // that the segment describes the same tracks as the first one did.
        if self.first_initialization_segment_received.get() {
            let audio = initialization
                .tracks
                .iter()
                .filter(|track| track.kind == TrackKind::Audio)
                .count();
            let video = initialization
                .tracks
                .iter()
                .filter(|track| track.kind == TrackKind::Video)
                .count();
            if audio != self.audio_tracks.len() || video != self.video_tracks.len() {
                self.append_error(cx);
                return false;
            }
            // Another representation may number its tracks differently. With one track of
            // each type the IDs need not match, so map them by type and order.
            let store = media_source.store().lock().unwrap();
            let mut track_buffers = self.track_buffers.borrow_mut();
            let mut mapped = Vec::new();
            for track in &initialization.tracks {
                if let Some(entry) = track_buffers.iter_mut().find(|(_, index)| {
                    store.tracks[*index].kind == track.kind && !mapped.contains(index)
                }) {
                    entry.0 = track.id;
                    mapped.push(entry.1);
                }
            }
            return true;
        }

        // Step 5. If the first initialization segment received flag is false, then create
        // the track objects the segment describes.
        let global = self.global();
        let window = global.as_window();
        for track in &initialization.tracks {
            let id = DOMString::from(track.id.to_string());
            match track.kind {
                TrackKind::Audio => {
                    let kind = if self.audio_tracks.len() == 0 {
                        DOMString::from("main")
                    } else {
                        DOMString::new()
                    };
                    let audio_track = AudioTrack::new(
                        cx,
                        window,
                        id,
                        kind,
                        DOMString::new(),
                        DOMString::new(),
                        Some(&self.audio_tracks),
                    );
                    self.audio_tracks.add(&audio_track);

                    // Step 5.2.7. If audioTracks.length equals 1, then set the enabled
                    // property on the new AudioTrack object to true and set active track
                    // flag to true.
                    if self.audio_tracks.len() == 1 {
                        self.audio_tracks.set_enabled(0, true);
                    }
                },
                TrackKind::Video => {
                    let kind = if self.video_tracks.len() == 0 {
                        DOMString::from("main")
                    } else {
                        DOMString::new()
                    };
                    let video_track = VideoTrack::new(
                        cx,
                        window,
                        id,
                        kind,
                        DOMString::new(),
                        DOMString::new(),
                        Some(&self.video_tracks),
                    );
                    self.video_tracks.add(&video_track);

                    // Step 5.3.7. If videoTracks.length equals 1, then set the selected
                    // property on the new VideoTrack object to true and set active track
                    // flag to true.
                    if self.video_tracks.len() == 1 {
                        self.video_tracks.set_selected(0, true);
                    }
                },
                // Text tracks of a media segment carry cues we have no way of surfacing
                // yet, so they are not exposed.
                TrackKind::Text => {},
            }
        }

        // Step 5.4. Create a track buffer to store coded frames for each track.
        {
            let mut track_buffers = self.track_buffers.borrow_mut();
            let mut store = media_source.store().lock().unwrap();
            for track in &initialization.tracks {
                if track.kind != TrackKind::Text
                    && track.config.is_some()
                    && !track_buffers.iter().any(|(id, _)| *id == track.id)
                {
                    track_buffers.push((track.id, store.add_track(track.kind)));
                }
            }
        }

        // Step 5.6. Set first initialization segment received flag to true.
        self.first_initialization_segment_received.set(true);

        // Step 6. If the active track flag equals true, then add this SourceBuffer to
        // activeSourceBuffers.
        media_source.update_active_source_buffers();

        // Step 7. If each object in sourceBuffers of the parent media source has first
        // initialization segment received flag equal to true, then set the
        // HTMLMediaElement.readyState attribute to HAVE_METADATA.
        if media_source.all_initialized()
            && let Some(media_element) = media_source.media_element()
        {
            media_element.media_source_metadata_received(cx);
        }

        true
    }

    /// <https://w3c.github.io/media-source/#dfn-append-error>
    fn append_error(&self, cx: &mut JSContext) {
        // Step 1. Run the reset parser state algorithm.
        self.reset_parser_state();

        // Step 2. Set the updating attribute to false.
        self.updating.set(false);

        // Step 3. Queue a task to fire an event named error at this SourceBuffer object.
        self.queue_event(atom!("error"));

        // Step 4. Queue a task to fire an event named updateend at this SourceBuffer
        // object.
        self.queue_event(Atom::from("updateend"));

        // Step 5. Run the end of stream algorithm with the error parameter set to
        // "decode".
        if let Some(media_source) = self.parent_media_source() {
            media_source.end_of_stream_with_decode_error(cx);
        }
    }

    /// <https://w3c.github.io/media-source/#sourcebuffer-reset-parser-state>
    fn reset_parser_state(&self) {
        self.input_buffer.borrow_mut().clear();
        self.parser.borrow_mut().reset();
        if let Some(store) = self.store() {
            let mut store = store.lock().unwrap();
            for (_, index) in self.track_buffers.borrow().iter() {
                store.reset_track(*index);
            }
        }
    }

    /// <https://w3c.github.io/media-source/#dfn-range-removal>
    fn range_removal(&self, start: f64, end: f64, generation: u32) {
        // Step 3. Run the coded frame removal algorithm.
        if let Some(store) = self.store() {
            {
                let mut store = store.lock().unwrap();
                let tracks = self.track_buffers.borrow();
                let mut removed_last = false;
                for (_, index) in tracks.iter() {
                    removed_last |= store.remove(*index, start, end);
                }
                if removed_last {
                    for (_, index) in tracks.iter() {
                        store.reset_track(*index);
                    }
                }
            }
            MediaSourceStore::notify(&store);
        }

        if generation != self.generation.get() {
            return;
        }

        if let Some(media_source) = self.parent_media_source() {
            media_source.media_data_appended();
        }

        // Step 4. Set the updating attribute to false.
        self.updating.set(false);

        // Step 5. Queue a task to fire an event named update at this SourceBuffer object.
        self.queue_event(Atom::from("update"));

        // Step 6. Queue a task to fire an event named updateend at this SourceBuffer
        // object.
        self.queue_event(Atom::from("updateend"));
    }

    /// Whether a structure is half parsed, which the specification tracks as the
    /// `PARSING_MEDIA_SEGMENT` append state.
    fn is_parsing_media_segment(&self) -> bool {
        self.parser.borrow().is_parsing_segment()
    }

    fn queue_event(&self, name: Atom) {
        let this = Trusted::new(self);
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue(task!(fire_source_buffer_event: move |cx| {
                let this = this.root();
                this.upcast::<EventTarget>().fire_event(cx, name);
            }));
    }
}

impl SourceBufferMethods<crate::DomTypeHolder> for SourceBuffer {
    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-mode>
    fn Mode(&self) -> AppendMode {
        self.mode.get()
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-mode>
    fn SetMode(&self, value: AppendMode) -> ErrorResult {
        // Step 1. If this object has been removed from the sourceBuffers attribute of the
        // parent media source, then throw an InvalidStateError exception and abort these
        // steps.
        let media_source = self.require_attached()?;

        // Step 2. If the updating attribute equals true, then throw an InvalidStateError
        // exception and abort these steps.
        if self.updating.get() {
            return Err(Error::InvalidState(Some(
                "The source buffer is still updating".into(),
            )));
        }

        // Step 3. Let new mode equal the new value being assigned to this attribute.
        // Step 4. If generate timestamps flag equals true and new mode equals "segments",
        // then throw a TypeError exception and abort these steps.
        // Neither byte stream format we support sets the generate timestamps flag.

        // Step 5. If the readyState attribute of the parent media source is in the "ended"
        // state then run the following steps.
        Self::reopen_media_source(&media_source);

        // Step 6. If the append state equals PARSING_MEDIA_SEGMENT, then throw an
        // InvalidStateError and abort these steps.
        if self.is_parsing_media_segment() {
            return Err(Error::InvalidState(Some(
                "A media segment is still being parsed".into(),
            )));
        }

        // Step 7. If the new mode equals "sequence", then set the group start timestamp to
        // the group end timestamp.
        // Step 8. Update the attribute to new mode.
        self.mode.set(value);

        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-updating>
    fn Updating(&self) -> bool {
        self.updating.get()
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-buffered>
    fn GetBuffered(&self, cx: &mut JSContext) -> Fallible<DomRoot<TimeRanges>> {
        // Step 1. If this object has been removed from the sourceBuffers attribute of the
        // parent media source then throw an InvalidStateError exception and abort these
        // steps.
        self.require_attached()?;

        // Steps 2-6 compute the intersection of the track buffer ranges, which is what
        // this source buffer keeps.
        let global = self.global();
        Ok(TimeRanges::new(
            cx,
            global.as_window(),
            self.buffered_ranges(),
        ))
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-timestampoffset>
    fn TimestampOffset(&self) -> Finite<f64> {
        Finite::wrap(self.timestamp_offset.get())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-timestampoffset>
    fn SetTimestampOffset(&self, value: Finite<f64>) -> ErrorResult {
        // Step 2. If this object has been removed from the sourceBuffers attribute of the
        // parent media source, then throw an InvalidStateError exception and abort these
        // steps.
        let media_source = self.require_attached()?;

        // Step 3. If the updating attribute equals true, then throw an InvalidStateError
        // exception and abort these steps.
        if self.updating.get() {
            return Err(Error::InvalidState(Some(
                "The source buffer is still updating".into(),
            )));
        }

        // Step 4. If the readyState attribute of the parent media source is in the "ended"
        // state then run the following steps.
        Self::reopen_media_source(&media_source);

        // Step 5. If the append state equals PARSING_MEDIA_SEGMENT, then throw an
        // InvalidStateError and abort these steps.
        if self.is_parsing_media_segment() {
            return Err(Error::InvalidState(Some(
                "A media segment is still being parsed".into(),
            )));
        }

        // Step 6. If the mode attribute equals "sequence", then set the group start
        // timestamp to new timestamp offset.
        // Step 7. Update the attribute to new timestamp offset.
        self.timestamp_offset.set(*value);

        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-audiotracks>
    fn AudioTracks(&self) -> DomRoot<AudioTrackList> {
        DomRoot::from_ref(&*self.audio_tracks)
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-videotracks>
    fn VideoTracks(&self) -> DomRoot<VideoTrackList> {
        DomRoot::from_ref(&*self.video_tracks)
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-texttracks>
    fn TextTracks(&self) -> DomRoot<TextTrackList> {
        DomRoot::from_ref(&*self.text_tracks)
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowstart>
    fn AppendWindowStart(&self) -> Finite<f64> {
        Finite::wrap(self.append_window_start.get())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowstart>
    fn SetAppendWindowStart(&self, value: Finite<f64>) -> ErrorResult {
        // Step 1. If this object has been removed from the sourceBuffers attribute of the
        // parent media source, then throw an InvalidStateError exception and abort these
        // steps.
        self.require_attached()?;

        // Step 2. If the updating attribute equals true, then throw an InvalidStateError
        // exception and abort these steps.
        if self.updating.get() {
            return Err(Error::InvalidState(Some(
                "The source buffer is still updating".into(),
            )));
        }

        // Step 3. If the new value is less than 0 or greater than or equal to
        // appendWindowEnd then throw a TypeError exception and abort these steps.
        if *value < 0. || *value >= self.append_window_end.get() {
            return Err(Error::Type(
                c"The append window start is out of range".to_owned(),
            ));
        }

        // Step 4. Update the attribute to the new value.
        self.append_window_start.set(*value);

        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowend>
    fn AppendWindowEnd(&self) -> f64 {
        self.append_window_end.get()
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendwindowend>
    fn SetAppendWindowEnd(&self, value: f64) -> ErrorResult {
        // Step 1. If this object has been removed from the sourceBuffers attribute of the
        // parent media source, then throw an InvalidStateError exception and abort these
        // steps.
        self.require_attached()?;

        // Step 2. If the updating attribute equals true, then throw an InvalidStateError
        // exception and abort these steps.
        if self.updating.get() {
            return Err(Error::InvalidState(Some(
                "The source buffer is still updating".into(),
            )));
        }

        // Step 3. If the new value equals NaN, then throw a TypeError and abort these
        // steps.
        // Step 4. If the new value is less than or equal to appendWindowStart then throw a
        // TypeError exception and abort these steps.
        if value.is_nan() || value <= self.append_window_start.get() {
            return Err(Error::Type(
                c"The append window end is out of range".to_owned(),
            ));
        }

        // Step 5. Update the attribute to the new value.
        self.append_window_end.set(value);

        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-appendbuffer>
    fn AppendBuffer(&self, data: ArrayBufferViewOrArrayBuffer) -> ErrorResult {
        let bytes = match &data {
            ArrayBufferViewOrArrayBuffer::ArrayBufferView(view) => {
                get_buffer_source_copy(view.into())
            },
            ArrayBufferViewOrArrayBuffer::ArrayBuffer(buffer) => {
                get_buffer_source_copy(buffer.into())
            },
        };

        // Step 1. Run the prepare append algorithm.
        self.prepare_append(bytes.len())?;

        // Step 2. Add data to the end of the input buffer.
        self.input_buffer.borrow_mut().extend_from_slice(&bytes);

        // Step 3. Set the updating attribute to true.
        self.updating.set(true);

        // Step 4. Queue a task to fire an event named updatestart at this SourceBuffer
        // object.
        // Step 5. Asynchronously run the buffer append algorithm.
        let this = Trusted::new(self);
        let generation = self.generation.get();
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue(task!(source_buffer_append: move |cx| {
                let this = this.root();
                if generation != this.generation.get() {
                    return;
                }
                this.upcast::<EventTarget>().fire_event(cx, Atom::from("updatestart"));
                this.buffer_append(cx, generation);
            }));

        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-abort>
    fn Abort(&self) -> ErrorResult {
        // Step 1. If this object has been removed from the sourceBuffers attribute of the
        // parent media source then throw an InvalidStateError exception and abort these
        // steps.
        let media_source = self.require_attached()?;

        // Step 2. If the readyState attribute of the parent media source is not in the
        // "open" state then throw an InvalidStateError exception and abort these steps.
        if media_source.ready_state() != ReadyState::Open {
            return Err(Error::InvalidState(Some(
                "The media source is not open".into(),
            )));
        }

        // Step 3. If the range removal algorithm is running, then throw an
        // InvalidStateError exception and abort these steps.
        // Range removal completes within the task that starts it, so it is never running
        // when script regains control.

        // Step 4. If the updating attribute equals true, then run the following steps.
        self.abort_append();

        // Step 5. Run the reset parser state algorithm.
        self.reset_parser_state();

        // Step 6. Set appendWindowStart to the presentation start time.
        self.append_window_start.set(0.);

        // Step 7. Set appendWindowEnd to positive Infinity.
        self.append_window_end.set(f64::INFINITY);

        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-changetype>
    fn ChangeType(&self, type_: DOMString) -> ErrorResult {
        // Step 1. If type is an empty string then throw a TypeError exception and abort
        // these steps.
        if type_.is_empty() {
            return Err(Error::Type(c"The type must not be empty".to_owned()));
        }

        // Step 2. If this object has been removed from the sourceBuffers attribute of the
        // parent media source, then throw an InvalidStateError exception and abort these
        // steps.
        let media_source = self.require_attached()?;

        // Step 3. If the updating attribute equals true, then throw an InvalidStateError
        // exception and abort these steps.
        if self.updating.get() {
            return Err(Error::InvalidState(Some(
                "The source buffer is still updating".into(),
            )));
        }

        // Step 4. If type contains a MIME type that is not supported, or contains a MIME
        // type that is not supported with the types specified (currently or previously) of
        // SourceBuffer objects in the sourceBuffers attribute of the parent media source,
        // then throw a NotSupportedError exception and abort these steps.
        let format = MediaSource::byte_stream_format(&type_.str()).ok_or_else(|| {
            Error::NotSupported(Some(format!("The type \"{type_}\" is not supported")))
        })?;

        if self.parser.borrow().format() != format {
            *self.parser.borrow_mut() = Demuxer::new(format);
        }

        // Step 5. If the readyState attribute of the parent media source is in the "ended"
        // state then run the following steps.
        Self::reopen_media_source(&media_source);

        // Step 6. Run the reset parser state algorithm.
        self.reset_parser_state();

        // Steps 7-9. Update the generate timestamps flag, the append state, and the type.

        Ok(())
    }

    /// <https://w3c.github.io/media-source/#dom-sourcebuffer-remove>
    fn Remove(&self, start: Finite<f64>, end: f64) -> ErrorResult {
        // Step 1. If this object has been removed from the sourceBuffers attribute of the
        // parent media source then throw an InvalidStateError exception and abort these
        // steps.
        let media_source = self.require_attached()?;

        // Step 2. If the updating attribute equals true, then throw an InvalidStateError
        // exception and abort these steps.
        if self.updating.get() {
            return Err(Error::InvalidState(Some(
                "The source buffer is still updating".into(),
            )));
        }

        // Step 3. If duration equals NaN, then throw a TypeError exception and abort these
        // steps.
        let duration = media_source.duration();
        if duration.is_nan() {
            return Err(Error::Type(
                c"The media source has no known duration".to_owned(),
            ));
        }

        // Step 4. If start is negative or greater than duration, then throw a TypeError
        // exception and abort these steps.
        let start = *start;
        if start < 0. || start > duration {
            return Err(Error::Type(
                c"The start is negative or past the duration".to_owned(),
            ));
        }

        // Step 5. If end is less than or equal to start or end equals NaN, then throw a
        // TypeError exception and abort these steps.
        if end <= start || end.is_nan() {
            return Err(Error::Type(
                c"The end is not greater than the start".to_owned(),
            ));
        }

        // Step 6. If the readyState attribute of the parent media source is in the "ended"
        // state then run the following steps.
        Self::reopen_media_source(&media_source);

        // Step 7. Run the range removal algorithm with start and end as the start and end
        // of the removal range.
        //
        // Step 7.1 of that algorithm sets updating to true, and step 7.2 queues the
        // updatestart event before the removal itself runs.
        self.updating.set(true);

        let this = Trusted::new(self);
        let generation = self.generation.get();
        self.global()
            .task_manager()
            .media_element_task_source()
            .queue(task!(source_buffer_range_removal: move |cx| {
                let this = this.root();
                if generation != this.generation.get() {
                    return;
                }
                this.upcast::<EventTarget>().fire_event(cx, Atom::from("updatestart"));
                this.range_removal(start, end, generation);
            }));

        Ok(())
    }

    // <https://w3c.github.io/media-source/#dom-sourcebuffer-onupdatestart>
    event_handler!(updatestart, GetOnupdatestart, SetOnupdatestart);

    // <https://w3c.github.io/media-source/#dom-sourcebuffer-onupdate>
    event_handler!(update, GetOnupdate, SetOnupdate);

    // <https://w3c.github.io/media-source/#dom-sourcebuffer-onupdateend>
    event_handler!(updateend, GetOnupdateend, SetOnupdateend);

    // <https://w3c.github.io/media-source/#dom-sourcebuffer-onerror>
    event_handler!(error, GetOnerror, SetOnerror);

    // <https://w3c.github.io/media-source/#dom-sourcebuffer-onabort>
    event_handler!(abort, GetOnabort, SetOnabort);
}
