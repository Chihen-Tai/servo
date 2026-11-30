/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
// Portions Copyright 2014 The Chromium Authors. BSD-3-Clause; see LICENSE-CHROMIUM.

// Parts of the parsed data are only read by tests and future APIs.
#![allow(dead_code)]

//! manifest.json (MV2 and MV3) and `_locales/*/messages.json` parsing.

use std::collections::{BTreeMap, HashMap};

use serde_json::{Map, Value};

#[derive(Clone, Debug)]
pub struct Manifest {
    /// The manifest after localization.
    pub raw: Value,
    pub manifest_version: u8,
    pub name: String,
    pub short_name: Option<String>,
    pub version: String,
    pub description: String,
    pub default_locale: Option<String>,
    pub icons: BTreeMap<u32, String>,
    pub background: Option<Background>,
    pub content_scripts: Vec<ContentScriptDecl>,
    /// API permissions only.
    pub permissions: Vec<String>,
    /// MV3 `host_permissions`, plus `permissions` entries that are match patterns.
    pub host_permissions: Vec<String>,
    pub optional_permissions: Vec<String>,
    pub optional_host_permissions: Vec<String>,
    pub web_accessible_resources: Vec<WebAccessibleResource>,
    pub action: Option<ActionDecl>,
    pub action_kind: ActionKind,
    pub options_page: Option<String>,
    pub options_open_in_tab: bool,
    pub dnr_rulesets: Vec<RulesetDecl>,
    pub gecko_id: Option<String>,
    pub extension_pages_csp: Option<String>,
    pub commands: BTreeMap<String, CommandDecl>,
    /// Base64 SPKI.
    pub key: Option<String>,
    pub incognito: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Background {
    Page(String),
    Scripts {
        scripts: Vec<String>,
        persistent: bool,
        module: bool,
    },
    ServiceWorker {
        script: String,
        module: bool,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum RunAt {
    DocumentStart,
    DocumentEnd,
    #[default]
    DocumentIdle,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum World {
    #[default]
    Isolated,
    Main,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ContentScriptDecl {
    pub matches: Vec<String>,
    pub exclude_matches: Vec<String>,
    pub include_globs: Vec<String>,
    pub exclude_globs: Vec<String>,
    pub js: Vec<String>,
    pub css: Vec<String>,
    pub run_at: RunAt,
    pub all_frames: bool,
    pub match_about_blank: bool,
    pub match_origin_as_fallback: bool,
    pub world: World,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ActionDecl {
    pub default_popup: Option<String>,
    pub default_title: Option<String>,
    /// A plain string icon is stored under key 0.
    pub default_icon: BTreeMap<u32, String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ActionKind {
    Action,
    BrowserAction,
    PageAction,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WebAccessibleResource {
    pub resources: Vec<String>,
    pub matches: Vec<String>,
    pub extension_ids: Vec<String>,
    pub use_dynamic_url: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RulesetDecl {
    pub id: String,
    pub enabled: bool,
    pub path: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct CommandDecl {
    pub suggested_key_default: Option<String>,
    pub suggested_key_mac: Option<String>,
    pub description: Option<String>,
}

fn str_of(v: &Value, key: &str) -> Option<String> {
    v.get(key)?.as_str().map(str::to_owned)
}

fn strs_of(v: &Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|s| s.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn bool_of(v: &Value, key: &str, default: bool) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(default)
}

fn icon_map(v: Option<&Value>) -> BTreeMap<u32, String> {
    match v {
        Some(Value::String(s)) => BTreeMap::from([(0, s.clone())]),
        Some(Value::Object(m)) => m
            .iter()
            .filter_map(|(k, v)| Some((k.parse().ok()?, v.as_str()?.to_owned())))
            .collect(),
        _ => BTreeMap::new(),
    }
}

/// Host permissions are the entries that look like match patterns; API permission names never
/// contain ':'.
fn split_permissions(list: Vec<String>) -> (Vec<String>, Vec<String>) {
    list.into_iter()
        .partition(|p| p != "<all_urls>" && !p.contains(':'))
}

impl Manifest {
    pub fn parse(bytes: &[u8], messages: Option<&Messages>) -> Result<Manifest, String> {
        let mut raw = parse_json_lenient(bytes).map_err(|e| format!("manifest.json: {e}"))?;
        if !raw.is_object() {
            return Err("manifest.json: top level is not an object".into());
        }
        if let Some(messages) = messages {
            localize(&mut raw, messages);
        }
        let r = &raw;

        let manifest_version = match r.get("manifest_version").and_then(Value::as_u64) {
            Some(v @ (2 | 3)) => v as u8,
            Some(v) => return Err(format!("manifest.json: unsupported manifest_version {v}")),
            None => return Err("manifest.json: missing or invalid 'manifest_version'".into()),
        };
        let name = str_of(r, "name")
            .filter(|n| !n.trim().is_empty())
            .ok_or("manifest.json: missing or invalid 'name'")?;
        let version = str_of(r, "version")
            .filter(|v| !v.trim().is_empty())
            .ok_or("manifest.json: missing or invalid 'version'")?;

        let background = r.get("background").and_then(|b| {
            let module = str_of(b, "type").as_deref() == Some("module");
            // Ferrate runs every background as a page, so when a cross-browser manifest declares
            // both `scripts` (Firefox) and `service_worker` (Chrome) we keep the scripts form.
            let scripts = strs_of(b, "scripts");
            if !scripts.is_empty() {
                // MV3 has no persistent background pages.
                let persistent = manifest_version == 2 && bool_of(b, "persistent", true);
                Some(Background::Scripts {
                    scripts,
                    persistent,
                    module,
                })
            } else if let Some(page) = str_of(b, "page") {
                Some(Background::Page(page))
            } else {
                str_of(b, "service_worker")
                    .map(|script| Background::ServiceWorker { script, module })
            }
        });

        let content_scripts = r
            .get("content_scripts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|cs| ContentScriptDecl {
                matches: strs_of(cs, "matches"),
                exclude_matches: strs_of(cs, "exclude_matches"),
                include_globs: strs_of(cs, "include_globs"),
                exclude_globs: strs_of(cs, "exclude_globs"),
                js: strs_of(cs, "js"),
                css: strs_of(cs, "css"),
                run_at: match cs.get("run_at").and_then(Value::as_str) {
                    Some("document_start") => RunAt::DocumentStart,
                    Some("document_end") => RunAt::DocumentEnd,
                    _ => RunAt::DocumentIdle,
                },
                all_frames: bool_of(cs, "all_frames", false),
                match_about_blank: bool_of(cs, "match_about_blank", false),
                match_origin_as_fallback: bool_of(cs, "match_origin_as_fallback", false),
                world: match cs.get("world").and_then(Value::as_str) {
                    Some(w) if w.eq_ignore_ascii_case("main") => World::Main,
                    _ => World::Isolated,
                },
            })
            .collect();

        let (permissions, mut host_permissions) = split_permissions(strs_of(r, "permissions"));
        host_permissions.extend(strs_of(r, "host_permissions"));
        let (optional_permissions, mut optional_host_permissions) =
            split_permissions(strs_of(r, "optional_permissions"));
        optional_host_permissions.extend(strs_of(r, "optional_host_permissions"));

        let web_accessible_resources =
            match r.get("web_accessible_resources").and_then(Value::as_array) {
                Some(list) if list.iter().all(Value::is_string) => vec![WebAccessibleResource {
                    resources: strs_of(r, "web_accessible_resources"),
                    matches: vec!["<all_urls>".into()],
                    extension_ids: vec![],
                    use_dynamic_url: false,
                }],
                Some(list) => list
                    .iter()
                    .filter(|w| w.is_object())
                    .map(|w| WebAccessibleResource {
                        resources: strs_of(w, "resources"),
                        matches: strs_of(w, "matches"),
                        extension_ids: strs_of(w, "extension_ids"),
                        use_dynamic_url: bool_of(w, "use_dynamic_url", false),
                    })
                    .collect(),
                None => vec![],
            };

        let (action, action_kind) = [
            ("action", ActionKind::Action),
            ("browser_action", ActionKind::BrowserAction),
            ("page_action", ActionKind::PageAction),
        ]
        .into_iter()
        .find_map(|(key, kind)| Some((r.get(key).filter(|a| a.is_object())?, kind)))
        .map(|(a, kind)| {
            let decl = ActionDecl {
                default_popup: str_of(a, "default_popup").filter(|p| !p.is_empty()),
                default_title: str_of(a, "default_title"),
                default_icon: icon_map(a.get("default_icon")),
            };
            (Some(decl), kind)
        })
        .unwrap_or((
            None,
            if manifest_version == 3 {
                ActionKind::Action
            } else {
                ActionKind::BrowserAction
            },
        ));

        // options_ui takes precedence over options_page, as in Chrome.
        let options_ui = r
            .get("options_ui")
            .filter(|o| o.get("page").is_some_and(Value::is_string));
        let (options_page, options_open_in_tab) = match options_ui {
            Some(ui) => (str_of(ui, "page"), bool_of(ui, "open_in_tab", false)),
            None => (str_of(r, "options_page"), true),
        };

        let dnr_rulesets = r
            .pointer("/declarative_net_request/rule_resources")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|rs| {
                Some(RulesetDecl {
                    id: str_of(rs, "id")?,
                    enabled: bool_of(rs, "enabled", false),
                    path: str_of(rs, "path")?,
                })
            })
            .collect();

        let gecko_id = [
            "/browser_specific_settings/gecko/id",
            "/applications/gecko/id",
        ]
        .iter()
        .find_map(|p| r.pointer(p)?.as_str().map(str::to_owned));

        let extension_pages_csp = match r.get("content_security_policy") {
            Some(Value::String(s)) => Some(s.clone()),
            Some(csp) => str_of(csp, "extension_pages"),
            None => None,
        };

        let commands = r
            .get("commands")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .map(|(name, c)| {
                let (default, mac) = match c.get("suggested_key") {
                    Some(Value::String(k)) => (Some(k.clone()), None),
                    Some(k) => (str_of(k, "default"), str_of(k, "mac")),
                    None => (None, None),
                };
                let decl = CommandDecl {
                    suggested_key_default: default,
                    suggested_key_mac: mac,
                    description: str_of(c, "description"),
                };
                (name.clone(), decl)
            })
            .collect();

        Ok(Manifest {
            manifest_version,
            name,
            short_name: str_of(r, "short_name"),
            version,
            description: str_of(r, "description").unwrap_or_default(),
            default_locale: str_of(r, "default_locale"),
            icons: icon_map(r.get("icons")),
            background,
            content_scripts,
            permissions,
            host_permissions,
            optional_permissions,
            optional_host_permissions,
            web_accessible_resources,
            action,
            action_kind,
            options_page,
            options_open_in_tab,
            dnr_rulesets,
            gecko_id,
            extension_pages_csp,
            commands,
            key: str_of(r, "key"),
            incognito: str_of(r, "incognito"),
            raw,
        })
    }

    /// Parses `manifest.json` from a package file lookup, localized for `ui_locale`.
    pub fn load(
        files: &dyn Fn(&str) -> Option<Vec<u8>>,
        ui_locale: &str,
    ) -> Result<(Manifest, Messages), String> {
        let bytes = files("manifest.json").ok_or("manifest.json not found")?;
        let unlocalized = Manifest::parse(&bytes, None)?;
        let messages = load_messages(files, ui_locale, unlocalized.default_locale.as_deref());
        Ok((Manifest::parse(&bytes, Some(&messages))?, messages))
    }
}

/// Parses JSON the way Chrome reads manifest.json and messages.json: a UTF-8 BOM, `//` and
/// `/* */` comments outside strings, and trailing commas are tolerated.
pub fn parse_json_lenient(bytes: &[u8]) -> Result<Value, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let b = text.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let (mut i, mut in_string) = (0, false);
    while i < b.len() {
        let c = b[i];
        if in_string {
            out.push(c);
            if c == b'\\' && i + 1 < b.len() {
                out.push(b[i + 1]);
                i += 1;
            } else if c == b'"' {
                in_string = false;
            }
            i += 1;
        } else if b[i..].starts_with(b"//") {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if b[i..].starts_with(b"/*") {
            let end = text[i + 2..].find("*/").ok_or("unterminated /* comment")?;
            // Keep line breaks so serde_json's error positions stay meaningful.
            out.extend(b[i..i + 2 + end + 2].iter().filter(|&&c| c == b'\n'));
            i += 2 + end + 2;
        } else {
            in_string = c == b'"';
            out.push(c);
            i += 1;
        }
    }
    // Second pass over the comment-free text: drop a ',' followed only by whitespace before
    // '}' or ']'.
    let mut cleaned = Vec::with_capacity(out.len());
    let mut in_string = false;
    let mut escaped = false;
    for (i, &c) in out.iter().enumerate() {
        if in_string {
            in_string = escaped || c != b'"';
            escaped = !escaped && c == b'\\';
        } else if c == b'"' {
            in_string = true;
        } else if c == b','
            && matches!(
                out[i + 1..].iter().find(|c| !c.is_ascii_whitespace()),
                Some(b'}' | b']')
            )
        {
            continue;
        }
        cleaned.push(c);
    }
    serde_json::from_slice(&cleaned).map_err(|e| e.to_string())
}

/// Localized strings from `_locales/<locale>/messages.json`.
///
/// Semantics follow Chromium's extensions/common/message_bundle.cc (BSD-3-Clause): names are
/// case-insensitive and limited to [A-Za-z0-9_@], `$name$` placeholders are resolved at load
/// time, and each message comes from the first locale in the fallback chain that defines it.
#[derive(Clone, Debug, Default)]
pub struct Messages {
    locale: Option<String>,
    /// Lowercase name -> message with placeholders resolved (still containing `$1`..`$9`, `$$`).
    messages: HashMap<String, String>,
}

fn is_valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'@')
}

/// Replaces `<begin>name<end>` occurrences for which `lookup` returns a value (port of
/// MessageBundle::ReplaceVariables); the rest are left untouched.
fn replace_variables(
    text: &str,
    begin: &str,
    end: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(b) = rest.find(begin) {
        let after = &rest[b + begin.len()..];
        let Some(e) = after.find(end) else { break };
        let name = &after[..e];
        match is_valid_name(name)
            .then(|| lookup(&name.to_ascii_lowercase()))
            .flatten()
        {
            Some(value) => {
                out.push_str(&rest[..b]);
                out.push_str(&value);
                rest = &after[e + end.len()..];
            },
            None => {
                out.push_str(&rest[..b + begin.len()]);
                rest = after;
            },
        }
    }
    out.push_str(rest);
    out
}

impl Messages {
    pub fn locale(&self) -> Option<&str> {
        self.locale.as_deref()
    }

    /// chrome.i18n.getMessage: `$1`..`$9` take substitutions, `$$` becomes `$`.
    /// The substitution step follows Chromium's base::ReplaceStringPlaceholders.
    pub fn get(&self, name: &str, substitutions: &[String]) -> Option<String> {
        let message = self.messages.get(&name.to_ascii_lowercase())?;
        let mut out = String::with_capacity(message.len());
        let mut chars = message.chars().peekable();
        while let Some(c) = chars.next() {
            if c != '$' {
                out.push(c);
                continue;
            }
            match chars.next() {
                Some('$') => {
                    out.push('$');
                    while chars.next_if_eq(&'$').is_some() {
                        out.push('$');
                    }
                },
                Some(d @ '1'..='9') => {
                    if let Some(s) = substitutions.get(d as usize - '1' as usize) {
                        out.push_str(s);
                    }
                },
                _ => {},
            }
        }
        Some(out)
    }

    /// Compact JSON object {lowercase name: message with placeholders resolved} for the JS side.
    pub fn to_json(&self) -> String {
        let sorted: BTreeMap<_, _> = self.messages.iter().collect();
        serde_json::to_string(&sorted).unwrap_or_else(|_| "{}".into())
    }

    fn add_catalog(&mut self, catalog: &Map<String, Value>) {
        for (name, entry) in catalog {
            let key = name.to_ascii_lowercase();
            if !is_valid_name(name) || self.messages.contains_key(&key) {
                continue;
            }
            let Some(message) = entry.get("message").and_then(Value::as_str) else {
                continue;
            };
            let placeholders: HashMap<String, String> = entry
                .get("placeholders")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .filter_map(|(k, v)| Some((k.to_ascii_lowercase(), str_of(v, "content")?)))
                .collect();
            // Chromium rejects the whole catalog for an undefined placeholder; we resolve it to "".
            let resolved = replace_variables(message, "$", "$", |n| {
                Some(placeholders.get(n).cloned().unwrap_or_default())
            });
            self.messages.insert(key, resolved);
        }
    }
}

/// Loads messages for `ui_locale` (e.g. "en-US" or "pt_BR") with the fallback chain
/// [ui locale, its language, default_locale]. `files` looks up package-relative paths.
pub fn load_messages(
    files: &dyn Fn(&str) -> Option<Vec<u8>>,
    ui_locale: &str,
    default_locale: Option<&str>,
) -> Messages {
    let ui = ui_locale.replace('-', "_");
    let language = ui.split('_').next().unwrap_or_default().to_owned();
    let mut chain = vec![ui, language];
    chain.extend(default_locale.map(str::to_owned));
    let mut messages = Messages::default();
    for locale in chain {
        if locale.is_empty() || locale.contains(['/', '.']) {
            continue;
        }
        let Some(bytes) = files(&format!("_locales/{locale}/messages.json")) else {
            continue;
        };
        match parse_json_lenient(&bytes) {
            Ok(Value::Object(catalog)) => {
                messages.add_catalog(&catalog);
                messages.locale.get_or_insert(locale);
            },
            _ => log::warn!("ignoring invalid _locales/{locale}/messages.json"),
        }
    }
    messages
}

/// Replaces `__MSG_name__` in every string value with the stored message (no `$n`/`$$`
/// processing, as in Chromium). Unknown messages are left untouched; Chromium fails to load.
pub fn localize(raw: &mut Value, messages: &Messages) {
    match raw {
        Value::String(s) if s.contains("__MSG_") => {
            *s = replace_variables(s, "__MSG_", "__", |n| messages.messages.get(n).cloned());
        },
        Value::Array(a) => a.iter_mut().for_each(|v| localize(v, messages)),
        Value::Object(o) => o.values_mut().for_each(|v| localize(v, messages)),
        _ => {},
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    const REAL: &str = "/private/tmp/claude-501/-Applications-codes-browser/e9642f9d-aca6-4d2f-9a29-d0b2692c8750/scratchpad/realext";

    fn msgs(json: &str) -> Messages {
        let json = json.to_owned();
        load_messages(
            &move |p: &str| (p == "_locales/en/messages.json").then(|| json.clone().into_bytes()),
            "en",
            None,
        )
    }

    #[test]
    fn lenient_json() {
        let src = "\u{feff}{\n // line comment \"x\"\n \"a\": \"http://x/*y*/\", /* block\n comment */ \"b\": [1, 2,],\n \"c\": \"\\\"//\\\\\",\n}";
        let v = parse_json_lenient(src.as_bytes()).unwrap();
        assert_eq!(v["a"], "http://x/*y*/");
        assert_eq!(v["b"], serde_json::json!([1, 2]));
        assert_eq!(v["c"], "\"//\\");
        assert!(parse_json_lenient(b"{ /* open").is_err());
        assert!(parse_json_lenient(b"{\"a\": \",]\"}").unwrap()["a"] == ",]");
    }

    #[test]
    fn placeholders_and_substitutions() {
        let m = msgs(
            r#"{
            "Hello": {"message": "Hi $Who$, you have $COUNT$ items $$5 $3", "placeholders": {
                "who": {"content": "$1"}, "count": {"content": "$2", "example": "4"}}},
            "plain": {"message": "a $unknown$ b"},
            "bad name!": {"message": "x"}
        }"#,
        );
        let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            m.get("HELLO", &s(&["Ann", "3"])).unwrap(),
            "Hi Ann, you have 3 items $5 "
        );
        assert_eq!(m.get("hello", &[]).unwrap(), "Hi , you have  items $5 ");
        assert_eq!(m.get("plain", &[]).unwrap(), "a  b");
        assert_eq!(m.get("missing", &[]), None);
        assert_eq!(m.get("bad name!", &[]), None);
        let json: Value = serde_json::from_str(&m.to_json()).unwrap();
        assert_eq!(json["hello"], "Hi $1, you have $2 items $$5 $3");
        assert_eq!(m.locale(), Some("en"));
    }

    #[test]
    fn locale_fallback_chain() {
        let files = |p: &str| -> Option<Vec<u8>> {
            Some(match p {
                "_locales/pt_BR/messages.json" => br#"{"a": {"message": "pt-br a"}}"#.to_vec(),
                "_locales/pt/messages.json" => br#"{"a": {"message": "pt a"}, "b": {"message": "pt b"}}"#.to_vec(),
                "_locales/en/messages.json" => br#"{"a": {"message": "en a"}, "b": {"message": "en b"}, "c": {"message": "en c"}}"#.to_vec(),
                _ => return None,
            })
        };
        let m = load_messages(&files, "pt-BR", Some("en"));
        assert_eq!(m.locale(), Some("pt_BR"));
        assert_eq!(m.get("a", &[]).unwrap(), "pt-br a");
        assert_eq!(m.get("b", &[]).unwrap(), "pt b");
        assert_eq!(m.get("c", &[]).unwrap(), "en c");
        let m = load_messages(&files, "fr-FR", Some("en"));
        assert_eq!(
            (m.locale(), m.get("a", &[]).unwrap().as_str()),
            (Some("en"), "en a")
        );
    }

    #[test]
    fn mv2_and_mv3_fields() {
        let mv2 = br#"{
            // comment
            "manifest_version": 2, "name": "__MSG_name__", "version": "1.0",
            "background": {"scripts": ["bg.js"], "service_worker": "sw.js"},
            "permissions": ["tabs", "<all_urls>", "*://*.a.com/*", "storage"],
            "optional_permissions": ["https://b.com/*", "bookmarks"],
            "web_accessible_resources": ["img/*.png"],
            "page_action": {"default_icon": "i.png", "default_popup": "p.html"},
            "options_page": "o.html",
            "content_security_policy": "script-src 'self'",
            "applications": {"gecko": {"id": "x@y"}},
            "commands": {"go": {"suggested_key": {"default": "Ctrl+Shift+Y", "mac": "Command+Shift+Y"}}},
            "content_scripts": [{"matches": ["<all_urls>"], "js": ["c.js"], "run_at": "document_end"}]
        }"#;
        let m = Manifest::parse(mv2, Some(&msgs(r#"{"name": {"message": "Ext"}}"#))).unwrap();
        assert_eq!(m.name, "Ext");
        assert_eq!(m.raw["name"], "Ext");
        assert_eq!(
            m.background,
            Some(Background::Scripts {
                scripts: vec!["bg.js".into()],
                persistent: true,
                module: false
            })
        );
        assert_eq!(m.permissions, ["tabs", "storage"]);
        assert_eq!(m.host_permissions, ["<all_urls>", "*://*.a.com/*"]);
        assert_eq!(
            (m.optional_permissions, m.optional_host_permissions),
            (
                vec!["bookmarks".to_string()],
                vec!["https://b.com/*".to_string()]
            )
        );
        assert_eq!(m.web_accessible_resources[0].matches, ["<all_urls>"]);
        assert_eq!(m.action_kind, ActionKind::PageAction);
        assert_eq!(
            m.action.unwrap().default_icon,
            BTreeMap::from([(0, "i.png".to_string())])
        );
        assert_eq!(
            (m.options_page.as_deref(), m.options_open_in_tab),
            (Some("o.html"), true)
        );
        assert_eq!(m.extension_pages_csp.as_deref(), Some("script-src 'self'"));
        assert_eq!(m.gecko_id.as_deref(), Some("x@y"));
        assert_eq!(
            m.commands["go"].suggested_key_mac.as_deref(),
            Some("Command+Shift+Y")
        );
        assert_eq!(m.content_scripts[0].run_at, RunAt::DocumentEnd);
        assert_eq!(m.content_scripts[0].world, World::Isolated);

        let mv3 = br#"{"manifest_version": 3, "name": "n", "version": "2",
            "background": {"service_worker": "sw.js", "type": "module"},
            "options_ui": {"page": "opt.html"}, "options_page": "ignored.html",
            "content_security_policy": {"extension_pages": "script-src 'self'"}, "unknown_key": 1}"#;
        let m = Manifest::parse(mv3, None).unwrap();
        assert_eq!(
            m.background,
            Some(Background::ServiceWorker {
                script: "sw.js".into(),
                module: true
            })
        );
        assert_eq!(
            (m.options_page.as_deref(), m.options_open_in_tab),
            (Some("opt.html"), false)
        );
        assert_eq!((m.action, m.action_kind), (None, ActionKind::Action));
        assert_eq!(m.extension_pages_csp.as_deref(), Some("script-src 'self'"));

        let mv3_scripts = br#"{"manifest_version": 3, "name": "n", "version": "2", "background": {"scripts": ["a.js"], "persistent": true}}"#;
        assert_eq!(
            Manifest::parse(mv3_scripts, None).unwrap().background,
            Some(Background::Scripts {
                scripts: vec!["a.js".into()],
                persistent: false,
                module: false
            })
        );
    }

    #[test]
    fn required_fields() {
        for (bad, needle) in [
            (&br#"{"name": "n", "version": "1"}"#[..], "manifest_version"),
            (
                br#"{"manifest_version": 4, "name": "n", "version": "1"}"#,
                "unsupported manifest_version 4",
            ),
            (br#"{"manifest_version": 3, "version": "1"}"#, "'name'"),
            (
                br#"{"manifest_version": 3, "name": "n", "version": 1}"#,
                "'version'",
            ),
            (br#"[1]"#, "not an object"),
            (br#"{"#, "manifest.json"),
        ] {
            let err = Manifest::parse(bad, None).unwrap_err();
            assert!(err.contains(needle), "{err}");
        }
    }

    fn real_dir(dir: &str, locale: &str) -> Option<(Manifest, Messages)> {
        let root = Path::new(REAL).join(dir);
        if !root.is_dir() {
            eprintln!("skipping: {dir} not present");
            return None;
        }
        Some(Manifest::load(&|p: &str| std::fs::read(root.join(p)).ok(), locale).unwrap())
    }

    #[test]
    fn real_manifests() {
        if let Some((m, msgs)) = real_dir("x_ddkjiahejlhfcafbddmgiahcphecmpfh", "en-US") {
            assert_eq!(
                (m.name.as_str(), m.short_name.as_deref()),
                ("uBlock Origin Lite", Some("uBO Lite"))
            );
            assert_eq!(msgs.locale(), Some("en"));
            assert_eq!(m.manifest_version, 3);
            assert_eq!(
                m.background,
                Some(Background::ServiceWorker {
                    script: "/js/background.js".into(),
                    module: true
                })
            );
            assert!(
                m.dnr_rulesets
                    .iter()
                    .any(|r| r.id == "easylist" && r.enabled)
            );
            assert!(m.dnr_rulesets.iter().any(|r| !r.enabled));
            assert_eq!(m.host_permissions, ["<all_urls>"]);
            assert!(m.web_accessible_resources.iter().all(|w| w.use_dynamic_url));
            assert!(
                !m.commands["enter-zapper-mode"]
                    .description
                    .as_deref()
                    .unwrap()
                    .contains("__MSG_")
            );
        }
        if let Some((m, _)) = real_dir("x_nngceckbapebfimnlniiiahkandclblb", "en") {
            assert_eq!(m.name, "Bitwarden Password Manager");
            assert_eq!(m.host_permissions, ["https://*/*", "http://*/*"]);
            assert!(m.extension_pages_csp.unwrap().contains("wasm-unsafe-eval"));
        }
        if let Some((m, _)) = real_dir("x_nngceckbapebfimnlniiiahkandclblb", "de") {
            assert!(m.name.starts_with("Bitwarden"), "{}", m.name);
            assert!(!m.description.contains("__MSG_"));
        }
        if let Some((m, _)) = real_dir("x_eimadpbcbfnmbkopoojfekhnkhdbieeh", "en") {
            assert_eq!(m.name, "Dark Reader");
            assert!(!m.description.is_empty() && !m.description.contains("__MSG_"));
            assert_eq!(m.content_scripts[0].world, World::Main);
            assert_eq!(m.content_scripts[0].run_at, RunAt::DocumentStart);
            assert_eq!(m.content_scripts[2].run_at, RunAt::DocumentIdle);
            assert_eq!(m.options_page.as_deref(), Some("ui/popup/index.html"));
        }
        if let Some((m, _)) = real_dir("x_drx", "en") {
            assert_eq!((m.manifest_version, m.name.as_str()), (2, "Dark Reader"));
            assert_eq!(
                m.background,
                Some(Background::Page("background/index.html".into()))
            );
            assert_eq!(m.action_kind, ActionKind::BrowserAction);
            assert_eq!(m.host_permissions, ["<all_urls>"]);
            assert_eq!(m.gecko_id.as_deref(), Some("addon@darkreader.org"));
            assert_eq!(
                m.commands["toggle"].suggested_key_default.as_deref(),
                Some("Alt+Shift+D")
            );
        }
        if let Some((m, _)) = real_dir("x_ubo", "en") {
            assert_eq!(m.name, "uBlock Origin");
            assert_eq!(m.gecko_id.as_deref(), Some("uBlock0@raymondhill.net"));
            assert_eq!(
                (m.options_page.as_deref(), m.options_open_in_tab),
                (Some("dashboard.html"), true)
            );
            assert_eq!(
                m.web_accessible_resources[0].resources,
                ["/web_accessible_resources/*"]
            );
            assert_eq!(
                m.content_scripts[0].matches,
                ["http://*/*", "https://*/*", "file://*/*"]
            );
            assert!(m.permissions.contains(&"webRequestBlocking".to_string()));
            assert!(
                !m.commands["launch-logger"]
                    .description
                    .as_deref()
                    .unwrap()
                    .contains("__MSG_")
            );
        }
    }
}
