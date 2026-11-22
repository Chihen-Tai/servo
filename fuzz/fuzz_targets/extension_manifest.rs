#![no_main]
//! manifest.json (lenient JSON, MV2/MV3) with i18n placeholders.
use ferrate_fuzz::manifest::{Manifest, parse_json_lenient};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = parse_json_lenient(data);
    let _ = Manifest::parse(data, None);
});
