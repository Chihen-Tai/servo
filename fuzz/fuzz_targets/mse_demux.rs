/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![no_main]
//! Append the input to a fragmented-MP4 or WebM source buffer in chunks (as script does with
//! appendBuffer), then run the coded frames through the track buffers.
use ferrate_fuzz::mse::{ByteStreamFormat, Demuxer, MediaSourceStore};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&control, mut rest)) = data.split_first() else { return };
    let format = if control & 1 == 0 { ByteStreamFormat::IsoBmff } else { ByteStreamFormat::WebM };
    let chunk = 1 + (control as usize >> 1) * 7;
    let mut demuxer = Demuxer::new(format);
    let mut store = MediaSourceStore::default();
    let mut tracks = std::collections::HashMap::new();
    while !rest.is_empty() {
        let (head, tail) = rest.split_at(chunk.min(rest.len()));
        rest = tail;
        let Ok(parsed) = demuxer.parse(head) else {
            demuxer.reset();
            continue;
        };
        if let Some(init) = parsed.initialization {
            for track in init.tracks {
                tracks.entry(track.id).or_insert_with(|| store.add_track(track.kind));
            }
        }
        for frame in parsed.frames {
            if let Some(&index) = tracks.get(&frame.track) {
                store.process_frames(index, vec![frame], 0.0, 0.0..f64::INFINITY);
            }
        }
    }
    let all: Vec<usize> = tracks.values().copied().collect();
    store.evict(&all, 0.0, 1 << 20);
    for &track in &all {
        let _ = store.buffered(track);
        store.seek_track(track, 0);
        while store.next_frame(track).is_some() {}
        store.remove(track, 0.0, f64::INFINITY);
    }
});
