/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![no_main]
//! manifest.json (lenient JSON, MV2/MV3) with i18n placeholders.
use ferrate_fuzz::manifest::{Manifest, parse_json_lenient};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = parse_json_lenient(data);
    let _ = Manifest::parse(data, None);
});
