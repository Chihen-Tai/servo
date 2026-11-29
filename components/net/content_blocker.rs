/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Built-in ad and tracker blocking (ETP-strict equivalent), matched synchronously on the
//! net thread with adblock-rust. See docs/decisions/0002-adblock-in-net.md in Ferrate.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};

use adblock::Engine;
use adblock::lists::{FilterSet, ParseOptions};
use content_security_policy::Destination;
use http_body_util::BodyExt;
use log::{debug, warn};
use net_traits::request::{Origin, Referrer, Request};
use parking_lot::RwLock;
use servo_config::pref;

use crate::async_runtime::spawn_task;
use crate::connector::ServoClient;

/// Bump when list selection or conversion changes, to invalidate cached engines.
const ENGINE_FILE: &str = "engine-v4.dat";
const STANDARD_ENGINE_FILE: &str = "engine-standard-v3.dat";
const MAX_LIST_AGE: Duration = Duration::from_secs(4 * 24 * 60 * 60);

/// (file name, url). Disconnect is converted to ABP syntax by [`disconnect_to_abp`].
const LISTS: &[(&str, &str)] = &[
    ("easylist.txt", "https://easylist.to/easylist/easylist.txt"),
    (
        "easyprivacy.txt",
        "https://easylist.to/easylist/easyprivacy.txt",
    ),
    (
        "disconnect.json",
        "https://raw.githubusercontent.com/disconnectme/disconnect-tracking-protection/master/services.json",
    ),
];

/// Disconnect categories blocked by Firefox ETP "strict", minus "Content": that category lists
/// shared CDNs (e.g. cdn.jsdelivr.net) whose blocking Firefox papers over with SmartBlock shims.
/// EasyPrivacy covers the tracking paths on those CDNs precisely.
const DISCONNECT_CATEGORIES: &[&str] = &[
    "Advertising",
    "Analytics",
    "Social",
    "Cryptomining",
    "FingerprintingInvasive",
];

/// ETP "Standard": what Firefox blocks in normal windows at its default level. Ads and
/// analytics load.
const STANDARD_DISCONNECT_CATEGORIES: &[&str] = &["Social", "Cryptomining", "FingerprintingInvasive"];

#[derive(Default)]
struct Slot {
    engine: Option<Arc<Engine>>,
    /// The level (`strict`) of the engine loaded or being loaded.
    level: Option<bool>,
}

static ENGINE: OnceLock<RwLock<Slot>> = OnceLock::new();
static CONFIG: OnceLock<(PathBuf, ServoClient)> = OnceLock::new();

fn slot() -> &'static RwLock<Slot> {
    ENGINE.get_or_init(Default::default)
}

/// Load the cached engine off-thread and refresh stale lists in the background.
/// Requests made before the engine is ready are not blocked.
pub(crate) fn start(config_dir: Option<&Path>, client: ServoClient) {
    let Some(dir) = config_dir.map(|d| d.join("content-blocking")) else {
        return;
    };
    let _ = CONFIG.set((dir, client));
    if pref!(network_content_blocking_enabled) {
        load(pref!(network_content_blocking_strict));
    }
}

/// Switch to the engine for `strict`, keeping the current one until it is ready.
fn load(strict: bool) {
    if slot().write().level.replace(strict) == Some(strict) {
        return;
    }
    let Some((dir, client)) = CONFIG.get() else {
        return;
    };
    let (dir, client) = (dir.clone(), client.clone());
    let _ = std::thread::Builder::new()
        .name("ContentBlocker".into())
        .spawn(move || {
            let _ = fs::create_dir_all(&dir);
            if let Some(engine) =
                load_cached(&dir, strict).or_else(|| build_and_cache(&dir, strict))
            {
                let mut slot = slot().write();
                if slot.level == Some(strict) {
                    slot.engine = Some(Arc::new(engine));
                }
            }
            if lists_stale(&dir) {
                spawn_task(refresh_lists(dir, client));
            }
        });
}

fn engine_file(strict: bool) -> &'static str {
    if strict { ENGINE_FILE } else { STANDARD_ENGINE_FILE }
}

fn load_cached(dir: &Path, strict: bool) -> Option<Engine> {
    let bytes = fs::read(dir.join(engine_file(strict))).ok()?;
    let mut engine = Engine::default();
    engine.deserialize(&bytes).ok()?;
    Some(engine)
}

fn build_and_cache(dir: &Path, strict: bool) -> Option<Engine> {
    let mut set = FilterSet::new(false);
    let mut any = false;
    let categories = if strict {
        DISCONNECT_CATEGORIES
    } else {
        STANDARD_DISCONNECT_CATEGORIES
    };
    for (name, _) in LISTS {
        if !strict && !name.ends_with(".json") {
            continue;
        }
        let Ok(text) = fs::read_to_string(dir.join(name)) else {
            continue;
        };
        let text = if name.ends_with(".json") {
            match disconnect_to_abp(&text, categories) {
                Some(rules) => rules,
                None => continue,
            }
        } else {
            text
        };
        set.add_filter_list(text, ParseOptions::default());
        any = true;
    }
    if !any {
        return None;
    }
    let engine = Engine::new_with_filter_set(set);
    let _ = fs::write(dir.join(engine_file(strict)), engine.serialize());
    Some(engine)
}

fn lists_stale(dir: &Path) -> bool {
    LISTS.iter().any(|(name, _)| {
        fs::metadata(dir.join(name))
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_none_or(|age| age > MAX_LIST_AGE)
    })
}

async fn refresh_lists(dir: PathBuf, client: ServoClient) {
    let mut changed = false;
    for (name, url) in LISTS {
        match fetch(&client, url).await {
            Some(body) if body.len() > 1024 => {
                let tmp = dir.join(format!("{name}.tmp"));
                if fs::write(&tmp, &body).is_ok() && fs::rename(&tmp, dir.join(name)).is_ok() {
                    changed = true;
                }
            },
            _ => warn!("content blocking: failed to update {url}"),
        }
    }
    if changed {
        let _ = fs::remove_file(dir.join(engine_file(false)));
        let _ = fs::remove_file(dir.join(engine_file(true)));
        let _ = std::thread::Builder::new()
            .name("ContentBlocker".into())
            .spawn(move || {
                let Some(strict) = slot().read().level else {
                    return;
                };
                if let Some(engine) = build_and_cache(&dir, strict) {
                    let mut slot = slot().write();
                    if slot.level == Some(strict) {
                        slot.engine = Some(Arc::new(engine));
                    }
                }
            });
    }
}

/// Download `url` with the browser's HTTP client, following redirects: for embedder
/// downloads outside any page, such as extension packages. Blocks; call it off the main thread.
pub fn fetch_url(url: &str) -> Result<Vec<u8>, String> {
    let (_, client) = CONFIG.get().ok_or("the network layer has no HTTP client yet")?;
    let client = client.clone();
    let (sender, receiver) = std::sync::mpsc::channel();
    let mut url = url::Url::parse(url).map_err(|e| e.to_string())?;
    spawn_task(async move {
        let result = async {
            for _ in 0..8 {
                let request = hyper::Request::get(url.as_str())
                    .body(
                        http_body_util::Empty::new()
                            .map_err(|never| match never {})
                            .boxed(),
                    )
                    .map_err(|e| e.to_string())?;
                let response = client.request(request).await.map_err(|e| e.to_string())?;
                if response.status().is_redirection() {
                    let location = response
                        .headers()
                        .get(http::header::LOCATION)
                        .and_then(|l| l.to_str().ok())
                        .ok_or("redirect without a location")?;
                    url = url.join(location).map_err(|e| e.to_string())?;
                    continue;
                }
                if !response.status().is_success() {
                    return Err(format!("HTTP {}", response.status()));
                }
                let body = response.into_body().collect().await.map_err(|e| e.to_string())?;
                return Ok(body.to_bytes().to_vec());
            }
            Err("too many redirects".to_owned())
        }
        .await;
        let _ = sender.send(result);
    });
    receiver.recv().map_err(|e| e.to_string())?
}

async fn fetch(client: &ServoClient, url: &str) -> Option<Vec<u8>> {
    let request = hyper::Request::get(url)
        .body(
            http_body_util::Empty::new()
                .map_err(|never| match never {})
                .boxed(),
        )
        .ok()?;
    let response = client.request(request).await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    Some(
        response
            .into_body()
            .collect()
            .await
            .ok()?
            .to_bytes()
            .to_vec(),
    )
}

/// Convert Disconnect's services.json into `||domain^$third-party` rules, exempting loads
/// from other domains of the same entity (what Firefox's entity list does).
fn disconnect_to_abp(json: &str, categories_to_block: &[&str]) -> Option<String> {
    let root: serde_json::Value = serde_json::from_str(json).ok()?;
    let categories = root.get("categories")?.as_object()?;
    // Every domain and site of an entity, over all categories (also the ones not blocked): an
    // entity's pages may load its own trackers. Disconnect lists ttvnw.net under
    // Analytics/Amazon but twitch.tv only under Content/Amazon, and often omits the entity's own
    // site (the key, e.g. "https://bilibili.com") from its domains (["s1.hdslb.com"]).
    let mut entity_domains: std::collections::HashMap<&str, Vec<String>> = Default::default();
    for entries in categories.values().filter_map(|c| c.as_array()) {
        for entry in entries.iter().filter_map(|e| e.as_object()) {
            for (name, sites) in entry.iter().filter_map(|(n, v)| Some((n, v.as_object()?))) {
                let all = entity_domains.entry(name.as_str()).or_default();
                let hosts = sites.keys().filter_map(|site| {
                    let host = url::Url::parse(site).ok()?.host_str()?.to_owned();
                    Some(host.strip_prefix("www.").unwrap_or(&host).to_owned())
                });
                let listed = sites
                    .values()
                    .filter_map(|d| d.as_array())
                    .flatten()
                    .filter_map(|d| d.as_str().map(str::to_owned));
                for domain in listed.chain(hosts) {
                    if !all.contains(&domain) {
                        all.push(domain);
                    }
                }
            }
        }
    }

    let mut out = String::new();
    let mut seen = HashSet::new();
    for category in categories_to_block {
        let Some(entries) = categories.get(*category).and_then(|c| c.as_array()) else {
            continue;
        };
        for entry in entries.iter().filter_map(|e| e.as_object()) {
            for (name, sites) in entry.iter().filter_map(|(n, v)| Some((n, v.as_object()?))) {
                let exempt = entity_domains[name.as_str()]
                    .iter()
                    .map(|d| format!("~{d}"))
                    .collect::<Vec<_>>()
                    .join("|");
                let domains = sites
                    .values()
                    .filter_map(|d| d.as_array())
                    .flatten()
                    .filter_map(|d| d.as_str());
                for domain in domains {
                    if seen.insert(domain) {
                        out.push_str(&format!("||{domain}^$third-party,domain={exempt}\n"));
                    }
                }
            }
        }
    }
    Some(out)
}

fn request_type(destination: Destination) -> Option<&'static str> {
    Some(match destination {
        // Never block top-level navigations.
        Destination::Document => return None,
        Destination::Script
        | Destination::Worker
        | Destination::SharedWorker
        | Destination::ServiceWorker
        | Destination::AudioWorklet
        | Destination::PaintWorklet => "script",
        Destination::Image => "image",
        Destination::Style => "stylesheet",
        Destination::Font => "font",
        Destination::Audio | Destination::Video | Destination::Track => "media",
        Destination::Object | Destination::Embed => "object",
        Destination::Frame | Destination::IFrame => "subdocument",
        Destination::None | Destination::Json => "xmlhttprequest",
        Destination::Report => "ping",
        _ => "other",
    })
}

/// Whether this request must be blocked. Cheap when the engine is not loaded.
pub(crate) fn should_block(request: &Request) -> bool {
    if !pref!(network_content_blocking_enabled) {
        return false;
    }
    let strict = pref!(network_content_blocking_strict);
    let (engine, level) = {
        let slot = slot().read();
        (slot.engine.clone(), slot.level)
    };
    if level != Some(strict) {
        load(strict);
    }
    let Some(engine) = engine else {
        return false;
    };
    let Some(kind) = request_type(request.destination) else {
        return false;
    };
    let url = request.current_url();
    if !matches!(url.scheme(), "http" | "https" | "ws" | "wss") {
        return false;
    }
    let source = match (&request.origin, &request.referrer) {
        (Origin::Origin(origin), _) if origin.is_tuple() => {
            origin.ascii_serialization().into_owned()
        },
        (_, Referrer::ReferrerUrl(url)) => url.as_str().to_owned(),
        _ => String::new(),
    };
    let Ok(adblock_request) =
        adblock::request::Request::new(url.as_str(), &source, kind, request.method.as_str())
    else {
        return false;
    };
    let blocked = engine.check_network_request(&adblock_request).should_block();
    if blocked {
        debug!("content blocking: blocked {url} ({kind}) from {source}");
    }
    blocked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disconnect_conversion_exempts_same_entity() {
        let json = r#"{"categories":{"Advertising":[{"Google":{"http://www.google.com/":["doubleclick.net","google.com"]}}],"Email":[{"X":{"http://x/":["x.com"]}}]}}"#;
        let rules = disconnect_to_abp(json, DISCONNECT_CATEGORIES).unwrap();
        assert!(
            rules.contains("||doubleclick.net^$third-party,domain=~doubleclick.net|~google.com")
        );
        assert!(!rules.contains("x.com"));
        let mut set = FilterSet::new(false);
        set.add_filter_list(rules, ParseOptions::default());
        let engine = Engine::new_with_filter_set(set);
        let check = |url: &str, src: &str| {
            engine
                .check_network_request(
                    &adblock::request::Request::new(url, src, "script", "GET").unwrap(),
                )
                .should_block()
        };
        assert!(check(
            "https://ad.doubleclick.net/x.js",
            "https://news.example/"
        ));
        assert!(!check(
            "https://ad.doubleclick.net/x.js",
            "https://www.google.com/"
        ));
    }

    #[test]
    fn disconnect_conversion_exempts_entity_across_categories() {
        let json = r#"{"categories":{"Analytics":[{"Amazon":{"http://www.amazon.com/":["ttvnw.net"]}}],"Content":[{"Amazon":{"http://www.amazon.com/":["twitch.tv"]}}]}}"#;
        let rules = disconnect_to_abp(json, DISCONNECT_CATEGORIES).unwrap();
        assert!(rules.contains("||ttvnw.net^$third-party,domain=~ttvnw.net|~amazon.com|~twitch.tv"), "{rules}");
        assert!(!rules.contains("||twitch.tv^"));
    }

    #[test]
    fn disconnect_conversion_exempts_entity_site() {
        let json = r#"{"categories":{"FingerprintingInvasive":[{"Bilibili":{"https://bilibili.com":["s1.hdslb.com"]}}]}}"#;
        let rules = disconnect_to_abp(json, DISCONNECT_CATEGORIES).unwrap();
        assert!(rules.contains("||s1.hdslb.com^$third-party,domain=~s1.hdslb.com|~bilibili.com"));
    }
}
