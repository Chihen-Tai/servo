/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![no_main]
//! CRX2/CRX3/XPI(zip) package parsing and signature verification.
use ferrate_fuzz::package::read_package;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(package) = read_package(data) {
        let _ = package.get("manifest.json");
    }
});
