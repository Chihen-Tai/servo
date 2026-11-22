#![no_main]
//! CRX2/CRX3/XPI(zip) package parsing and signature verification.
use ferrate_fuzz::package::read_package;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(package) = read_package(data) {
        let _ = package.get("manifest.json");
    }
});
