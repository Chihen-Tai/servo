/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The `servomse://` source of a Media Source Extensions player: a bin with one time
//! format appsrc per track buffer, fed coded frames in decode order. Seeks reach each
//! appsrc as `seek-data`, which restarts its track from the keyframe before the target.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use glib::subclass::prelude::*;
use gstreamer::prelude::*;
use gstreamer::subclass::prelude::*;
use servo_media_player::mse::{Codec, MediaSourceStore, TrackConfig};

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct ServoMseSrc;

    #[glib::object_subclass]
    impl ObjectSubclass for ServoMseSrc {
        const NAME: &'static str = "ServoMseSrc";
        type Type = super::ServoMseSrc;
        type ParentType = gstreamer::Bin;
        type Interfaces = (gstreamer::URIHandler,);
    }

    impl ObjectImpl for ServoMseSrc {
        fn constructed(&self) {
            self.parent_constructed();
            self.obj()
                .set_element_flags(gstreamer::ElementFlags::SOURCE);
        }
    }

    impl GstObjectImpl for ServoMseSrc {}

    impl ElementImpl for ServoMseSrc {
        fn metadata() -> Option<&'static gstreamer::subclass::ElementMetadata> {
            static METADATA: std::sync::LazyLock<gstreamer::subclass::ElementMetadata> =
                std::sync::LazyLock::new(|| {
                    gstreamer::subclass::ElementMetadata::new(
                        "Servo Media Source Extensions source",
                        "Source/Audio/Video",
                        "Plays the track buffers of a MediaSource",
                        "Servo developers",
                    )
                });
            Some(&*METADATA)
        }
    }

    impl BinImpl for ServoMseSrc {}

    impl URIHandlerImpl for ServoMseSrc {
        const URI_TYPE: gstreamer::URIType = gstreamer::URIType::Src;

        fn protocols() -> &'static [&'static str] {
            &["servomse"]
        }

        fn uri(&self) -> Option<String> {
            Some("servomse://".to_string())
        }

        fn set_uri(&self, _uri: &str) -> Result<(), glib::Error> {
            Ok(())
        }
    }
}

glib::wrapper! {
    pub struct ServoMseSrc(ObjectSubclass<imp::ServoMseSrc>)
        @extends gstreamer::Bin, gstreamer::Element, gstreamer::Object, @implements gstreamer::URIHandler;
}

pub fn register_servo_mse_src() -> Result<(), glib::BoolError> {
    gstreamer::Element::register(
        None,
        "servomsesrc",
        gstreamer::Rank::NONE,
        ServoMseSrc::static_type(),
    )
}

pub fn caps_for(config: &TrackConfig) -> gstreamer::Caps {
    let private = || gstreamer::Buffer::from_slice(config.codec_private.clone());
    let video = |name: &str| {
        let mut builder = gstreamer::Caps::builder(name);
        if config.width > 0 && config.height > 0 {
            builder = builder
                .field("width", config.width as i32)
                .field("height", config.height as i32);
        }
        builder
    };
    match config.codec {
        Codec::H264 => video("video/x-h264")
            .field(
                "stream-format",
                if config.in_band_parameters {
                    "avc3"
                } else {
                    "avc"
                },
            )
            .field("alignment", "au")
            .field("codec_data", private())
            .build(),
        Codec::H265 => video("video/x-h265")
            .field(
                "stream-format",
                if config.in_band_parameters {
                    "hev1"
                } else {
                    "hvc1"
                },
            )
            .field("alignment", "au")
            .field("codec_data", private())
            .build(),
        Codec::Av1 => {
            let mut builder = video("video/x-av1")
                .field("stream-format", "obu-stream")
                .field("alignment", "tu");
            if !config.codec_private.is_empty() {
                builder = builder.field("codec_data", private());
            }
            builder.build()
        },
        Codec::Vp8 => video("video/x-vp8").build(),
        Codec::Vp9 => video("video/x-vp9").build(),
        Codec::Aac => gstreamer::Caps::builder("audio/mpeg")
            .field("mpegversion", 4i32)
            .field("stream-format", "raw")
            .field("framed", true)
            .field("codec_data", private())
            .field("rate", config.rate as i32)
            .field("channels", config.channels as i32)
            .build(),
        Codec::Opus => {
            // OpusHead: channel count at 9, mapping family at 18.
            let channels = config.codec_private.get(9).copied().unwrap_or(2).max(1) as i32;
            let family = config.codec_private.get(18).copied().unwrap_or(0) as i32;
            let mut builder = gstreamer::Caps::builder("audio/x-opus")
                .field("channel-mapping-family", family)
                .field("rate", 48000i32)
                .field("channels", channels);
            if family == 0 {
                builder = builder
                    .field("stream-count", 1i32)
                    .field("coupled-count", (channels == 2) as i32);
            }
            builder.build()
        },
    }
}

struct FrameData(Arc<Vec<u8>>);

impl AsRef<[u8]> for FrameData {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

/// The playback state of one track buffer.
struct Feed {
    track: usize,
    appsrc: glib::WeakRef<gstreamer_app::AppSrc>,
    wants_data: AtomicBool,
    eos_sent: AtomicBool,
    /// Whether the start seek was seen: basesrc seeks every appsrc to 0 when it starts.
    started: AtomicBool,
    pending_seek: Mutex<Option<i64>>,
    config: Mutex<Option<Arc<TrackConfig>>>,
}

impl Feed {
    /// Pushes coded frames until the appsrc has enough or the track buffer runs dry.
    ///
    /// appsrc calls `seek-data` before it flushes its queue, with flushing already
    /// stopped, so frames pushed from another thread in between are dropped. Only the
    /// streaming thread (`need-data`, which runs after the flush) applies a pending seek;
    /// pushes from appends wait for it.
    fn pump(&self, store: &Mutex<MediaSourceStore>, streaming_thread: bool) {
        let Some(appsrc) = self.appsrc.upgrade() else {
            return;
        };
        let mut store = store.lock().unwrap();
        if streaming_thread {
            if let Some(time) = self.pending_seek.lock().unwrap().take() {
                store.seek_track(self.track, time);
                self.eos_sent.store(false, Ordering::Relaxed);
            }
        }
        while self.wants_data.load(Ordering::Relaxed) {
            if !streaming_thread && self.pending_seek.lock().unwrap().is_some() {
                return;
            }
            let Some(frame) = store.next_frame(self.track) else {
                if store.track_drained(self.track) && !self.eos_sent.swap(true, Ordering::Relaxed) {
                    let _ = appsrc.end_of_stream();
                }
                return;
            };
            let mut config = self.config.lock().unwrap();
            if config.as_ref().is_none_or(|config| {
                !Arc::ptr_eq(config, &frame.config) && **config != *frame.config
            }) {
                appsrc.set_caps(Some(&caps_for(&frame.config)));
                *config = Some(frame.config.clone());
            }
            drop(config);
            let mut buffer = gstreamer::Buffer::from_slice(FrameData(frame.data.clone()));
            {
                let buffer = buffer.get_mut().unwrap();
                buffer.set_pts(gstreamer::ClockTime::from_nseconds(frame.pts.max(0) as u64));
                buffer.set_dts(gstreamer::ClockTime::from_nseconds(frame.dts.max(0) as u64));
                buffer.set_duration(gstreamer::ClockTime::from_nseconds(
                    frame.duration.max(0) as u64
                ));
                if !frame.keyframe {
                    buffer.set_flags(gstreamer::BufferFlags::DELTA_UNIT);
                }
            }
            if appsrc.push_buffer(buffer).is_err() {
                // Flushing for a seek: the frame is handed out again afterwards.
                store.unread(self.track, frame.dts);
                return;
            }
        }
    }
}

/// Gives `src` one source pad per track buffer of `store`, and makes appends to the store
/// reach the pads.
pub fn attach(src: &gstreamer::Element, store: &Arc<Mutex<MediaSourceStore>>) {
    let bin = src.downcast_ref::<gstreamer::Bin>().unwrap();
    let track_count = store.lock().unwrap().tracks.len();
    let weak_store: Weak<Mutex<MediaSourceStore>> = Arc::downgrade(store);
    let mut feeds = Vec::new();
    let mut appsrcs = Vec::new();
    for track in 0..track_count {
        let appsrc = gstreamer_app::AppSrc::builder()
            .format(gstreamer::Format::Time)
            .stream_type(gstreamer_app::AppStreamType::Seekable)
            .is_live(false)
            .block(false)
            .max_bytes(16 * 1024 * 1024)
            .build();
        appsrc.set_property("max-time", 1_000_000_000u64);
        let feed = Arc::new(Feed {
            track,
            appsrc: appsrc.downgrade(),
            wants_data: AtomicBool::new(false),
            eos_sent: AtomicBool::new(false),
            started: AtomicBool::new(false),
            pending_seek: Mutex::new(None),
            config: Mutex::new(None),
        });
        let (need, enough, seek) = (feed.clone(), feed.clone(), feed.clone());
        let need_store = weak_store.clone();
        appsrc.set_callbacks(
            gstreamer_app::AppSrcCallbacks::builder()
                .need_data(move |_, _| {
                    need.wants_data.store(true, Ordering::Relaxed);
                    if let Some(store) = need_store.upgrade() {
                        need.pump(&store, true);
                    }
                })
                .enough_data(move |_| enough.wants_data.store(false, Ordering::Relaxed))
                .seek_data(move |_, time| {
                    // The start seek is not a seek: playback begins where the store
                    // was told to (a rebuilt pipeline) or at the first keyframe, as the
                    // media may start far from 0 (live streams, a DVR window).
                    if !seek.started.swap(true, Ordering::Relaxed) && time == 0 {
                        return true;
                    }
                    // The store is not locked here: the appsrc may hold its own lock.
                    *seek.pending_seek.lock().unwrap() = Some(time as i64);
                    true
                })
                .build(),
        );
        bin.add(&appsrc).unwrap();
        appsrcs.push(appsrc);
        feeds.push(feed);
    }
    // decodebin3 forwards a seek to the input of the first output that sends it and drops
    // the copies with the same seqnum, so a seek reaching any pad is applied to every
    // track here.
    let last_seek = Arc::new(Mutex::new(None::<gstreamer::Seqnum>));
    let weak_appsrcs: Vec<_> = appsrcs.iter().map(|appsrc| appsrc.downgrade()).collect();
    for (track, appsrc) in appsrcs.iter().enumerate() {
        let (last_seek, weak_appsrcs) = (last_seek.clone(), weak_appsrcs.clone());
        let pad = gstreamer::GhostPad::builder_with_target(&appsrc.static_pad("src").unwrap())
            .unwrap()
            .name(format!("src_{track}"))
            .event_function(move |pad, parent, event| {
                if event.type_() != gstreamer::EventType::Seek {
                    return gstreamer::Pad::event_default(pad, parent, event);
                }
                let mut last = last_seek.lock().unwrap();
                if *last == Some(event.seqnum()) {
                    return true;
                }
                *last = Some(event.seqnum());
                drop(last);
                weak_appsrcs
                    .iter()
                    .filter_map(|appsrc| appsrc.upgrade())
                    .fold(true, |ok, appsrc| appsrc.send_event(event.clone()) && ok)
            })
            .build();
        pad.set_active(true).ok();
        bin.add_pad(&pad).unwrap();
    }
    bin.no_more_pads();
    store.lock().unwrap().set_listener(Some(Arc::new(move || {
        if let Some(store) = weak_store.upgrade() {
            for feed in &feeds {
                feed.pump(&store, false);
            }
        }
    })));
}

/// vtdec (GStreamer 1.28) keeps its VideoToolbox session when AV1 caps change mid-stream
/// (a quality switch), and then outputs nothing: its AV1 setup only runs while it has no
/// session. The video sink then never prerolls, so playback freezes and seeks never
/// finish. Marking its source pad for renegotiation on the first frame after new caps
/// makes it build a session for the new resolution.
pub fn renegotiate_vtdec_on_new_caps(pipeline: &gstreamer::Element) {
    let Some(bin) = pipeline.downcast_ref::<gstreamer::Bin>() else {
        return;
    };
    bin.connect_deep_element_added(|_, _, element| {
        if !element
            .factory()
            .is_some_and(|factory| factory.name().starts_with("vtdec"))
        {
            return;
        }
        let (Some(sink), Some(src)) = (element.static_pad("sink"), element.static_pad("src"))
        else {
            return;
        };
        let caps_seen = AtomicBool::new(false);
        let pending = AtomicBool::new(false);
        sink.add_probe(
            gstreamer::PadProbeType::EVENT_DOWNSTREAM | gstreamer::PadProbeType::BUFFER,
            move |_, info| {
                match info.data {
                    Some(gstreamer::PadProbeData::Event(ref event))
                        if event.type_() == gstreamer::EventType::Caps =>
                    {
                        if caps_seen.swap(true, Ordering::Relaxed) {
                            pending.store(true, Ordering::Relaxed);
                        }
                    },
                    Some(gstreamer::PadProbeData::Buffer(_)) => {
                        if pending.swap(false, Ordering::Relaxed) {
                            src.mark_reconfigure();
                        }
                    },
                    _ => {},
                }
                gstreamer::PadProbeReturn::Ok
            },
        );
    });
}
