/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![no_main]
//! declarativeNetRequest: a JSON ruleset, then a request URL after a NUL byte.
use std::sync::Arc;

use ferrate_fuzz::dnr::{Engine, ExtensionRules, RequestInfo, ResourceType, Ruleset};
use libfuzzer_sys::fuzz_target;
use url::Url;

fuzz_target!(|data: &[u8]| {
    let mut parts = data.splitn(2, |&b| b == 0);
    let Ok(rules) = std::str::from_utf8(parts.next().unwrap_or_default()) else { return };
    let request = String::from_utf8_lossy(parts.next().unwrap_or_default());
    let Ok((ruleset, _warnings)) = Ruleset::parse(rules) else { return };
    let url = Url::parse(&request).unwrap_or_else(|_| Url::parse("https://a.example.com/x/ad.js?q=1#f").unwrap());
    let initiator = Url::parse("https://b.example.org/").unwrap();
    let engine = Engine {
        extensions: vec![ExtensionRules {
            ext_id: "fuzz".into(),
            base_url: Url::parse("chrome-extension://fuzz/").unwrap(),
            rulesets: vec![("r".into(), Arc::new(ruleset))],
        }],
    };
    for resource_type in [ResourceType::MainFrame, ResourceType::SubFrame, ResourceType::Script, ResourceType::Image] {
        let _ = engine.evaluate(&RequestInfo {
            url: &url,
            initiator: Some(&initiator),
            resource_type,
            method: "get",
            tab_id: Some(1),
        });
    }
});
