/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![no_main]
//! Content-Disposition parsing and download file name sanitizing. The sanitized name must be
//! safe to join to the downloads directory.
use ferrate_fuzz::content_disposition::{content_disposition_filename, is_attachment, sanitize_filename};
use libfuzzer_sys::fuzz_target;

fn check(name: &str) {
    let safe = sanitize_filename(name);
    assert!(!safe.is_empty(), "{name:?} -> empty");
    assert!(safe.len() <= 255, "{name:?} -> {} bytes", safe.len());
    assert!(!safe.starts_with('.'), "{name:?} -> hidden {safe:?}");
    assert!(!safe.contains(['/', '\\', '\0', ':']), "{name:?} -> {safe:?}");
    assert!(safe != "..", "{name:?}");
}

fuzz_target!(|data: &[u8]| {
    let value = String::from_utf8_lossy(data);
    let _ = is_attachment(&value);
    if let Some(name) = content_disposition_filename(&value) {
        check(&name);
    }
    check(&value);
});
