/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Applies extensions' declarativeNetRequest rules ([`crate::dnr`]) to fetches, next to the
//! built-in content blocker. The embedder installs the compiled rules with [`set_engine`].

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, LazyLock};
use std::time::{SystemTime, UNIX_EPOCH};

use content_security_policy::Destination;
use embedder_traits::match_pattern::MatchPattern;
use log::debug;
use net_traits::request::{Origin, Referrer, Request};
use parking_lot::{Mutex, RwLock};
use servo_base::id::WebViewId;
use servo_url::ServoUrl;

use crate::dnr::{Engine, HeaderOperation, Outcome, RequestInfo, ResourceType};

static ENGINE: RwLock<Option<Arc<Engine>>> = RwLock::new(None);
/// Tabs whose main frame matched an `allowAllRequests` rule: (extension, rule priority).
// ponytail: applied to the whole tab, not per frame; Chromium tracks it per frame.
static ALLOW_ALL: LazyLock<Mutex<HashMap<WebViewId, String>>> = LazyLock::new(Default::default);
/// Recent matches for `getMatchedRules`: (extension, ruleset, rule, time in ms).
static MATCHED: LazyLock<Mutex<VecDeque<(String, String, i64, f64)>>> =
    LazyLock::new(Default::default);
const MATCHED_KEPT: usize = 1000;

/// Whether an extension has a blocking `webRequest.onHeadersReceived` listener.
static RESPONSE_HEADER_LISTENERS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Ask the embedder about response headers (`NetToEmbedderMsg::WebResourceHeadersReceived`).
pub fn set_response_header_listeners(listening: bool) {
    RESPONSE_HEADER_LISTENERS.store(listening, std::sync::atomic::Ordering::Relaxed);
}

pub(crate) fn wants_response_headers() -> bool {
    RESPONSE_HEADER_LISTENERS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Extension origins (`chrome-extension://<id>`) and the host permissions of each.
static HOST_ACCESS: RwLock<Option<Arc<Vec<(String, Vec<MatchPattern>)>>>> = RwLock::new(None);

/// Set which hosts each extension origin may read across origins: as in Chrome, fetches from
/// extension pages to hosts in the extension's host permissions are not subject to CORS.
pub fn set_host_access(access: Vec<(String, Vec<MatchPattern>)>) {
    *HOST_ACCESS.write() = (!access.is_empty()).then(|| Arc::new(access));
}

/// Whether `request` comes from an extension origin with host permission for its URL.
pub(crate) fn extension_may_read(request: &Request) -> bool {
    let Origin::Origin(origin) = &request.origin else {
        return false;
    };
    let Some(access) = HOST_ACCESS.read().clone() else {
        return false;
    };
    let origin = origin.ascii_serialization();
    let url = request.current_url();
    access
        .iter()
        .any(|(o, patterns)| *o == origin && patterns.iter().any(|p| p.matches(url.as_url())))
}

/// Replace the rules of all extensions; `None` when no extension has any.
pub fn set_engine(engine: Option<Engine>) {
    *ENGINE.write() = engine.map(Arc::new);
}

/// (ruleset, rule id, tab id, time) of recent matches of `ext_id`'s rules.
pub fn matched_rules(ext_id: &str) -> Vec<(String, i64, i64, f64)> {
    MATCHED
        .lock()
        .iter()
        .filter(|(ext, ..)| ext == ext_id)
        .map(|(_, ruleset, rule, time)| (ruleset.clone(), *rule, -1, *time))
        .collect()
}

fn resource_type(destination: Destination) -> ResourceType {
    match destination {
        Destination::Document => ResourceType::MainFrame,
        Destination::Frame | Destination::IFrame => ResourceType::SubFrame,
        Destination::Script |
        Destination::Worker |
        Destination::SharedWorker |
        Destination::ServiceWorker |
        Destination::AudioWorklet |
        Destination::PaintWorklet => ResourceType::Script,
        Destination::Image => ResourceType::Image,
        Destination::Style => ResourceType::Stylesheet,
        Destination::Font => ResourceType::Font,
        Destination::Audio | Destination::Video | Destination::Track => ResourceType::Media,
        Destination::Object | Destination::Embed => ResourceType::Object,
        Destination::None | Destination::Json => ResourceType::XmlHttpRequest,
        Destination::Report => ResourceType::CspReport,
        _ => ResourceType::Other,
    }
}

/// Apply the rules to `request`: rewrite its URL for redirects and upgrades, edit request
/// headers, and return true when it must be blocked. One read lock when no extension has rules.
pub(crate) fn apply(request: &mut Request) -> bool {
    let Some(engine) = ENGINE.read().clone() else {
        return false;
    };
    let url = request.current_url();
    if !matches!(url.scheme(), "http" | "https" | "ws" | "wss") {
        return false;
    }
    let mut kind = resource_type(request.destination);
    if matches!(request.mode, net_traits::request::RequestMode::WebSocket { .. }) {
        kind = ResourceType::WebSocket;
    }
    let main_frame = kind == ResourceType::MainFrame;
    if !main_frame &&
        request
            .target_webview_id
            .is_some_and(|webview| ALLOW_ALL.lock().contains_key(&webview))
    {
        return false;
    }
    let initiator = match (&request.origin, &request.referrer) {
        (Origin::Origin(origin), _) if origin.is_tuple() => {
            url::Url::parse(&origin.ascii_serialization()).ok()
        },
        (_, Referrer::ReferrerUrl(url)) => Some(url.as_url().clone()),
        _ => None,
    };
    let method = request.method.as_str().to_ascii_lowercase();
    let info = RequestInfo {
        url: url.as_url(),
        initiator: initiator.as_ref().filter(|_| !main_frame),
        resource_type: kind,
        method: &method,
        tab_id: None,
    };
    let results = engine.evaluate(&info);
    if main_frame && let Some(webview) = request.target_webview_id {
        let allow_all = results
            .iter()
            .find(|r| matches!(r.action, Outcome::AllowAllRequests))
            .map(|r| r.ext_id.clone());
        let mut map = ALLOW_ALL.lock();
        match allow_all {
            Some(ext) => {
                map.insert(webview, ext);
            },
            None => {
                map.remove(&webview);
            },
        }
    }
    if results.is_empty() {
        return false;
    }
    let time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64() *
        1000.0;
    {
        let mut matched = MATCHED.lock();
        for result in &results {
            matched.push_back((
                result.ext_id.clone(),
                result.ruleset_id.clone(),
                result.rule_id,
                time,
            ));
        }
        while matched.len() > MATCHED_KEPT {
            matched.pop_front();
        }
    }
    let mut blocked = false;
    for result in results {
        match result.action {
            Outcome::Block => blocked = true,
            Outcome::Redirect(target) | Outcome::UpgradeScheme(target) => {
                debug!("dnr: {url} -> {target} ({}/{})", result.ext_id, result.rule_id);
                *request.current_url_mut() = ServoUrl::from_url(target);
            },
            Outcome::ModifyHeaders { request: ops, .. } => {
                // ponytail: response-header rules are not applied yet.
                for op in ops {
                    let Ok(name) = http::HeaderName::from_bytes(op.header.as_bytes()) else {
                        continue;
                    };
                    let value = op
                        .value
                        .as_deref()
                        .and_then(|v| http::HeaderValue::from_str(v).ok());
                    match (op.operation, value) {
                        (HeaderOperation::Remove, _) => {
                            request.headers.remove(&name);
                        },
                        (HeaderOperation::Set, Some(value)) => {
                            request.headers.insert(name, value);
                        },
                        (HeaderOperation::Append, Some(value)) => {
                            request.headers.append(name, value);
                        },
                        _ => {},
                    }
                }
            },
            Outcome::Allow | Outcome::AllowAllRequests => {},
        }
    }
    if blocked {
        debug!("dnr: blocked {url}");
    }
    blocked
}
