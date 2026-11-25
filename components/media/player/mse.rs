/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Media Source Extensions support that does not depend on a media backend: byte stream
//! demuxers for fragmented ISO BMFF and WebM, and the track buffers that hold the coded
//! frames script appended. The backend reads coded frames out of a [`MediaSourceStore`]
//! in decode order.
//!
//! The coded frame processing, removal and eviction algorithms follow the Media Source
//! Extensions specification, with the eviction policy ported from Gecko's
//! `TrackBuffersManager` (MPL-2.0).

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::{Arc, Mutex};

const NS: f64 = 1_000_000_000.;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ByteStreamFormat {
    IsoBmff,
    WebM,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackKind {
    Audio,
    Video,
    Text,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    H265,
    Av1,
    Vp8,
    Vp9,
    Aac,
    Opus,
}

/// What a decoder needs to know about a track.
#[derive(Clone, Debug, PartialEq)]
pub struct TrackConfig {
    pub codec: Codec,
    /// avcC, hvcC, av1C, AudioSpecificConfig or OpusHead, depending on the codec.
    pub codec_private: Vec<u8>,
    /// Parameter sets are carried in band (avc3, hev1).
    pub in_band_parameters: bool,
    pub width: u32,
    pub height: u32,
    pub rate: u32,
    pub channels: u32,
}

#[derive(Clone, Debug)]
pub struct TrackDescription {
    pub id: u32,
    pub kind: TrackKind,
    pub config: Option<Arc<TrackConfig>>,
}

#[derive(Clone, Debug)]
pub struct InitializationSegment {
    pub duration: Option<f64>,
    pub tracks: Vec<TrackDescription>,
}

/// A coded frame. Times are in nanoseconds.
#[derive(Clone, Debug)]
pub struct CodedFrame {
    pub track: u32,
    pub pts: i64,
    pub dts: i64,
    pub duration: i64,
    pub keyframe: bool,
    pub data: Arc<Vec<u8>>,
    pub config: Arc<TrackConfig>,
}

impl CodedFrame {
    fn end(&self) -> i64 {
        self.pts + self.duration
    }
}

#[derive(Default)]
pub struct ParsedSegments {
    pub initialization: Option<InitializationSegment>,
    pub frames: Vec<CodedFrame>,
}

#[derive(Debug)]
pub struct ParseError;

fn be(data: &[u8], offset: usize, len: usize) -> Option<u64> {
    let bytes = data.get(offset..offset + len)?;
    Some(bytes.iter().fold(0, |acc, byte| (acc << 8) | *byte as u64))
}

/// Calls `visitor` with the type and payload of each complete box in `data`. Boxes with an
/// empty payload carry nothing and are skipped, so full boxes always have their version byte.
fn boxes<'a>(data: &'a [u8], mut visitor: impl FnMut(&'a [u8], &'a [u8])) {
    let mut pos = 0;
    while let Some((header, size)) = box_header(&data[pos..]) {
        if size == 0 || pos + size > data.len() {
            return;
        }
        if size > header {
            visitor(&data[pos + 4..pos + 8], &data[pos + header..pos + size]);
        }
        pos += size;
    }
}

/// Returns the header length and the total size of the box at the start of `data`.
fn box_header(data: &[u8]) -> Option<(usize, usize)> {
    let size = be(data, 0, 4)? as usize;
    match size {
        // A 64-bit size must cover its own header. Sizes past 1 TiB are refused so that
        // callers can add offsets to them without overflowing.
        1 => match be(data, 8, 8)? {
            large @ 16..=0xFF_FFFF_FFFF => Some((16, large as usize)),
            _ => None,
        },
        // A box that extends to the end of the file cannot be delimited in a byte stream.
        0 => None,
        size if size >= 8 => Some((8, size)),
        _ => None,
    }
}

fn child<'a>(data: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    let mut found = None;
    boxes(data, |kind, payload| {
        if found.is_none() && kind == name {
            found = Some(payload);
        }
    });
    found
}

#[derive(Clone, Debug, Default)]
struct Mp4Track {
    timescale: u32,
    /// Media time the first edit starts at, in track timescale units.
    edit_offset: i64,
    default_duration: u32,
    default_size: u32,
    default_flags: u32,
    config: Option<Arc<TrackConfig>>,
}

#[derive(Default)]
struct WebMTrack {
    default_duration: i64,
    config: Option<Arc<TrackConfig>>,
    /// The last frame, held back until the next one gives it a duration.
    pending: Option<CodedFrame>,
    last_duration: i64,
}

enum State {
    IsoBmff {
        tracks: BTreeMap<u32, Mp4Track>,
    },
    WebM {
        tracks: BTreeMap<u32, WebMTrack>,
        timecode_scale: i64,
        duration: Option<f64>,
        cluster_timecode: Option<i64>,
        /// Bytes left in the current cluster, when its size is known.
        cluster_remaining: Option<usize>,
    },
}

/// Splits an appended byte stream into initialization segments and coded frames.
pub struct Demuxer {
    format: ByteStreamFormat,
    input: Vec<u8>,
    state: State,
    /// The media segment `input` starts with, once its moof is parsed: where its mdat ends
    /// and the samples not handed out yet (offset, size, frame without data). Samples are
    /// handed out as soon as their bytes arrive, since sites append segments piecemeal as
    /// they download and expect `buffered` to grow meanwhile.
    segment: Option<(
        usize,
        std::collections::VecDeque<(usize, usize, CodedFrame)>,
    )>,
}

impl Demuxer {
    pub fn new(format: ByteStreamFormat) -> Demuxer {
        let state = match format {
            ByteStreamFormat::IsoBmff => State::IsoBmff {
                tracks: BTreeMap::new(),
            },
            ByteStreamFormat::WebM => State::WebM {
                tracks: BTreeMap::new(),
                timecode_scale: 1_000_000,
                duration: None,
                cluster_timecode: None,
                cluster_remaining: None,
            },
        };
        Demuxer {
            format,
            input: Vec::new(),
            state,
            segment: None,
        }
    }

    pub fn format(&self) -> ByteStreamFormat {
        self.format
    }

    /// <https://w3c.github.io/media-source/#sourcebuffer-reset-parser-state>
    pub fn reset(&mut self) {
        self.input.clear();
        self.segment = None;
        if let State::WebM {
            cluster_timecode,
            cluster_remaining,
            tracks,
            ..
        } = &mut self.state
        {
            *cluster_timecode = None;
            *cluster_remaining = None;
            for track in tracks.values_mut() {
                track.pending = None;
            }
        }
    }

    /// Whether part of a media segment is waiting for more bytes.
    pub fn is_parsing_segment(&self) -> bool {
        !self.input.is_empty()
            || self.segment.is_some()
            || matches!(
                self.state,
                State::WebM {
                    cluster_timecode: Some(_),
                    ..
                }
            )
    }

    pub fn parse(&mut self, data: &[u8]) -> Result<ParsedSegments, ParseError> {
        self.input.extend_from_slice(data);
        let mut out = ParsedSegments::default();
        loop {
            let consumed = match self.format {
                ByteStreamFormat::IsoBmff => self.parse_isobmff(&mut out),
                ByteStreamFormat::WebM => self.parse_webm(&mut out),
            };
            match consumed {
                Ok(0) => return Ok(out),
                Ok(consumed) => {
                    self.input.drain(..consumed);
                },
                Err(error) => {
                    self.input.clear();
                    self.segment = None;
                    return Err(error);
                },
            }
        }
    }

    fn parse_isobmff(&mut self, out: &mut ParsedSegments) -> Result<usize, ParseError> {
        let State::IsoBmff { tracks } = &mut self.state else {
            unreachable!()
        };
        let data = &self.input;
        let mut pos = 0;
        loop {
            if let Some((end, samples)) = &mut self.segment {
                // The segment always starts at the beginning of the input.
                while let Some((offset, size, _)) = samples.front() {
                    let Some(bytes) = data.get(*offset..offset + size) else {
                        break;
                    };
                    let (_, _, mut frame) = samples.pop_front().unwrap();
                    frame.data = Arc::new(bytes.to_vec());
                    out.frames.push(frame);
                }
                if !samples.is_empty() || data.len() < *end {
                    return Ok(0);
                }
                pos = *end;
                self.segment = None;
            }
            if data.len() - pos < 8 {
                break;
            }
            let Some((header, size)) = box_header(&data[pos..]) else {
                return Err(ParseError);
            };
            let kind = &data[pos + 4..pos + 8];
            if kind == b"moof" {
                // A media segment is a moof and the mdat that follows it.
                if pos + size + 8 > data.len() {
                    break;
                }
                let Some((_, mdat_size)) = box_header(&data[pos + size..]) else {
                    return Err(ParseError);
                };
                if &data[pos + size + 4..pos + size + 8] != b"mdat" {
                    return Err(ParseError);
                }
                if pos > 0 {
                    // Come back with the segment at the beginning of the input.
                    break;
                }
                let mut samples = Vec::new();
                parse_moof(tracks, &data[header..size], size + mdat_size, &mut samples)?;
                samples.sort_by_key(|(offset, _, _)| *offset);
                self.segment = Some((size + mdat_size, samples.into()));
                continue;
            }
            if pos + size > data.len() {
                break;
            }
            let payload = &data[pos + header..pos + size];
            match kind {
                b"moov" => {
                    out.initialization = Some(parse_moov(tracks, payload)?);
                },
                // Anything else (a lone mdat, pssh, meta) carries nothing we can place.
                _ => {},
            }
            pos += size;
        }
        Ok(pos)
    }

    fn parse_webm(&mut self, out: &mut ParsedSegments) -> Result<usize, ParseError> {
        let State::WebM {
            tracks,
            timecode_scale,
            duration,
            cluster_timecode,
            cluster_remaining,
        } = &mut self.state
        else {
            unreachable!()
        };
        let data = &self.input;
        let mut pos = 0;
        loop {
            let Some((id, header, size)) = ebml_element(&data[pos..]) else {
                break;
            };
            match id {
                // Master elements whose children are parsed as they arrive, so that their
                // size (often unknown) never has to be buffered.
                SEGMENT => {
                    pos += header;
                    continue;
                },
                CLUSTER => {
                    *cluster_timecode = Some(0);
                    *cluster_remaining = size;
                    pos += header;
                    continue;
                },
                _ => {},
            }
            let Some(size) = size else {
                return Err(ParseError);
            };
            if pos + header + size > data.len() {
                break;
            }
            let payload = &data[pos + header..pos + header + size];
            match id {
                EBML_HEADER => {
                    *cluster_timecode = None;
                    *cluster_remaining = None;
                },
                INFO => {
                    for_each_ebml(payload, |id, value| match id {
                        TIMECODE_SCALE => *timecode_scale = ebml_uint(value) as i64,
                        DURATION => *duration = ebml_float(value),
                        _ => {},
                    });
                },
                TRACKS => {
                    let scale = *timecode_scale as f64 / NS;
                    let mut descriptions = Vec::new();
                    for_each_ebml(payload, |id, entry| {
                        if id == TRACK_ENTRY
                            && let Some((number, description, track)) = parse_track_entry(entry)
                        {
                            descriptions.push(TrackDescription {
                                id: number,
                                ..description
                            });
                            tracks.insert(number, track);
                        }
                    });
                    out.initialization = Some(InitializationSegment {
                        duration: duration.map(|duration| duration * scale),
                        tracks: descriptions,
                    });
                },
                CUES | TAGS | CHAPTERS | ATTACHMENTS if cluster_timecode.is_some() => {
                    // A level 1 element ends a cluster of unknown size.
                    *cluster_timecode = None;
                    *cluster_remaining = None;
                },
                TIMECODE if cluster_timecode.is_some() => {
                    *cluster_timecode = Some(ebml_uint(payload) as i64);
                },
                SIMPLE_BLOCK | BLOCK_GROUP => {
                    let Some(cluster) = *cluster_timecode else {
                        return Err(ParseError);
                    };
                    if let Some(frame) = parse_block(id, payload, cluster, *timecode_scale, tracks)?
                    {
                        let track = tracks.get_mut(&frame.track).ok_or(ParseError)?;
                        if let Some(mut previous) = track.pending.take() {
                            if previous.duration == 0 {
                                let delta = frame.pts - previous.pts;
                                previous.duration = if delta > 0 {
                                    delta
                                } else {
                                    track.last_duration
                                };
                            }
                            track.last_duration = previous.duration;
                            out.frames.push(previous);
                        }
                        track.pending = Some(frame);
                    }
                },
                _ => {},
            }
            pos += header + size;
            if let Some(remaining) = cluster_remaining {
                *remaining = remaining.saturating_sub(header + size);
                if *remaining == 0 {
                    *cluster_remaining = None;
                    *cluster_timecode = None;
                }
            }
        }
        // An append ends the frames it carries, so the last one of each track gets the
        // duration its predecessor had.
        for track in tracks.values_mut() {
            if let Some(mut frame) = track.pending.take() {
                if frame.duration == 0 {
                    frame.duration = track.last_duration;
                }
                out.frames.push(frame);
            }
        }
        out.frames.sort_by_key(|frame| frame.dts);
        Ok(pos)
    }
}

fn parse_moov(
    tracks: &mut BTreeMap<u32, Mp4Track>,
    moov: &[u8],
) -> Result<InitializationSegment, ParseError> {
    let mut movie_timescale = 0;
    let mut movie_duration = 0;
    let mut descriptions = Vec::new();
    let mut parsed = BTreeMap::new();
    let mut fragment_duration = None;
    boxes(moov, |kind, payload| match kind {
        b"mvhd" => {
            let version = payload.first().copied().unwrap_or(0);
            let (scale_at, len) = if version == 1 { (20, 8) } else { (12, 4) };
            movie_timescale = be(payload, scale_at, 4).unwrap_or(0);
            movie_duration = be(payload, scale_at + 4, len).unwrap_or(0);
            if movie_duration == u32::MAX as u64 || movie_duration == u64::MAX {
                movie_duration = 0;
            }
        },
        b"trak" => {
            if let Some((id, kind, track)) = parse_trak(payload) {
                descriptions.push(TrackDescription {
                    id,
                    kind,
                    config: track.config.clone(),
                });
                parsed.insert(id, track);
            }
        },
        b"mvex" => {
            boxes(payload, |kind, payload| match kind {
                b"mehd" => {
                    let len = if payload.first() == Some(&1) { 8 } else { 4 };
                    fragment_duration = be(payload, 4, len);
                },
                b"trex" => {
                    if let Some(id) = be(payload, 4, 4) {
                        let track = parsed.entry(id as u32).or_insert_with(Mp4Track::default);
                        track.default_duration = be(payload, 12, 4).unwrap_or(0) as u32;
                        track.default_size = be(payload, 16, 4).unwrap_or(0) as u32;
                        track.default_flags = be(payload, 20, 4).unwrap_or(0) as u32;
                    }
                },
                _ => {},
            });
        },
        _ => {},
    });
    // trex may come before or after the traks it describes.
    for (id, track) in parsed {
        let entry = tracks.entry(id).or_default();
        if track.timescale != 0 {
            entry.timescale = track.timescale;
            entry.edit_offset = track.edit_offset;
            entry.config = track.config;
        }
        if track.default_duration != 0 || track.default_size != 0 || track.default_flags != 0 {
            entry.default_duration = track.default_duration;
            entry.default_size = track.default_size;
            entry.default_flags = track.default_flags;
        }
    }
    let duration = fragment_duration.unwrap_or(movie_duration);
    Ok(InitializationSegment {
        duration: (duration != 0 && movie_timescale != 0)
            .then(|| duration as f64 / movie_timescale as f64),
        tracks: descriptions,
    })
}

fn parse_trak(trak: &[u8]) -> Option<(u32, TrackKind, Mp4Track)> {
    let tkhd = child(trak, b"tkhd")?;
    let id = be(tkhd, if tkhd[0] == 1 { 20 } else { 12 }, 4)? as u32;
    let mdia = child(trak, b"mdia")?;
    let mdhd = child(mdia, b"mdhd")?;
    let timescale = be(mdhd, if mdhd[0] == 1 { 20 } else { 12 }, 4)? as u32;
    let handler = child(mdia, b"hdlr")?.get(8..12)?;
    let kind = match handler {
        b"vide" => TrackKind::Video,
        b"soun" => TrackKind::Audio,
        b"text" | b"subt" | b"sbtl" => TrackKind::Text,
        _ => return None,
    };
    let mut edit_offset = 0;
    if let Some(elst) = child(trak, b"edts").and_then(|edts| child(edts, b"elst")) {
        // Only the common case of an optional empty edit followed by one edit is honoured,
        // which is how muxers compensate for the composition delay of B-frames.
        let version = elst[0];
        let (entry_len, time_len) = if version == 1 { (20, 8) } else { (12, 4) };
        let count = be(elst, 4, 4)? as usize;
        for index in 0..count.min(2) {
            let at = 8 + index * entry_len + time_len;
            let media_time = be(elst, at, time_len)?;
            let empty = if version == 1 {
                media_time == u64::MAX
            } else {
                media_time == u32::MAX as u64
            };
            if !empty {
                edit_offset = media_time as i64;
                break;
            }
        }
    }
    let stsd = child(child(child(mdia, b"minf")?, b"stbl")?, b"stsd")?;
    let config = parse_sample_entry(stsd.get(8..)?, kind).map(Arc::new);
    Some((
        id,
        kind,
        Mp4Track {
            timescale,
            edit_offset,
            config,
            ..Default::default()
        },
    ))
}

fn parse_sample_entry(entries: &[u8], kind: TrackKind) -> Option<TrackConfig> {
    let (header, size) = box_header(entries)?;
    let fourcc = entries.get(4..8)?;
    let entry = entries.get(header..size)?;
    let mut config = TrackConfig {
        codec: Codec::H264,
        codec_private: Vec::new(),
        in_band_parameters: false,
        width: 0,
        height: 0,
        rate: 0,
        channels: 0,
    };
    let children = match kind {
        TrackKind::Video => {
            config.width = be(entry, 24, 2)? as u32;
            config.height = be(entry, 26, 2)? as u32;
            entry.get(78..)?
        },
        TrackKind::Audio => {
            config.channels = be(entry, 16, 2)? as u32;
            config.rate = (be(entry, 24, 4)? >> 16) as u32;
            entry.get(28..)?
        },
        TrackKind::Text => return None,
    };
    let (codec, private) = match fourcc {
        b"avc1" | b"avc3" => (Codec::H264, child(children, b"avcC")?.to_vec()),
        b"hvc1" | b"hev1" => (Codec::H265, child(children, b"hvcC")?.to_vec()),
        b"av01" => (Codec::Av1, child(children, b"av1C")?.to_vec()),
        b"vp09" => (Codec::Vp9, Vec::new()),
        b"mp4a" => (
            Codec::Aac,
            audio_specific_config(child(children, b"esds")?)?,
        ),
        b"Opus" => (Codec::Opus, opus_head(child(children, b"dOps")?)?),
        // Encrypted (encv, enca) and other codecs are not supported.
        _ => return None,
    };
    config.codec = codec;
    config.codec_private = private;
    config.in_band_parameters = matches!(fourcc, b"avc3" | b"hev1");
    if codec == Codec::Opus {
        config.rate = 48000;
    }
    Some(config)
}

/// Reads the size of an MPEG-4 descriptor, which uses 7 bits per byte.
fn descriptor(data: &[u8], pos: &mut usize) -> Option<(u8, usize)> {
    let tag = *data.get(*pos)?;
    *pos += 1;
    let mut len = 0;
    for _ in 0..4 {
        let byte = *data.get(*pos)?;
        *pos += 1;
        len = (len << 7) | (byte & 0x7f) as usize;
        if byte & 0x80 == 0 {
            break;
        }
    }
    Some((tag, len))
}

fn audio_specific_config(esds: &[u8]) -> Option<Vec<u8>> {
    let mut pos = 4;
    let (tag, _) = descriptor(esds, &mut pos)?;
    if tag != 3 {
        return None;
    }
    let flags = *esds.get(pos + 2)?;
    pos += 3;
    if flags & 0x80 != 0 {
        pos += 2;
    }
    if flags & 0x40 != 0 {
        pos += 1 + *esds.get(pos)? as usize;
    }
    if flags & 0x20 != 0 {
        pos += 2;
    }
    let (tag, _) = descriptor(esds, &mut pos)?;
    // Only AAC (object type 0x40) is supported.
    if tag != 4 || *esds.get(pos)? != 0x40 {
        return None;
    }
    pos += 13;
    let (tag, len) = descriptor(esds, &mut pos)?;
    (tag == 5).then(|| esds.get(pos..pos + len).map(<[u8]>::to_vec))?
}

/// Converts an ISO BMFF dOps box into the OpusHead an Opus decoder expects.
fn opus_head(dops: &[u8]) -> Option<Vec<u8>> {
    let mut head = b"OpusHead".to_vec();
    head.push(1);
    head.push(*dops.get(1)?);
    head.extend_from_slice(&(be(dops, 2, 2)? as u16).to_le_bytes());
    head.extend_from_slice(&(be(dops, 4, 4)? as u32).to_le_bytes());
    head.extend_from_slice(&(be(dops, 8, 2)? as u16).to_le_bytes());
    head.extend_from_slice(dops.get(10..)?);
    Some(head)
}

/// Lists the samples of a movie fragment as (offset from the moof, size, frame without
/// data).
/// `segment_len` is the size of the moof and its mdat: no sample may end past it.
fn parse_moof(
    tracks: &BTreeMap<u32, Mp4Track>,
    moof: &[u8],
    segment_len: usize,
    samples: &mut Vec<(usize, usize, CodedFrame)>,
) -> Result<(), ParseError> {
    let mut result = Ok(());
    boxes(moof, |kind, traf| {
        if kind == b"traf" && result.is_ok() {
            result = parse_traf(tracks, traf, segment_len, samples);
        }
    });
    result
}

fn parse_traf(
    tracks: &BTreeMap<u32, Mp4Track>,
    traf: &[u8],
    segment_len: usize,
    samples: &mut Vec<(usize, usize, CodedFrame)>,
) -> Result<(), ParseError> {
    let tfhd = child(traf, b"tfhd").ok_or(ParseError)?;
    let flags = be(tfhd, 0, 4).ok_or(ParseError)? as u32 & 0xff_ffff;
    let id = be(tfhd, 4, 4).ok_or(ParseError)? as u32;
    let track = tracks.get(&id).ok_or(ParseError)?;
    let config = track.config.clone().ok_or(ParseError)?;
    let mut pos = 8;
    let mut field = |present: bool, len: usize| -> Option<u64> {
        if !present {
            return None;
        }
        let value = be(tfhd, pos, len);
        pos += len;
        value
    };
    // Offsets are taken relative to the moof, as the byte stream format requires.
    let _base_data_offset = field(flags & 0x1 != 0, 8);
    let _description_index = field(flags & 0x2 != 0, 4);
    let default_duration = field(flags & 0x8 != 0, 4).map_or(track.default_duration, |v| v as u32);
    let default_size = field(flags & 0x10 != 0, 4).map_or(track.default_size, |v| v as u32);
    let default_flags = field(flags & 0x20 != 0, 4).map_or(track.default_flags, |v| v as u32);

    let mut decode_time = match child(traf, b"tfdt") {
        Some(tfdt) if tfdt[0] == 1 => be(tfdt, 4, 8).ok_or(ParseError)? as i64,
        Some(tfdt) => be(tfdt, 4, 4).ok_or(ParseError)? as i64,
        None => 0,
    };
    let timescale = track.timescale.max(1) as i128;
    let to_ns = |t: i64| ((t - track.edit_offset) as i128 * 1_000_000_000 / timescale) as i64;
    let mut data_pos = 0usize;
    let mut result = Ok(());
    boxes(traf, |kind, trun| {
        if kind != b"trun" || result.is_err() {
            return;
        }
        let mut parse = || -> Option<()> {
            let version = trun[0];
            let flags = be(trun, 0, 4)? as u32 & 0xff_ffff;
            let count = be(trun, 4, 4)? as usize;
            // A segment cannot hold more samples than bytes; without this bound a 4-byte
            // sample count makes a tiny append allocate gigabytes of frames.
            if samples.len().saturating_add(count) > segment_len {
                return None;
            }
            let mut pos = 8;
            if flags & 0x1 != 0 {
                data_pos = be(trun, pos, 4)? as i32 as usize;
                pos += 4;
            }
            let first_flags = if flags & 0x4 != 0 {
                pos += 4;
                Some(be(trun, pos - 4, 4)? as u32)
            } else {
                None
            };
            for index in 0..count {
                let mut read = |present: bool| -> Option<Option<u32>> {
                    if !present {
                        return Some(None);
                    }
                    pos += 4;
                    Some(Some(be(trun, pos - 4, 4)? as u32))
                };
                let duration = read(flags & 0x100 != 0)?.unwrap_or(default_duration);
                let size = read(flags & 0x200 != 0)?.unwrap_or(default_size) as usize;
                let sample_flags = read(flags & 0x400 != 0)?;
                let offset = read(flags & 0x800 != 0)?.map_or(0, |offset| {
                    if version == 0 && offset < 0x8000_0000 {
                        offset as i64
                    } else {
                        offset as i32 as i64
                    }
                });
                let sample_flags = match (index, first_flags) {
                    (0, Some(first)) => first,
                    _ => sample_flags.unwrap_or(default_flags),
                };
                let sample_offset = data_pos;
                data_pos = data_pos
                    .checked_add(size)
                    .filter(|end| *end <= segment_len)?;
                let keyframe = config.codec == Codec::Aac
                    || config.codec == Codec::Opus
                    || sample_flags & 0x1_0000 == 0;
                let dts = to_ns(decode_time);
                samples.push((
                    sample_offset,
                    size,
                    CodedFrame {
                        track: id,
                        pts: to_ns(decode_time + offset),
                        dts,
                        duration: to_ns(decode_time + duration as i64) - dts,
                        keyframe,
                        data: Arc::new(Vec::new()),
                        config: config.clone(),
                    },
                ));
                decode_time += duration as i64;
            }
            Some(())
        };
        if parse().is_none() {
            result = Err(ParseError);
        }
    });
    result
}

const EBML_HEADER: u64 = 0x1a45_dfa3;
const SEGMENT: u64 = 0x1853_8067;
const INFO: u64 = 0x1549_a966;
const TIMECODE_SCALE: u64 = 0x2a_d7b1;
const DURATION: u64 = 0x4489;
const TRACKS: u64 = 0x1654_ae6b;
const TRACK_ENTRY: u64 = 0xae;
const TRACK_NUMBER: u64 = 0xd7;
const TRACK_TYPE: u64 = 0x83;
const CODEC_ID: u64 = 0x86;
const CODEC_PRIVATE: u64 = 0x63a2;
const DEFAULT_DURATION: u64 = 0x23_e383;
const VIDEO: u64 = 0xe0;
const PIXEL_WIDTH: u64 = 0xb0;
const PIXEL_HEIGHT: u64 = 0xba;
const AUDIO: u64 = 0xe1;
const SAMPLING_FREQUENCY: u64 = 0xb5;
const CHANNELS: u64 = 0x9f;
const CONTENT_ENCODINGS: u64 = 0x6d80;
const CLUSTER: u64 = 0x1f43_b675;
const TIMECODE: u64 = 0xe7;
const SIMPLE_BLOCK: u64 = 0xa3;
const BLOCK_GROUP: u64 = 0xa0;
const BLOCK: u64 = 0xa1;
const BLOCK_DURATION: u64 = 0x9b;
const REFERENCE_BLOCK: u64 = 0xfb;
const CUES: u64 = 0x1c53_bb6b;
const TAGS: u64 = 0x1254_c367;
const CHAPTERS: u64 = 0x1043_a770;
const ATTACHMENTS: u64 = 0x1941_a469;

/// Reads a variable length integer, returning its value and length.
fn vint(data: &[u8], keep_marker: bool) -> Option<(u64, usize)> {
    let first = *data.first()?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || data.len() < len {
        return None;
    }
    let mut value = if keep_marker {
        first as u64
    } else {
        (first as u64) & (0xff >> len)
    };
    for byte in &data[1..len] {
        value = (value << 8) | *byte as u64;
    }
    Some((value, len))
}

/// Returns the id, header length and payload size (`None` when unknown) of an element.
fn ebml_element(data: &[u8]) -> Option<(u64, usize, Option<usize>)> {
    let (id, id_len) = vint(data, true)?;
    let (size, size_len) = vint(&data[id_len..], false)?;
    let unknown = size == (1u64 << (7 * size_len)) - 1;
    Some((id, id_len + size_len, (!unknown).then_some(size as usize)))
}

fn for_each_ebml<'a>(data: &'a [u8], mut visitor: impl FnMut(u64, &'a [u8])) {
    let mut pos = 0;
    while let Some((id, header, Some(size))) = ebml_element(&data[pos..]) {
        let Some(payload) = data.get(pos + header..pos + header + size) else {
            return;
        };
        visitor(id, payload);
        pos += header + size;
    }
}

fn ebml_uint(data: &[u8]) -> u64 {
    be(data, 0, data.len().min(8)).unwrap_or(0)
}

fn ebml_float(data: &[u8]) -> Option<f64> {
    match data.len() {
        4 => Some(f32::from_bits(be(data, 0, 4)? as u32) as f64),
        8 => Some(f64::from_bits(be(data, 0, 8)?)),
        _ => None,
    }
}

fn parse_track_entry(entry: &[u8]) -> Option<(u32, TrackDescription, WebMTrack)> {
    let mut number = 0;
    let mut track_type = 0;
    let mut codec_id = Vec::new();
    let mut private = Vec::new();
    let mut default_duration = 0;
    let mut encrypted = false;
    let mut config = TrackConfig {
        codec: Codec::Vp9,
        codec_private: Vec::new(),
        in_band_parameters: false,
        width: 0,
        height: 0,
        rate: 0,
        channels: 1,
    };
    for_each_ebml(entry, |id, value| match id {
        TRACK_NUMBER => number = ebml_uint(value) as u32,
        TRACK_TYPE => track_type = ebml_uint(value),
        CODEC_ID => codec_id = value.to_vec(),
        CODEC_PRIVATE => private = value.to_vec(),
        DEFAULT_DURATION => default_duration = ebml_uint(value) as i64,
        CONTENT_ENCODINGS => encrypted = true,
        VIDEO => for_each_ebml(value, |id, value| match id {
            PIXEL_WIDTH => config.width = ebml_uint(value) as u32,
            PIXEL_HEIGHT => config.height = ebml_uint(value) as u32,
            _ => {},
        }),
        AUDIO => for_each_ebml(value, |id, value| match id {
            SAMPLING_FREQUENCY => config.rate = ebml_float(value).unwrap_or(0.) as u32,
            CHANNELS => config.channels = ebml_uint(value) as u32,
            _ => {},
        }),
        _ => {},
    });
    let kind = match track_type {
        1 => TrackKind::Video,
        2 => TrackKind::Audio,
        17 => TrackKind::Text,
        _ => return None,
    };
    let codec = match codec_id.as_slice() {
        b"V_VP8" => Some(Codec::Vp8),
        b"V_VP9" => Some(Codec::Vp9),
        b"V_AV1" => Some(Codec::Av1),
        b"A_OPUS" => Some(Codec::Opus),
        _ => None,
    };
    let config = codec.filter(|_| !encrypted).map(|codec| {
        config.codec = codec;
        config.codec_private = private;
        Arc::new(config)
    });
    Some((
        number,
        TrackDescription {
            id: number,
            kind,
            config: config.clone(),
        },
        WebMTrack {
            default_duration,
            config,
            pending: None,
            last_duration: default_duration,
        },
    ))
}

fn parse_block(
    id: u64,
    payload: &[u8],
    cluster: i64,
    timecode_scale: i64,
    tracks: &BTreeMap<u32, WebMTrack>,
) -> Result<Option<CodedFrame>, ParseError> {
    let (block, mut keyframe, mut duration) = if id == SIMPLE_BLOCK {
        let flags = *payload
            .get(vint(payload, false).ok_or(ParseError)?.1 + 2)
            .ok_or(ParseError)?;
        (payload, flags & 0x80 != 0, None)
    } else {
        let mut block = None;
        let mut keyframe = true;
        let mut duration = None;
        for_each_ebml(payload, |id, value| match id {
            BLOCK => block = Some(value),
            REFERENCE_BLOCK => keyframe = false,
            BLOCK_DURATION => duration = Some(ebml_uint(value) as i64),
            _ => {},
        });
        (block.ok_or(ParseError)?, keyframe, duration)
    };
    let (number, len) = vint(block, false).ok_or(ParseError)?;
    let relative = be(block, len, 2).ok_or(ParseError)? as u16 as i16 as i64;
    let flags = *block.get(len + 2).ok_or(ParseError)?;
    // ponytail: laced blocks are skipped; no MSE stream seen in practice uses lacing.
    if flags & 0x06 != 0 {
        return Ok(None);
    }
    let Some(track) = tracks.get(&(number as u32)) else {
        return Ok(None);
    };
    let Some(config) = track.config.clone() else {
        return Ok(None);
    };
    if config.codec == Codec::Opus {
        keyframe = true;
    }
    let pts = (cluster + relative) * timecode_scale;
    duration = duration
        .map(|duration| duration * timecode_scale)
        .or((track.default_duration > 0).then_some(track.default_duration));
    Ok(Some(CodedFrame {
        track: number as u32,
        pts,
        dts: pts,
        duration: duration.unwrap_or(0),
        keyframe,
        data: Arc::new(block[len + 3..].to_vec()),
        config,
    }))
}

/// A track buffer: the coded frames of one track, keyed by decode timestamp.
pub struct TrackBuffer {
    pub kind: TrackKind,
    frames: BTreeMap<i64, CodedFrame>,
    bytes: usize,
    longest_duration: i64,
    /// <https://w3c.github.io/media-source/#last-decode-timestamp>
    last_dts: Option<i64>,
    /// <https://w3c.github.io/media-source/#last-frame-duration>
    last_duration: i64,
    /// <https://w3c.github.io/media-source/#highest-end-timestamp>
    highest_end: Option<i64>,
    /// <https://w3c.github.io/media-source/#need-random-access-point-flag>
    need_random_access_point: bool,
    /// Playback: the decode timestamp after the last frame handed to the backend.
    next_dts: Option<i64>,
    /// Playback: the presentation time a seek asked for, until a keyframe for it exists.
    seek_target: Option<i64>,
    /// Playback: the decode timestamp and bytes of the last frame handed to the backend.
    last_handed: Option<(i64, Arc<Vec<u8>>)>,
    ranges: Option<Vec<Range<f64>>>,
}

impl TrackBuffer {
    fn new(kind: TrackKind) -> TrackBuffer {
        TrackBuffer {
            kind,
            frames: BTreeMap::new(),
            bytes: 0,
            longest_duration: 0,
            last_dts: None,
            last_duration: 0,
            highest_end: None,
            need_random_access_point: true,
            next_dts: None,
            seek_target: None,
            last_handed: None,
            ranges: None,
        }
    }

    /// Removes the frames presented within `[start, end)` and the frames that depend on
    /// them, up to the next random access point. Returns whether the last appended frame
    /// was among them.
    fn remove(&mut self, start: i64, end: i64) -> bool {
        // B-frames are presented at most a few seconds after they are decoded.
        let from = start.saturating_sub(10 * 1_000_000_000);
        let doomed: Vec<i64> = self
            .frames
            .range(from..)
            .filter(|(_, frame)| frame.pts >= start && frame.pts < end)
            .map(|(dts, _)| *dts)
            .collect();
        let Some(&first) = doomed.first() else {
            return false;
        };
        // Everything decoded after the first removed frame depends on it until the next
        // random access point.
        let dependents: Vec<i64> = self
            .frames
            .range(first + 1..)
            .take_while(|(_, frame)| !frame.keyframe)
            .map(|(dts, _)| *dts)
            .collect();
        let mut removed_last = false;
        for dts in doomed.into_iter().chain(dependents) {
            if let Some(frame) = self.frames.remove(&dts) {
                self.bytes -= frame.data.len();
                removed_last |= self.last_dts == Some(dts);
            }
        }
        self.ranges = None;
        removed_last
    }

    fn insert(&mut self, frame: CodedFrame) {
        self.bytes += frame.data.len();
        self.longest_duration = self.longest_duration.max(frame.duration);
        if let Some(old) = self.frames.insert(frame.dts, frame) {
            self.bytes -= old.data.len();
        }
        self.ranges = None;
    }

    /// The presentation intervals the frames cover, merging gaps shorter than the longest
    /// frame.
    pub fn buffered(&mut self) -> Vec<Range<f64>> {
        if let Some(ranges) = &self.ranges {
            return ranges.clone();
        }
        let mut intervals: Vec<(i64, i64)> = self
            .frames
            .values()
            .map(|frame| (frame.pts, frame.end()))
            .collect();
        intervals.sort_unstable();
        let mut merged: Vec<(i64, i64)> = Vec::new();
        for (start, end) in intervals {
            match merged.last_mut() {
                Some(last) if start <= last.1 + self.longest_duration => last.1 = last.1.max(end),
                _ => merged.push((start, end)),
            }
        }
        let ranges: Vec<Range<f64>> = merged
            .into_iter()
            .map(|(start, end)| start as f64 / NS..end as f64 / NS)
            .collect();
        self.ranges = Some(ranges.clone());
        ranges
    }

    pub fn size(&self) -> usize {
        self.bytes
    }

    /// The keyframe playback should start from to present `target`, if the frames around
    /// it have been appended.
    fn start_for(&mut self, target: i64) -> Option<i64> {
        let ranges = self.buffered();
        let tolerance = self.longest_duration.max(100_000_000) as f64 / NS;
        let t = target as f64 / NS;
        let range = ranges
            .iter()
            .find(|range| range.start - tolerance <= t && t < range.end)?;
        let range_start = (range.start * NS) as i64;
        let mut start = None;
        for (dts, frame) in &self.frames {
            if !frame.keyframe || frame.pts < range_start {
                continue;
            }
            if frame.pts <= target.max(range_start) || start.is_none() {
                start = Some(*dts);
            }
            if frame.pts > target {
                break;
            }
        }
        start
    }
}

/// Eviction thresholds, as in Gecko's `media.mediasource.eviction_threshold.*` but lower
/// to keep the footprint of a playing tab down.
pub const VIDEO_EVICTION_THRESHOLD: usize = 100 * 1024 * 1024;
pub const AUDIO_EVICTION_THRESHOLD: usize = 20 * 1024 * 1024;

pub type Listener = Arc<dyn Fn() + Send + Sync>;

/// The track buffers of every source buffer of a media source, shared between the script
/// thread that appends to them and the media backend that plays them.
#[derive(Default)]
pub struct MediaSourceStore {
    pub tracks: Vec<TrackBuffer>,
    /// The media source reached the `"ended"` ready state.
    pub ended: bool,
    listener: Option<Listener>,
}

impl MediaSourceStore {
    pub fn new_shared() -> Arc<Mutex<MediaSourceStore>> {
        Arc::new(Mutex::new(MediaSourceStore::default()))
    }

    pub fn add_track(&mut self, kind: TrackKind) -> usize {
        self.tracks.push(TrackBuffer::new(kind));
        self.tracks.len() - 1
    }

    pub fn set_listener(&mut self, listener: Option<Listener>) {
        self.listener = listener;
    }

    /// Tells the backend that frames, removals or the end of the stream are waiting.
    pub fn notify(store: &Mutex<MediaSourceStore>) {
        let listener = store.lock().unwrap().listener.clone();
        if let Some(listener) = listener {
            listener();
        }
    }

    /// <https://w3c.github.io/media-source/#sourcebuffer-coded-frame-processing>, for
    /// the `"segments"` append mode. Returns the highest presentation timestamp added.
    pub fn process_frames(
        &mut self,
        track: usize,
        frames: Vec<CodedFrame>,
        timestamp_offset: f64,
        append_window: Range<f64>,
    ) -> Option<f64> {
        let buffer = &mut self.tracks[track];
        let offset = (timestamp_offset * NS) as i64;
        let window_start = (append_window.start * NS) as i64;
        let window_end = if append_window.end.is_finite() {
            (append_window.end * NS) as i64
        } else {
            i64::MAX
        };
        let mut highest = None;
        for mut frame in frames {
            // Step 1.4. Apply the timestamp offset.
            frame.pts += offset;
            frame.dts += offset;
            // Step 1.6. A decode timestamp that jumps backwards or too far forwards is a
            // discontinuity.
            if let Some(last) = buffer.last_dts
                && (frame.dts < last || frame.dts - last > 2 * buffer.last_duration)
            {
                buffer.last_dts = None;
                buffer.last_duration = 0;
                buffer.highest_end = None;
                buffer.need_random_access_point = true;
            }
            // Steps 1.8-1.9. Drop frames outside of the append window.
            if frame.pts < window_start || frame.end() > window_end {
                buffer.need_random_access_point = true;
                continue;
            }
            // Step 1.11. Drop frames until a random access point.
            if buffer.need_random_access_point {
                if !frame.keyframe {
                    continue;
                }
                buffer.need_random_access_point = false;
            }
            // Step 1.14. Remove the existing frames this one overlaps.
            match buffer.highest_end {
                None => {
                    buffer.remove(frame.pts, frame.end());
                },
                Some(highest_end) if highest_end <= frame.pts => {
                    buffer.remove(highest_end, frame.end());
                },
                Some(_) => {},
            }
            buffer.last_dts = Some(frame.dts);
            buffer.last_duration = frame.duration;
            buffer.highest_end = Some(buffer.highest_end.unwrap_or(i64::MIN).max(frame.end()));
            highest = Some(highest.unwrap_or(i64::MIN).max(frame.pts));
            buffer.insert(frame);
        }
        highest.map(|pts| pts as f64 / NS)
    }

    /// <https://w3c.github.io/media-source/#sourcebuffer-reset-parser-state>, step 2.
    pub fn reset_track(&mut self, track: usize) {
        let buffer = &mut self.tracks[track];
        buffer.last_dts = None;
        buffer.last_duration = 0;
        buffer.highest_end = None;
        buffer.need_random_access_point = true;
    }

    /// <https://w3c.github.io/media-source/#dfn-coded-frame-removal>, steps 3.1-3.3 for
    /// one track. Returns whether the last appended frame was removed: then step 3.2.1
    /// resets the append state of every track buffer of the source buffer (`reset_track`).
    /// Removing older data, as live players do while they append, leaves it alone: the
    /// next frames of the group being appended do not wait for a random access point.
    pub fn remove(&mut self, track: usize, start: f64, end: f64) -> bool {
        let end = if end.is_finite() {
            (end * NS) as i64
        } else {
            i64::MAX
        };
        self.tracks[track].remove((start * NS) as i64, end)
    }

    pub fn buffered(&mut self, track: usize) -> Vec<Range<f64>> {
        self.tracks[track].buffered()
    }

    /// <https://w3c.github.io/media-source/#dfn-coded-frame-eviction>: frees room for
    /// `incoming` bytes in the given tracks, first by removing what was played before
    /// `current_time`, then what lies farthest ahead of it. Returns whether the buffer
    /// has room.
    pub fn evict(&mut self, tracks: &[usize], current_time: f64, incoming: usize) -> bool {
        let now = (current_time * NS) as i64;
        let mut fits = true;
        let mut reset = false;
        for &track in tracks {
            let buffer = &mut self.tracks[track];
            let threshold = match buffer.kind {
                TrackKind::Video => VIDEO_EVICTION_THRESHOLD,
                _ => AUDIO_EVICTION_THRESHOLD,
            };
            if buffer.bytes + incoming <= threshold {
                continue;
            }
            // Played frames, up to the keyframe that starts the group of pictures being
            // presented now.
            let keep_from = buffer
                .frames
                .values()
                .filter(|frame| frame.keyframe && frame.pts <= now)
                .map(|frame| frame.pts)
                .next_back();
            if let Some(keep_from) = keep_from {
                reset |= buffer.remove(i64::MIN, keep_from);
            }
            // Then frames from the tail, past the next keyframe after the current time.
            if buffer.bytes + incoming > threshold {
                let mut tail_start = None;
                let mut freed = 0;
                let need = buffer.bytes + incoming - threshold;
                for frame in buffer.frames.values().rev() {
                    if frame.pts <= now + 10 * 1_000_000_000 {
                        break;
                    }
                    freed += frame.data.len();
                    if frame.keyframe {
                        tail_start = Some(frame.pts);
                        if freed >= need {
                            break;
                        }
                    }
                }
                if let Some(start) = tail_start {
                    reset |= buffer.remove(start, i64::MAX);
                }
            }
            fits &= buffer.bytes + incoming <= threshold;
        }
        if reset {
            for &track in tracks {
                self.reset_track(track);
            }
        }
        fits
    }

    /// Playback: restart every track from the keyframe before `time` (in nanoseconds).
    pub fn seek_track(&mut self, track: usize, time: i64) {
        let buffer = &mut self.tracks[track];
        buffer.seek_target = Some(time);
        buffer.next_dts = None;
        buffer.last_handed = None;
    }

    /// Playback: the next frame of `track` in decode order, if it has been appended.
    pub fn next_frame(&mut self, track: usize) -> Option<CodedFrame> {
        let buffer = &mut self.tracks[track];
        // Nothing handed out and no seek: start where the media starts, which can be hours
        // from 0 (live streams), but not before 0 (audio priming frames).
        if buffer.next_dts.is_none() && buffer.seek_target.is_none() {
            let start = buffer.buffered().first()?.start.max(0.);
            buffer.seek_target = Some((start * NS) as i64);
        }
        if let Some(target) = buffer.seek_target {
            buffer.next_dts = Some(buffer.start_for(target)?);
            buffer.seek_target = None;
        }
        // An append or removal that replaced the last frame handed out (a quality switch
        // that overlaps what is already queued) breaks the chain of frames the decoder
        // depends on: continue from the next keyframe, as Gecko's MediaFormatReader does.
        let broken = buffer.last_handed.as_ref().is_some_and(|(dts, data)| {
            buffer
                .frames
                .get(dts)
                .is_none_or(|frame| !Arc::ptr_eq(&frame.data, data))
        });
        let frame = match buffer.next_dts {
            Some(next) => buffer
                .frames
                .range(next..)
                .map(|(_, frame)| frame)
                .find(|frame| frame.keyframe || !broken),
            None => buffer.frames.values().find(|frame| frame.keyframe),
        }
        .cloned()?;
        buffer.next_dts = Some(frame.dts + 1);
        buffer.last_handed = Some((frame.dts, frame.data.clone()));
        Some(frame)
    }

    /// Playback: hand the frame at `dts` out again, after the backend failed to take it.
    pub fn unread(&mut self, track: usize, dts: i64) {
        let buffer = &mut self.tracks[track];
        if buffer.seek_target.is_none() {
            buffer.next_dts = Some(dts);
        }
    }

    /// Playback: whether every appended frame of `track` was handed out and no more will
    /// come.
    pub fn track_drained(&self, track: usize) -> bool {
        let buffer = &self.tracks[track];
        self.ended
            && buffer.seek_target.is_none()
            && buffer
                .frames
                .keys()
                .next_back()
                .is_none_or(|last| buffer.next_dts.is_some_and(|next| next > *last))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mp4_box(kind: &[u8], payload: &[u8]) -> Vec<u8> {
        let mut data = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
        data.extend_from_slice(kind);
        data.extend_from_slice(payload);
        data
    }

    fn full(version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
        let mut data = ((version as u32) << 24 | flags).to_be_bytes().to_vec();
        data.extend_from_slice(payload);
        data
    }

    fn init_segment() -> Vec<u8> {
        let mut tkhd = vec![0; 8];
        tkhd.extend_from_slice(&1u32.to_be_bytes());
        tkhd.resize(80, 0);
        let mut mdhd = vec![0; 8];
        mdhd.extend_from_slice(&1000u32.to_be_bytes());
        mdhd.resize(20, 0);
        let mut hdlr = vec![0; 4];
        hdlr.extend_from_slice(b"vide");
        hdlr.resize(20, 0);
        let mut entry = vec![0; 24];
        entry.extend_from_slice(&640u16.to_be_bytes());
        entry.extend_from_slice(&360u16.to_be_bytes());
        entry.resize(78, 0);
        entry.extend(mp4_box(b"avcC", &[1, 0x64, 0, 0x1f]));
        let mut stsd = 1u32.to_be_bytes().to_vec();
        stsd.extend(mp4_box(b"avc1", &entry));
        let stbl = mp4_box(b"stbl", &mp4_box(b"stsd", &full(0, 0, &stsd)));
        let minf = mp4_box(b"minf", &stbl);
        let mut mdia = mp4_box(b"mdhd", &full(0, 0, &mdhd));
        mdia.extend(mp4_box(b"hdlr", &full(0, 0, &hdlr)));
        mdia.extend(minf);
        let mut trak = mp4_box(b"tkhd", &full(0, 0, &tkhd));
        trak.extend(mp4_box(b"mdia", &mdia));
        let mut trex = 1u32.to_be_bytes().to_vec();
        trex.extend_from_slice(&[0, 0, 0, 1, 0, 0, 0, 40, 0, 0, 0, 0, 0, 1, 0, 0]);
        let mut moov = mp4_box(b"trak", &trak);
        moov.extend(mp4_box(b"mvex", &mp4_box(b"trex", &full(0, 0, &trex))));
        let mut data = mp4_box(b"ftyp", b"iso6");
        data.extend(mp4_box(b"moov", &moov));
        data
    }

    /// A segment of `count` 40 ms samples of 3 bytes, the first one a keyframe.
    fn media_segment(base: u32, count: u32) -> Vec<u8> {
        let tfhd = full(0, 0x2_0000, &1u32.to_be_bytes());
        let tfdt = full(0, 0, &base.to_be_bytes());
        let build = |offset: u32| {
            let mut trun = count.to_be_bytes().to_vec();
            trun.extend_from_slice(&offset.to_be_bytes());
            trun.extend_from_slice(&0u32.to_be_bytes());
            for _ in 0..count {
                trun.extend_from_slice(&3u32.to_be_bytes());
            }
            let mut traf = mp4_box(b"tfhd", &tfhd);
            traf.extend(mp4_box(b"tfdt", &full(0, 0, &tfdt[4..])));
            traf.extend(mp4_box(b"trun", &full(0, 0x205, &trun)));
            mp4_box(b"moof", &mp4_box(b"traf", &traf))
        };
        let size = build(0).len() as u32;
        let mut data = build(size + 8);
        data.extend(mp4_box(b"mdat", &vec![7; 3 * count as usize]));
        data
    }

    #[test]
    fn isobmff_init_and_media_segments() {
        let mut demuxer = Demuxer::new(ByteStreamFormat::IsoBmff);
        let parsed = demuxer.parse(&init_segment()).unwrap();
        let init = parsed.initialization.unwrap();
        assert_eq!(init.tracks.len(), 1);
        let config = init.tracks[0].config.clone().unwrap();
        assert_eq!(
            (config.codec, config.width, config.height),
            (Codec::H264, 640, 360)
        );

        // Split the segment across appends: samples come out as their bytes arrive.
        let segment = media_segment(1000, 5);
        assert!(demuxer.parse(&segment[..20]).unwrap().frames.is_empty());
        assert!(demuxer.is_parsing_segment());
        let mut frames = demuxer
            .parse(&segment[20..segment.len() - 4])
            .unwrap()
            .frames;
        assert_eq!(frames.len(), 3);
        frames.extend(demuxer.parse(&segment[segment.len() - 4..]).unwrap().frames);
        assert!(!demuxer.is_parsing_segment());
        assert_eq!(frames.len(), 5);
        assert!(frames[0].keyframe && !frames[1].keyframe);
        assert_eq!(frames[1].pts, 1_040_000_000);
        assert_eq!(*frames[4].data, vec![7; 3]);

        let mut store = MediaSourceStore::default();
        let track = store.add_track(TrackKind::Video);
        store.process_frames(track, frames, 0., 0.0..f64::INFINITY);
        assert_eq!(store.buffered(track), vec![1.0..1.2]);

        // Appending over the same interval replaces the frames.
        let frames = demuxer.parse(&media_segment(1000, 5)).unwrap().frames;
        store.reset_track(track);
        store.process_frames(track, frames, 0., 0.0..f64::INFINITY);
        assert_eq!(store.tracks[track].frames.len(), 5);

        // Two segments in one append.
        let mut two = media_segment(2000, 5);
        two.extend(media_segment(2200, 5));
        assert_eq!(demuxer.parse(&two).unwrap().frames.len(), 10);
        assert!(!demuxer.is_parsing_segment());

        // A timestamp offset and an append window.
        let frames = demuxer.parse(&media_segment(0, 5)).unwrap().frames;
        store.reset_track(track);
        store.process_frames(track, frames, 5., 0.0..5.1);
        assert_eq!(store.buffered(track), vec![1.0..1.2, 5.0..5.08]);

        // Removal drops the frames that depend on the removed ones.
        store.remove(track, 1.0, 1.05);
        assert_eq!(store.buffered(track), vec![5.0..5.08]);

        // Playback starts from the keyframe before the seek target.
        store.seek_track(track, 5_050_000_000);
        assert_eq!(store.next_frame(track).unwrap().pts, 5_000_000_000);
        assert_eq!(store.next_frame(track).unwrap().pts, 5_040_000_000);
        assert!(store.next_frame(track).is_none());
        assert!(!store.track_drained(track));
        store.ended = true;
        assert!(store.track_drained(track));
    }

    #[test]
    fn webm_init_and_clusters() {
        fn element(id: &[u8], payload: &[u8]) -> Vec<u8> {
            let mut data = id.to_vec();
            data.push(0x80 | payload.len() as u8);
            data.extend_from_slice(payload);
            data
        }
        let mut entry = element(&[0xd7], &[1]);
        entry.extend(element(&[0x83], &[1]));
        entry.extend(element(&[0x86], b"V_VP9"));
        entry.extend(element(&[0xe0], &element(&[0xb0], &[0x40])));
        let mut stream = element(&[0x1a, 0x45, 0xdf, 0xa3], &[]);
        // A segment of unknown size.
        stream.extend_from_slice(&[
            0x18, 0x53, 0x80, 0x67, 0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        ]);
        stream.extend(element(
            &[0x16, 0x54, 0xae, 0x6b],
            &element(&[0xae], &entry),
        ));
        let mut cluster = element(&[0xe7], &[100]);
        for (time, flags) in [(0u8, 0x80u8), (33, 0), (66, 0)] {
            cluster.extend(element(&[0xa3], &[0x81, 0, time, flags, 9, 9]));
        }
        let cluster = element(&[0x1f, 0x43, 0xb6, 0x75], &cluster);

        let mut demuxer = Demuxer::new(ByteStreamFormat::WebM);
        let parsed = demuxer.parse(&stream).unwrap();
        let init = parsed.initialization.unwrap();
        assert_eq!(init.tracks[0].config.as_ref().unwrap().width, 64);
        let frames = demuxer.parse(&cluster).unwrap().frames;
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].pts, 100_000_000);
        assert!(frames[0].keyframe && !frames[2].keyframe);
        assert_eq!(frames[0].duration, 33_000_000);
        assert_eq!(frames[2].duration, 33_000_000);
        assert_eq!(*frames[1].data, vec![9, 9]);
    }

    #[test]
    fn replaced_frames_resume_at_a_keyframe() {
        let frames = |config: &Arc<TrackConfig>, from: i64, byte: u8| {
            (from..40)
                .map(|i| CodedFrame {
                    track: 1,
                    pts: i * 10_000_000,
                    dts: i * 10_000_000,
                    duration: 10_000_000,
                    keyframe: i % 10 == 0,
                    data: Arc::new(vec![byte]),
                    config: config.clone(),
                })
                .collect::<Vec<_>>()
        };
        let config = |width| {
            Arc::new(TrackConfig {
                codec: Codec::Av1,
                codec_private: vec![],
                in_band_parameters: false,
                width,
                height: 0,
                rate: 0,
                channels: 0,
            })
        };
        let mut store = MediaSourceStore::default();
        let track = store.add_track(TrackKind::Video);
        store.process_frames(track, frames(&config(1080), 0, 1), 0., 0.0..f64::INFINITY);
        for _ in 0..15 {
            store.next_frame(track).unwrap();
        }
        // Another quality from the keyframe at 0.1 s replaces what follows frame 14.
        store.reset_track(track);
        store.process_frames(track, frames(&config(720), 10, 2), 0., 0.0..f64::INFINITY);
        let next = store.next_frame(track).unwrap();
        assert_eq!(
            (next.pts, next.keyframe, next.config.width),
            (200_000_000, true, 720)
        );
        assert_eq!(store.next_frame(track).unwrap().pts, 210_000_000);
    }

    /// Live players append a group of pictures in pieces and remove old data in between
    /// (mpegts.js on live.bilibili.com). Only removing the last appended frame makes the
    /// next append wait for a keyframe (coded frame removal, step 3.2.1).
    #[test]
    fn removing_old_data_keeps_the_group_being_appended() {
        let config = Arc::new(TrackConfig {
            codec: Codec::H264,
            codec_private: vec![],
            in_band_parameters: false,
            width: 0,
            height: 0,
            rate: 0,
            channels: 0,
        });
        let frames = |range: std::ops::Range<i64>| {
            range
                .map(|i| CodedFrame {
                    track: 1,
                    pts: i * 10_000_000,
                    dts: i * 10_000_000,
                    duration: 10_000_000,
                    keyframe: i % 100 == 0,
                    data: Arc::new(vec![0]),
                    config: config.clone(),
                })
                .collect::<Vec<_>>()
        };
        let mut store = MediaSourceStore::default();
        let track = store.add_track(TrackKind::Video);
        let window = 0.0..f64::INFINITY;
        store.process_frames(track, frames(0..150), 0., window.clone());
        assert!(!store.remove(track, 0., 1.));
        store.process_frames(track, frames(150..160), 0., window.clone());
        assert_eq!(store.buffered(track), vec![1.0..1.6]);

        // Removing the tail takes the last appended frame: wait for the next keyframe.
        assert!(store.remove(track, 1.5, f64::INFINITY));
        store.reset_track(track);
        store.process_frames(track, frames(160..210), 0., window);
        assert_eq!(store.buffered(track), vec![1.0..1.5, 2.0..2.1]);

        // Without a seek, playback starts where the media starts.
        assert_eq!(store.next_frame(track).unwrap().pts, 1_000_000_000);
        let mut store = MediaSourceStore::default();
        let track = store.add_track(TrackKind::Video);
        store.process_frames(track, frames(0..150), 46790., 0.0..f64::INFINITY);
        assert_eq!(store.next_frame(track).unwrap().pts, 46_790_000_000_000);
    }

    #[test]
    fn garbage_is_an_error() {
        let mut demuxer = Demuxer::new(ByteStreamFormat::IsoBmff);
        assert!(demuxer.parse(&[0, 0, 0, 3, 1, 2, 3, 4]).is_err());
    }
}
