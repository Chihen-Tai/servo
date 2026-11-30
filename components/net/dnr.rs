/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
// Portions Copyright 2016-2020 The Chromium Authors. BSD-3-Clause; see LICENSE-CHROMIUM.

//! Chrome `declarativeNetRequest` rule matcher.
//!
//! Semantics follow Chromium's implementation (BSD-3-Clause, The Chromium Authors):
//! - urlFilter parsing: extensions/browser/api/declarative_net_request/indexed_rule.cc
//! - urlFilter matching: components/url_pattern_index/url_pattern.cc and fuzzy_pattern_matching.h
//! - domain lists: components/url_pattern_index/url_pattern_index.cc (longest-match include/exclude)
//! - priorities: extensions/browser/api/declarative_net_request/{composite_matcher,ruleset_manager}.cc
//! - redirect transforms: extensions/browser/api/declarative_net_request/ruleset_matcher_base.cc
//!   and flat_ruleset_indexer.cc

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::Arc;

use regex::bytes::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ResourceType {
    #[serde(rename = "main_frame")]
    MainFrame,
    #[serde(rename = "sub_frame")]
    SubFrame,
    Stylesheet,
    Script,
    Image,
    Font,
    Object,
    XmlHttpRequest,
    Ping,
    #[serde(rename = "csp_report")]
    CspReport,
    Media,
    WebSocket,
    WebTransport,
    WebBundle,
    Other,
}

impl ResourceType {
    fn bit(self) -> u16 {
        1 << self as u16
    }
}

const ALL_TYPES: u16 = (1 << (ResourceType::Other as u16 + 1)) - 1;
const FRAME_TYPES: u16 = 0b11;

pub struct RequestInfo<'a> {
    pub url: &'a Url,
    pub initiator: Option<&'a Url>,
    pub resource_type: ResourceType,
    pub method: &'a str,
    pub tab_id: Option<i64>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Rule {
    pub id: i64,
    #[serde(default = "default_priority")]
    pub priority: i64,
    pub condition: Condition,
    pub action: Action,
}

fn default_priority() -> i64 {
    1
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Condition {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url_filter: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub regex_filter: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_url_filter_case_sensitive: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initiator_domains: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excluded_initiator_domains: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_domains: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excluded_request_domains: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domains: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excluded_domains: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_domains: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excluded_top_domains: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource_types: Option<Vec<ResourceType>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excluded_resource_types: Option<Vec<ResourceType>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_methods: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excluded_request_methods: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tab_ids: Option<Vec<i64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excluded_tab_ids: Option<Vec<i64>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain_type: Option<DomainType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub response_headers: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub excluded_response_headers: Option<serde_json::Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DomainType {
    FirstParty,
    ThirdParty,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Action {
    #[serde(rename = "type")]
    pub kind: ActionType,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redirect: Option<Redirect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_headers: Option<Vec<HeaderOp>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_headers: Option<Vec<HeaderOp>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ActionType {
    Block,
    Redirect,
    Allow,
    UpgradeScheme,
    ModifyHeaders,
    AllowAllRequests,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Redirect {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extension_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transform: Option<UrlTransform>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub regex_substitution: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct UrlTransform {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheme: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query_transform: Option<QueryTransform>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fragment: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct QueryTransform {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remove_params: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub add_or_replace_params: Option<Vec<QueryKeyValue>>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryKeyValue {
    pub key: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace_only: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct HeaderOp {
    pub header: String,
    pub operation: HeaderOperation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum HeaderOperation {
    Append,
    Set,
    Remove,
}

pub struct ExtensionRules {
    pub ext_id: String,
    pub base_url: Url,
    pub rulesets: Vec<(String, Arc<Ruleset>)>,
}

/// Extensions in install order: later entries are more recently installed.
pub struct Engine {
    pub extensions: Vec<ExtensionRules>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MatchResult {
    pub ext_id: String,
    pub ruleset_id: String,
    pub rule_id: i64,
    pub action: Outcome,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    Block,
    Allow,
    /// The caller must remember this for the frame and treat its subresources as allowed
    /// (at this rule's priority) for this extension; this matcher keeps no frame state.
    AllowAllRequests,
    UpgradeScheme(Url),
    Redirect(Url),
    ModifyHeaders {
        request: Vec<HeaderOp>,
        response: Vec<HeaderOp>,
    },
}

// ---------------------------------------------------------------------------
// Compiled form

#[derive(Clone, Copy, PartialEq, Eq)]
enum Anchor {
    None,
    Boundary,
    Subdomain,
}

struct UrlFilter {
    left: Anchor,
    right: bool,
    /// Lowercased unless `case_sensitive`.
    pat: Box<str>,
    case_sensitive: bool,
}

enum Pattern {
    Any,
    Filter(UrlFilter),
    Regex(Regex),
}

enum Redir {
    Url(Url),
    ExtensionPath(Box<str>),
    Transform(Box<UrlTransform>),
    /// Replacement in `regex` crate syntax.
    RegexSub(Box<str>),
}

enum Act {
    Block,
    Allow,
    AllowAll,
    Upgrade,
    Redirect(Box<Redir>),
    Headers(Box<(Vec<HeaderOp>, Vec<HeaderOp>)>),
}

/// Sorted FNV hashes of lowercased domains (compared against `Ctx::host_keys`); a 64-bit
/// collision would only make one extension's rule match a wrong host.
type Domains = Option<Box<[u64]>>;

struct CompiledRule {
    id: i64,
    /// `(priority << 8) | action rank`, as Chromium's ComputeIndexedRulePriority.
    prio: u64,
    act: Act,
    pattern: Pattern,
    types: u16,
    methods: u16,
    party: Option<DomainType>,
    req_inc: Domains,
    req_exc: Domains,
    init_inc: Domains,
    init_exc: Domains,
    tabs_inc: Option<Box<[i64]>>,
    tabs_exc: Option<Box<[i64]>>,
}

/// Keys are already FNV hashes.
#[derive(Default)]
struct IdHasher(u64);
impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, _: &[u8]) {
        unreachable!()
    }
    fn write_u64(&mut self, n: u64) {
        self.0 = n
    }
}
/// Key -> rule indices, stored flat: most keys hold a single rule, and a Vec per key would
/// make the index several times larger.
#[derive(Default)]
struct Index {
    ranges: HashMap<u64, (u32, u32), BuildHasherDefault<IdHasher>>,
    rules: Vec<u32>,
}

impl Index {
    fn new(mut pairs: Vec<(u64, u32)>) -> Self {
        pairs.sort_unstable();
        let mut index = Index {
            rules: Vec::with_capacity(pairs.len()),
            ..Default::default()
        };
        for (key, rule) in pairs {
            let n = index.rules.len() as u32;
            index.ranges.entry(key).or_insert((n, n)).1 += 1;
            index.rules.push(rule);
        }
        index
    }

    fn get(&self, key: u64) -> &[u32] {
        self.ranges
            .get(&key)
            .map_or(&[], |&(a, b)| &self.rules[a as usize..b as usize])
    }
}

pub struct Ruleset {
    rules: Vec<CompiledRule>,
    by_host: Index,
    by_token: Index,
    by_initiator: Index,
    generic: Vec<u32>,
}

const fn fnv(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut i = 0;
    while i < bytes.len() {
        h = (h ^ bytes[i].to_ascii_lowercase() as u64).wrapping_mul(0x100_0000_01b3);
        i += 1;
    }
    h
}

fn is_token_char(c: u8) -> bool {
    c.is_ascii_alphanumeric()
}

const MIN_TOKEN: usize = 2;

/// Tokens present in most URLs; a rule is indexed under one only if it has no other.
const URL_COMMON_TOKENS: [u64; 4] = [fnv(b"http"), fnv(b"https"), fnv(b"www"), fnv(b"com")];

/// Hashes of `host` and each parent domain: a.b.com, b.com, com.
fn suffix_hashes(host: &str) -> Vec<u64> {
    let mut out = vec![fnv(host.as_bytes())];
    out.extend(
        host.match_indices('.')
            .map(|(i, _)| fnv(&host.as_bytes()[i + 1..])),
    );
    out
}

impl Ruleset {
    pub fn parse(json: &str) -> Result<(Ruleset, Vec<String>), String> {
        let values: Vec<serde_json::Value> =
            serde_json::from_str(json).map_err(|e| e.to_string())?;
        let mut warnings = Vec::new();
        let mut rules = Vec::with_capacity(values.len());
        for (i, v) in values.into_iter().enumerate() {
            match serde_json::from_value::<Rule>(v) {
                Ok(r) => rules.push(r),
                Err(e) => warnings.push(format!("rule at index {i}: {e}")),
            }
        }
        let (rs, more) = Ruleset::from_rules(rules);
        warnings.extend(more);
        Ok((rs, warnings))
    }

    pub fn from_rules(rules: Vec<Rule>) -> (Ruleset, Vec<String>) {
        let mut warnings = Vec::new();
        let mut compiled = Vec::with_capacity(rules.len());
        for r in rules {
            let id = r.id;
            match compile(r) {
                Ok(c) => compiled.push(c),
                Err(e) => warnings.push(format!("rule {id}: {e}")),
            }
        }

        // Index each rule under one key: a request domain, else its rarest complete urlFilter
        // token, else an initiator domain, else the always-checked generic list.
        let tokens: Vec<Vec<(u64, usize)>> = compiled
            .iter()
            .map(|r| match (&r.req_inc, &r.pattern) {
                (None, Pattern::Filter(f)) => safe_tokens(f),
                _ => Vec::new(),
            })
            .collect();
        let mut freq: HashMap<u64, u32, BuildHasherDefault<IdHasher>> = HashMap::default();
        for &(t, _) in tokens.iter().flatten() {
            *freq.entry(t).or_default() += 1;
        }
        let (mut by_host, mut by_token, mut by_initiator, mut generic) =
            (vec![], vec![], vec![], vec![]);
        for (i, r) in compiled.iter().enumerate() {
            let i = i as u32;
            if let Some(list) = &r.req_inc {
                by_host.extend(list.iter().map(|&d| (d, i)));
            } else if let Some(&(t, _)) = tokens[i as usize].iter().min_by_key(|&&(t, len)| {
                (
                    URL_COMMON_TOKENS.contains(&t),
                    len < 3,
                    freq[&t],
                    usize::MAX - len,
                )
            }) {
                by_token.push((t, i));
            } else if let Some(list) = &r.init_inc {
                by_initiator.extend(list.iter().map(|&d| (d, i)));
            } else {
                generic.push(i);
            }
        }
        let rs = Ruleset {
            rules: compiled,
            by_host: Index::new(by_host),
            by_token: Index::new(by_token),
            by_initiator: Index::new(by_initiator),
            generic,
        };
        (rs, warnings)
    }

    pub fn len(&self) -> usize {
        self.rules.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    fn for_each_candidate<'s>(&'s self, cx: &Ctx, mut f: impl FnMut(&'s CompiledRule)) {
        let mut visit = |index: &Index, keys: &[u64]| {
            for k in keys {
                for &i in index.get(*k) {
                    f(&self.rules[i as usize]);
                }
            }
        };
        visit(&self.by_host, &cx.host_keys);
        visit(&self.by_token, &cx.tokens);
        visit(&self.by_initiator, &cx.initiator_keys);
        for &i in &self.generic {
            f(&self.rules[i as usize]);
        }
    }
}

/// Complete tokens of the filter: runs of token chars whose both ends are fixed by a
/// non-token literal, `^`, or an anchor, so they must appear as whole tokens in a matching URL.
fn safe_tokens(f: &UrlFilter) -> Vec<(u64, usize)> {
    let p = f.pat.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < p.len() {
        if !is_token_char(p[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < p.len() && is_token_char(p[i]) {
            i += 1;
        }
        let left = if start == 0 {
            f.left != Anchor::None
        } else {
            p[start - 1] != b'*'
        };
        let right = if i == p.len() { f.right } else { p[i] != b'*' };
        if left && right && i - start >= MIN_TOKEN {
            out.push((fnv(&p[start..i]), i - start));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Rule compilation (validation follows Chromium's IndexedRule::CreateIndexedRule)

const REQUEST_METHODS: [&str; 9] = [
    "connect", "delete", "get", "head", "options", "patch", "post", "put", "other",
];

fn method_bit(m: &str) -> Option<u16> {
    REQUEST_METHODS
        .iter()
        .position(|x| x.eq_ignore_ascii_case(m))
        .map(|i| 1 << i)
}

// Chromium constants.h kDNRRequestHeaderAppendAllowList.
const APPEND_ALLOWED_REQUEST_HEADERS: [&str; 21] = [
    "accept",
    "accept-encoding",
    "accept-language",
    "access-control-request-headers",
    "cache-control",
    "connection",
    "content-language",
    "cookie",
    "forwarded",
    "if-match",
    "if-none-match",
    "keep-alive",
    "range",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "user-agent",
    "via",
    "want-digest",
    "x-forwarded-for",
];

// RE2 in Chrome is capped at 2 KiB (kRegexMaxMemKb); the regex crate measures its compiled
// program differently, so this is a looser equivalent sized so typical filter regexes fit.
const REGEX_SIZE_LIMIT: usize = 64 << 10;

fn build_regex(re: &str, case_sensitive: bool) -> Result<Regex, regex::Error> {
    // Latin-1/ASCII semantics like Chrome's RE2 options; URLs are ASCII.
    RegexBuilder::new(re)
        .unicode(false)
        .case_insensitive(!case_sensitive)
        .size_limit(REGEX_SIZE_LIMIT)
        .build()
}

/// Mirrors `chrome.declarativeNetRequest.isRegexSupported`; errors are Chrome's
/// UnsupportedRegexReason names.
pub fn is_regex_supported(regex: &str) -> Result<(), String> {
    match build_regex(regex, false) {
        Ok(_) if regex.is_ascii() => Ok(()),
        Err(regex::Error::CompiledTooBig(_)) => Err("memoryLimitExceeded".into()),
        _ => Err("syntaxError".into()),
    }
}

fn type_mask(types: &Option<Vec<ResourceType>>) -> u16 {
    types.iter().flatten().fold(0, |m, t| m | t.bit())
}

fn method_mask(methods: &Option<Vec<String>>) -> Result<u16, String> {
    methods.iter().flatten().try_fold(0, |m, s| {
        method_bit(s)
            .map(|b| m | b)
            .ok_or_else(|| format!("unknown request method {s:?}"))
    })
}

fn domains(list: Option<Vec<String>>) -> Result<Domains, String> {
    let Some(list) = list else { return Ok(None) };
    let mut out = Vec::with_capacity(list.len());
    for d in list {
        if !d.is_ascii() {
            return Err(format!("non-ASCII domain {d:?}"));
        }
        out.push(fnv(d.trim_end_matches('.').as_bytes()));
    }
    out.sort_unstable();
    out.dedup();
    Ok(Some(out.into_boxed_slice()))
}

fn non_empty<T>(name: &str, v: &Option<Vec<T>>) -> Result<(), String> {
    match v {
        Some(v) if v.is_empty() => Err(format!("{name} must not be empty")),
        _ => Ok(()),
    }
}

fn is_header_name(h: &str) -> bool {
    !h.is_empty()
        && h.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c))
}

fn check_headers(ops: &[HeaderOp], request: bool) -> Result<(), String> {
    if ops.is_empty() {
        return Err("empty header modification list".into());
    }
    for op in ops {
        if !is_header_name(&op.header) {
            return Err(format!("invalid header name {:?}", op.header));
        }
        if request
            && op.operation == HeaderOperation::Append
            && !APPEND_ALLOWED_REQUEST_HEADERS.contains(&op.header.to_ascii_lowercase().as_str())
        {
            return Err(format!("request header {:?} cannot be appended", op.header));
        }
        match (&op.value, op.operation) {
            (Some(v), _) if v.bytes().any(|c| matches!(c, b'\0' | b'\r' | b'\n')) => {
                return Err("invalid header value".into());
            },
            (Some(_), HeaderOperation::Remove) => return Err("remove must not have a value".into()),
            (None, HeaderOperation::Append | HeaderOperation::Set) => {
                return Err("append/set require a value".into());
            },
            _ => {},
        }
    }
    Ok(())
}

/// Converts an RE2 rewrite string (`\0`..`\9`, `\\`) to `regex` replacement syntax.
fn convert_substitution(sub: &str, groups: usize) -> Result<String, String> {
    let mut out = String::with_capacity(sub.len());
    let mut chars = sub.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => match chars.next() {
                Some('\\') => out.push('\\'),
                Some(d @ '0'..='9') if (d as usize - '0' as usize) < groups => {
                    out.push_str(&format!("${{{d}}}"))
                },
                _ => return Err("invalid regexSubstitution".into()),
            },
            '$' => out.push_str("$$"),
            c => out.push(c),
        }
    }
    Ok(out)
}

fn compile(r: Rule) -> Result<CompiledRule, String> {
    let Rule {
        id,
        priority,
        condition: c,
        action: a,
    } = r;
    if id < 1 {
        return Err("id must be >= 1".into());
    }
    if !(1..=i32::MAX as i64).contains(&priority) {
        return Err("priority must be >= 1".into());
    }
    // ponytail: responseHeaders matching needs an onHeadersReceived stage; add it when the
    // net layer evaluates rules a second time with response headers.
    if c.response_headers.is_some() || c.excluded_response_headers.is_some() {
        return Err("unsupported: responseHeaders condition".into());
    }
    if c.top_domains.is_some() || c.excluded_top_domains.is_some() {
        return Err("unsupported: topDomains condition".into());
    }
    non_empty("domains", &c.domains)?;
    non_empty("initiatorDomains", &c.initiator_domains)?;
    non_empty("requestDomains", &c.request_domains)?;
    non_empty("resourceTypes", &c.resource_types)?;
    non_empty("requestMethods", &c.request_methods)?;
    non_empty("tabIds", &c.tab_ids)?;
    if c.url_filter.is_some() && c.regex_filter.is_some() {
        return Err("urlFilter and regexFilter both specified".into());
    }
    if c.domains.is_some() && c.initiator_domains.is_some() {
        return Err("domains and initiatorDomains both specified".into());
    }
    if c.excluded_domains.is_some() && c.excluded_initiator_domains.is_some() {
        return Err("excludedDomains and excludedInitiatorDomains both specified".into());
    }

    let case_sensitive = c.is_url_filter_case_sensitive.unwrap_or(false);
    let pattern = if let Some(re) = &c.regex_filter {
        if re.is_empty() || !re.is_ascii() {
            return Err("regexFilter must be non-empty ASCII".into());
        }
        Pattern::Regex(build_regex(re, case_sensitive).map_err(|e| format!("regexFilter: {e}"))?)
    } else if let Some(f) = &c.url_filter {
        if f.is_empty() || !f.is_ascii() {
            return Err("urlFilter must be non-empty ASCII".into());
        }
        Pattern::Filter(parse_url_filter(f, case_sensitive)?)
    } else {
        Pattern::Any
    };

    let inc = type_mask(&c.resource_types);
    let exc = type_mask(&c.excluded_resource_types);
    if exc == ALL_TYPES {
        return Err("no applicable resource types".into());
    }
    if inc & exc != 0 {
        return Err("resource type both included and excluded".into());
    }
    if a.kind == ActionType::AllowAllRequests && (inc == 0 || inc & !FRAME_TYPES != 0) {
        return Err("allowAllRequests requires resourceTypes main_frame/sub_frame only".into());
    }
    let types = match (inc, exc) {
        (0, 0) => ALL_TYPES & !ResourceType::MainFrame.bit(),
        (0, e) => ALL_TYPES & !e,
        (i, _) => i,
    };
    let (inc, exc) = (
        method_mask(&c.request_methods)?,
        method_mask(&c.excluded_request_methods)?,
    );
    if inc & exc != 0 {
        return Err("request method both included and excluded".into());
    }
    let any_method = (1 << REQUEST_METHODS.len()) - 1;
    let methods = if inc != 0 { inc } else { any_method & !exc };

    let tabs_inc = c.tab_ids.map(Vec::into_boxed_slice);
    let mut tabs_exc = c.excluded_tab_ids.map(Vec::into_boxed_slice);
    if let (Some(i), Some(e)) = (&tabs_inc, &tabs_exc) {
        if i.iter().any(|t| e.contains(t)) {
            return Err("tab id both included and excluded".into());
        }
        tabs_exc = None;
    }

    let rank = match a.kind {
        ActionType::Allow => 5,
        ActionType::AllowAllRequests => 4,
        ActionType::Block => 3,
        ActionType::UpgradeScheme => 2,
        ActionType::Redirect => 1,
        ActionType::ModifyHeaders => 0,
    };
    let act = match a.kind {
        ActionType::Block => Act::Block,
        ActionType::Allow => Act::Allow,
        ActionType::AllowAllRequests => Act::AllowAll,
        ActionType::UpgradeScheme => Act::Upgrade,
        ActionType::Redirect => Act::Redirect(Box::new(compile_redirect(a.redirect, &pattern)?)),
        ActionType::ModifyHeaders => {
            if a.request_headers.is_none() && a.response_headers.is_none() {
                return Err("modifyHeaders without headers".into());
            }
            if let Some(h) = &a.request_headers {
                check_headers(h, true)?;
            }
            if let Some(h) = &a.response_headers {
                check_headers(h, false)?;
            }
            Act::Headers(Box::new((
                a.request_headers.unwrap_or_default(),
                a.response_headers.unwrap_or_default(),
            )))
        },
    };
    Ok(CompiledRule {
        id,
        prio: ((priority as u64) << 8) | rank,
        act,
        pattern,
        types,
        methods,
        party: c.domain_type,
        req_inc: domains(c.request_domains)?,
        req_exc: domains(c.excluded_request_domains)?,
        init_inc: domains(c.initiator_domains.or(c.domains))?,
        init_exc: domains(c.excluded_initiator_domains.or(c.excluded_domains))?,
        tabs_inc,
        tabs_exc,
    })
}

fn compile_redirect(r: Option<Redirect>, pattern: &Pattern) -> Result<Redir, String> {
    let r = r.ok_or("redirect action without redirect")?;
    if let Some(u) = r.url {
        let u = Url::parse(&u).map_err(|e| format!("redirect url: {e}"))?;
        if u.scheme() == "javascript" {
            return Err("javascript: redirect".into());
        }
        return Ok(Redir::Url(u));
    }
    if let Some(p) = r.extension_path {
        if !p.starts_with('/') {
            return Err("extensionPath must start with '/'".into());
        }
        return Ok(Redir::ExtensionPath(p.into()));
    }
    if let Some(t) = r.transform {
        if t.scheme
            .as_deref()
            .is_some_and(|s| !["http", "https", "ftp", "chrome-extension"].contains(&s))
        {
            return Err("invalid transform scheme".into());
        }
        if t.port
            .as_deref()
            .is_some_and(|p| !p.is_empty() && p.parse::<u16>().is_err())
        {
            return Err("invalid transform port".into());
        }
        if t.query
            .as_deref()
            .is_some_and(|q| !q.is_empty() && !q.starts_with('?'))
        {
            return Err("transform query must start with '?'".into());
        }
        if t.fragment
            .as_deref()
            .is_some_and(|f| !f.is_empty() && !f.starts_with('#'))
        {
            return Err("transform fragment must start with '#'".into());
        }
        if t.query.is_some() && t.query_transform.is_some() {
            return Err("transform query and queryTransform both specified".into());
        }
        return Ok(Redir::Transform(Box::new(t)));
    }
    if let Some(s) = r.regex_substitution {
        let Pattern::Regex(re) = pattern else {
            return Err("regexSubstitution requires regexFilter".into());
        };
        if s.is_empty() {
            return Err("empty regexSubstitution".into());
        }
        return Ok(Redir::RegexSub(
            convert_substitution(&s, re.captures_len())?.into(),
        ));
    }
    Err("invalid redirect".into())
}

/// Port of Chromium's UrlFilterParser (indexed_rule.cc).
fn parse_url_filter(f: &str, case_sensitive: bool) -> Result<UrlFilter, String> {
    let mut s = f;
    let left = if let Some(rest) = s.strip_prefix("||") {
        s = rest;
        Anchor::Subdomain
    } else if let Some(rest) = s.strip_prefix('|') {
        s = rest;
        Anchor::Boundary
    } else {
        Anchor::None
    };
    // A trailing '|' not consumed as left anchor is a right anchor unless it is at index 0.
    let right = s.ends_with('|') && f.len() > 1;
    if right {
        s = &s[..s.len() - 1];
    }
    if left == Anchor::Subdomain && s.starts_with('*') {
        return Err("invalid urlFilter: '||*'".into());
    }
    let pat = if case_sensitive {
        s.to_owned()
    } else {
        s.to_ascii_lowercase()
    };
    Ok(UrlFilter {
        left,
        right,
        pat: pat.into(),
        case_sensitive,
    })
}

// ---------------------------------------------------------------------------
// urlFilter matching: port of components/url_pattern_index/url_pattern.cc

fn is_separator(c: u8) -> bool {
    !(c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b'%')) && c.is_ascii()
}

fn fuzzy_eq(text: &str, pat: &str) -> bool {
    let (t, p) = (text.as_bytes(), pat.as_bytes());
    t.len() == p.len()
        && t.iter()
            .zip(p)
            .all(|(&t, &p)| t == p || (p == b'^' && is_separator(t)))
}

fn starts_with_fuzzy(text: &str, pat: &str) -> bool {
    text.len() >= pat.len() && fuzzy_eq(&text[..pat.len()], pat)
}

fn ends_with_fuzzy(text: &str, pat: &str) -> bool {
    text.len() >= pat.len() && fuzzy_eq(&text[text.len() - pat.len()..], pat)
}

fn find_fuzzy(text: &str, pat: &str, from: usize) -> Option<usize> {
    if from > text.len() || pat.len() > text.len() - from {
        return None;
    }
    // Haystacks are short URLs, so a first-byte scan beats str::find's Two-Way setup cost.
    let (t, p) = (text.as_bytes(), pat.as_bytes());
    let last = t.len() - p.len();
    match p.first() {
        Some(&first) if first != b'^' => {
            let mut i = from;
            while let Some(off) = t[i..=last].iter().position(|&c| c == first) {
                i += off;
                if fuzzy_eq(&text[i..i + p.len()], pat) {
                    return Some(i);
                }
                i += 1;
                if i > last {
                    break;
                }
            }
            None
        },
        _ => (from..=last).find(|&i| fuzzy_eq(&text[i..i + p.len()], pat)),
    }
}

fn is_subdomain_anchored(url: &str, host: (usize, usize), pos: usize) -> bool {
    pos == host.0 || (pos > host.0 && pos <= host.1 && url.as_bytes()[pos - 1] == b'.')
}

fn find_subdomain_anchored(url: &str, host: (usize, usize), pat: &str) -> Option<usize> {
    let candidate = &url[..(host.1 + pat.len()).min(url.len())];
    let mut pos = host.0;
    while pos <= host.1 {
        pos = find_fuzzy(candidate, pat, pos)?;
        if is_subdomain_anchored(url, host, pos) {
            return Some(pos);
        }
        pos += url.get(pos..host.1)?.find('.')? + 1;
    }
    None
}

fn match_anchored(left: Anchor, right: bool, text: &str, host: (usize, usize), pat: &str) -> bool {
    match (left, right) {
        (Anchor::None, false) => find_fuzzy(text, pat, 0).is_some(),
        (Anchor::None, true) => ends_with_fuzzy(text, pat),
        (Anchor::Boundary, false) => starts_with_fuzzy(text, pat),
        (Anchor::Boundary, true) => text.len() == pat.len() && fuzzy_eq(text, pat),
        (Anchor::Subdomain, false) => {
            host.1 > host.0 && find_subdomain_anchored(text, host, pat).is_some()
        },
        (Anchor::Subdomain, true) => {
            host.1 > host.0
                && text.len() >= pat.len()
                && is_subdomain_anchored(text, host, text.len() - pat.len())
                && ends_with_fuzzy(text, pat)
        },
    }
}

/// A trailing '^' also matches the end of the URL.
fn match_last(left: Anchor, right: bool, text: &str, host: (usize, usize), pat: &str) -> bool {
    match_anchored(left, right, text, host, pat)
        || pat
            .strip_suffix('^')
            .is_some_and(|p| match_anchored(left, true, text, host, p))
}

impl UrlFilter {
    fn matches(&self, url: &str, host: (usize, usize)) -> bool {
        let pat = &*self.pat;
        if !pat.contains('*') {
            return match_last(self.left, self.right, url, host, pat);
        }
        let left = if pat.starts_with('*') {
            Anchor::None
        } else {
            self.left
        };
        let right = self.right && !pat.ends_with('*');
        let mut subs = pat.split('*').filter(|s| !s.is_empty()).peekable();
        let Some(first) = subs.next() else {
            return left == Anchor::None || !right;
        };
        if subs.peek().is_none() {
            return match_last(left, right, url, host, first);
        }
        let mut text = url;
        let mut cur = match left {
            Anchor::Boundary => {
                if !starts_with_fuzzy(url, first) {
                    return false;
                }
                text = &url[first.len()..];
                subs.next().unwrap()
            },
            Anchor::Subdomain => {
                if host.1 <= host.0 {
                    return false;
                }
                let Some(pos) = find_subdomain_anchored(url, host, first) else {
                    return false;
                };
                text = &url[pos + first.len()..];
                subs.next().unwrap()
            },
            Anchor::None => first,
        };
        for next in subs {
            let Some(pos) = find_fuzzy(text, cur, 0) else {
                return false;
            };
            text = &text[pos + cur.len()..];
            cur = next;
        }
        match_last(Anchor::None, right, text, (0, 0), cur)
    }
}

// ---------------------------------------------------------------------------
// Evaluation

struct Ctx<'a> {
    url: &'a Url,
    spec: &'a str,
    lower: Cow<'a, str>,
    host_range: (usize, usize),
    initiator: Option<&'a Url>,
    resource_type: ResourceType,
    method: u16,
    tab: i64,
    third_party: Cell<Option<bool>>,
    host_keys: Vec<u64>,
    initiator_keys: Vec<u64>,
    tokens: Vec<u64>,
}

fn offset_in(outer: &str, inner: &str) -> usize {
    inner.as_ptr() as usize - outer.as_ptr() as usize
}

fn trim_dots(h: &str) -> &str {
    let t = h.trim_end_matches('.');
    if t.is_empty() { h } else { t }
}

/// Registrable domain (eTLD+1) via the public suffix list adblock-rust embeds (`addr`/`psl`);
/// falls back to the whole host for IPs and hosts without one.
fn site(u: &Url) -> Option<String> {
    u.host_str()?;
    adblock::url_parser::parse_url(u.as_str()).map(|p| p.domain().to_owned())
}

impl<'a> Ctx<'a> {
    fn new(req: &RequestInfo<'a>) -> Self {
        let full = req.url.as_str();
        let spec = match req.url.fragment() {
            Some(f) => &full[..offset_in(full, f) - 1],
            None => full,
        };
        let lower = if spec.bytes().any(|c| c.is_ascii_uppercase()) {
            Cow::Owned(spec.to_ascii_lowercase())
        } else {
            Cow::Borrowed(spec)
        };
        let (host, host_range) = match req.url.host_str() {
            Some(h) => (
                trim_dots(h),
                (offset_in(full, h), offset_in(full, h) + h.len()),
            ),
            None => ("", (0, 0)),
        };
        let initiator_host = req.initiator.and_then(Url::host_str).map(trim_dots);
        let mut tokens = Vec::new();
        for t in lower
            .as_bytes()
            .split(|&c| !is_token_char(c))
            .filter(|t| t.len() >= MIN_TOKEN)
        {
            let h = fnv(t);
            if !tokens.contains(&h) {
                tokens.push(h);
            }
        }
        Ctx {
            url: req.url,
            spec,
            lower,
            host_range,
            initiator: req.initiator,
            resource_type: req.resource_type,
            method: method_bit(req.method).unwrap_or(1 << 8),
            tab: req.tab_id.unwrap_or(-1),
            third_party: Cell::new(None),
            host_keys: if host.is_empty() {
                Vec::new()
            } else {
                suffix_hashes(host)
            },
            initiator_keys: initiator_host.map(suffix_hashes).unwrap_or_default(),
            tokens,
        }
    }

    /// Chrome treats requests without an initiator (opaque origin) as third-party.
    fn is_third_party(&self) -> bool {
        if let Some(v) = self.third_party.get() {
            return v;
        }
        let v = match self.initiator {
            Some(i) => match (site(self.url), site(i)) {
                (Some(a), Some(b)) => a != b,
                _ => true,
            },
            None => true,
        };
        self.third_party.set(Some(v));
        v
    }
}

/// How specific the longest of a host and its parent domains (`keys`, longest first) found in
/// `list` is: higher is longer, 0 is no match.
fn specificity(keys: &[u64], list: &[u64]) -> usize {
    keys.iter()
        .position(|k| list.binary_search(k).is_ok())
        .map_or(0, |i| keys.len() - i)
}

/// Chromium's DoesHostMatchDomainLists: an exclusion wins only if at least as specific.
fn domain_lists_match(keys: &[u64], inc: &Domains, exc: &Domains) -> bool {
    if keys.is_empty() {
        return inc.is_none();
    }
    let inc = inc.as_ref().map_or(1, |l| specificity(keys, l));
    inc > 0 && exc.as_ref().is_none_or(|l| specificity(keys, l) < inc)
}

impl CompiledRule {
    fn matches(&self, cx: &Ctx) -> bool {
        self.types & cx.resource_type.bit() != 0
            && self.methods & cx.method != 0
            && self.tabs_inc.as_ref().is_none_or(|t| t.contains(&cx.tab))
            && self.tabs_exc.as_ref().is_none_or(|t| !t.contains(&cx.tab))
            && domain_lists_match(&cx.host_keys, &self.req_inc, &self.req_exc)
            && domain_lists_match(&cx.initiator_keys, &self.init_inc, &self.init_exc)
            && match &self.pattern {
                Pattern::Any => true,
                Pattern::Filter(f) => f.matches(
                    if f.case_sensitive { cx.spec } else { &cx.lower },
                    cx.host_range,
                ),
                Pattern::Regex(re) => re.is_match(cx.spec.as_bytes()),
            }
            && self
                .party
                .is_none_or(|p| (p == DomainType::ThirdParty) == cx.is_third_party())
    }

    /// None when the action is a no-op for this request.
    fn outcome(&self, cx: &Ctx, base_url: &Url) -> Option<Outcome> {
        let redirect = match &self.act {
            Act::Block => return Some(Outcome::Block),
            Act::Allow => return Some(Outcome::Allow),
            Act::AllowAll => return Some(Outcome::AllowAllRequests),
            Act::Headers(h) => {
                return Some(Outcome::ModifyHeaders {
                    request: h.0.clone(),
                    response: h.1.clone(),
                });
            },
            Act::Upgrade => {
                let scheme = match cx.url.scheme() {
                    "http" | "ftp" => "https",
                    "ws" => "wss",
                    _ => return None,
                };
                return replace_scheme(cx.url, scheme).map(Outcome::UpgradeScheme);
            },
            Act::Redirect(r) => r,
        };
        if matches!(
            cx.resource_type,
            ResourceType::WebSocket | ResourceType::WebTransport
        ) {
            return None;
        }
        let url = match &**redirect {
            Redir::Url(u) => u.clone(),
            Redir::ExtensionPath(p) => base_url.join(p).ok()?,
            Redir::Transform(t) => transform(cx.url, t)?,
            Redir::RegexSub(sub) => {
                let Pattern::Regex(re) = &self.pattern else {
                    return None;
                };
                let out = re.replace(cx.spec.as_bytes(), sub.as_bytes());
                Url::parse(std::str::from_utf8(&out).ok()?).ok()?
            },
        };
        (url != *cx.url).then_some(Outcome::Redirect(url))
    }
}

fn replace_scheme(u: &Url, scheme: &str) -> Option<Url> {
    Url::parse(&format!("{scheme}{}", &u.as_str()[u.scheme().len()..])).ok()
}

/// Port of Chromium's GetTransformedURL (ruleset_matcher_base.cc).
fn transform(url: &Url, t: &UrlTransform) -> Option<Url> {
    let mut u = match &t.scheme {
        Some(s) => replace_scheme(url, s)?,
        None => url.clone(),
    };
    if let Some(h) = &t.host {
        u.set_host(Some(h)).ok()?;
    }
    if let Some(p) = &t.port {
        u.set_port(if p.is_empty() {
            None
        } else {
            Some(p.parse().ok()?)
        })
        .ok()?;
    }
    if let Some(p) = &t.path {
        u.set_path(p);
    }
    if let Some(q) = &t.query {
        u.set_query(q.strip_prefix('?'));
    } else if let Some(qt) = &t.query_transform
        && let Some(q) = transform_query(u.query().unwrap_or(""), qt)
    {
        u.set_query(Some(&q).filter(|q| !q.is_empty()).map(|q| q.as_str()));
    }
    if let Some(f) = &t.fragment {
        u.set_fragment(f.strip_prefix('#'));
    }
    if let Some(n) = &t.username {
        u.set_username(n).ok()?;
    }
    if let Some(p) = &t.password {
        u.set_password(Some(p)).ok()?;
    }
    Some(u)
}

/// Chromium base::EscapeQueryParamValue(use_plus = true).
fn escape_query_param(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b' ' => out.push('+'),
            b if b.is_ascii_alphanumeric() || b"!'()*-._~".contains(&b) => out.push(b as char),
            b => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Port of Chromium's GetModifiedQuery; None when the query is unchanged.
fn transform_query(query: &str, qt: &QueryTransform) -> Option<String> {
    let remove: Vec<String> = qt
        .remove_params
        .iter()
        .flatten()
        .map(|p| escape_query_param(p))
        .collect();
    let mut replace: Vec<(String, String, bool)> = qt
        .add_or_replace_params
        .iter()
        .flatten()
        .map(|kv| {
            (
                escape_query_param(&kv.key),
                escape_query_param(&kv.value),
                kv.replace_only.unwrap_or(false),
            )
        })
        .collect();
    let mut parts = Vec::new();
    let mut changed = false;
    for part in query.split('&').filter(|p| !p.is_empty()) {
        let (key, value) = part.split_once('=').unwrap_or((part, ""));
        if remove.iter().any(|r| r == key) {
            changed = true;
        } else if let Some(i) = replace.iter().position(|(k, ..)| k == key) {
            let (k, v, _) = replace.remove(i);
            parts.push(format!("{k}={v}"));
            changed = true;
        } else {
            parts.push(format!("{key}={value}"));
        }
    }
    for (k, v, replace_only) in replace {
        if !replace_only {
            parts.push(format!("{k}={v}"));
            changed = true;
        }
    }
    changed.then(|| parts.join("&"))
}

/// Per-extension result: decisive action (if any) and the modifyHeaders actions that beat
/// the extension's highest matching allow rule, highest priority first.
fn evaluate_extension(ext: &ExtensionRules, cx: &Ctx) -> (Option<MatchResult>, Vec<MatchResult>) {
    let mut best: Option<(u64, &str, i64, Outcome)> = None;
    let mut max_allow = 0;
    let mut headers: Vec<(u64, &str, &CompiledRule)> = Vec::new();
    for (ruleset_id, rs) in &ext.rulesets {
        let mut top: Option<&CompiledRule> = None;
        rs.for_each_candidate(cx, |rule| {
            if !rule.matches(cx) {
                return;
            }
            match rule.act {
                Act::Headers(..) => return headers.push((rule.prio, ruleset_id, rule)),
                Act::Allow | Act::AllowAll => max_allow = max_allow.max(rule.prio),
                _ => {},
            }
            if top.is_none_or(|t| rule.prio > t.prio) {
                top = Some(rule);
            }
        });
        // As in Chromium, a ruleset's top rule decides even when its action is a no-op.
        if let Some(rule) = top.filter(|r| best.as_ref().is_none_or(|b| r.prio > b.0))
            && let Some(o) = rule.outcome(cx, &ext.base_url)
        {
            best = Some((rule.prio, ruleset_id, rule.id, o));
        }
    }
    let result = |ruleset_id: &str, rule_id, action| MatchResult {
        ext_id: ext.ext_id.clone(),
        ruleset_id: ruleset_id.to_owned(),
        rule_id,
        action,
    };
    headers.retain(|h| h.0 > max_allow);
    // A rule listing nested request domains (b.com, a.b.com) is indexed, and visited, twice.
    headers.sort_by_key(|&(prio, _, rule)| (std::cmp::Reverse(prio), rule as *const CompiledRule));
    headers.dedup_by_key(|h| h.2 as *const CompiledRule);
    let headers = headers
        .into_iter()
        .filter_map(|(_, rs, rule)| Some(result(rs, rule.id, rule.outcome(cx, &ext.base_url)?)))
        .collect();
    (best.map(|(_, rs, id, o)| result(rs, id, o)), headers)
}

impl Engine {
    /// The decisive result first (block, allow, allowAllRequests, redirect, upgradeScheme),
    /// then applicable modifyHeaders results. Block/redirect/upgrade end evaluation.
    pub fn evaluate(&self, req: &RequestInfo) -> Vec<MatchResult> {
        // Chrome never lets extensions intercept extension resources.
        if req.url.scheme() == "chrome-extension" {
            return Vec::new();
        }
        let cx = Ctx::new(req);
        let cross_rank = |o: &Outcome| match o {
            Outcome::Block => 3,
            Outcome::Redirect(_) | Outcome::UpgradeScheme(_) => 2,
            _ => 1,
        };
        let mut decisive: Option<MatchResult> = None;
        let mut headers = Vec::new();
        // Most recently installed first; it wins ties.
        for ext in self.extensions.iter().rev() {
            let (best, h) = evaluate_extension(ext, &cx);
            if let Some(b) = best
                && decisive
                    .as_ref()
                    .is_none_or(|d| cross_rank(&b.action) > cross_rank(&d.action))
            {
                decisive = Some(b);
            }
            headers.extend(h);
        }
        match decisive {
            Some(d) if cross_rank(&d.action) > 1 => vec![d],
            d => d.into_iter().chain(headers).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "chrome-extension://ext/";

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn ruleset(json: &str) -> Arc<Ruleset> {
        let (rs, warnings) = Ruleset::parse(json).unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        Arc::new(rs)
    }

    fn ext(id: &str, json: &str) -> ExtensionRules {
        ExtensionRules {
            ext_id: id.into(),
            base_url: url(&format!("chrome-extension://{id}/")),
            rulesets: vec![("r".into(), ruleset(json))],
        }
    }

    fn engine(json: &str) -> Engine {
        Engine {
            extensions: vec![ext("ext", json)],
        }
    }

    fn eval_full(
        e: &Engine,
        u: &str,
        initiator: Option<&str>,
        resource_type: ResourceType,
        method: &str,
        tab_id: Option<i64>,
    ) -> Vec<MatchResult> {
        let (u, i) = (url(u), initiator.map(url));
        e.evaluate(&RequestInfo {
            url: &u,
            initiator: i.as_ref(),
            resource_type,
            method,
            tab_id,
        })
    }

    fn eval(e: &Engine, u: &str, initiator: Option<&str>, t: ResourceType) -> Vec<MatchResult> {
        eval_full(e, u, initiator, t, "GET", None)
    }

    /// (rule id, outcome) pairs.
    fn ids(r: Vec<MatchResult>) -> Vec<(i64, Outcome)> {
        r.into_iter().map(|m| (m.rule_id, m.action)).collect()
    }

    fn filter_matches(filter: &str, case_sensitive: bool, u: &str) -> bool {
        let e = engine(&format!(
            r#"[{{"id":1,"action":{{"type":"block"}},"condition":{{"urlFilter":{},"isUrlFilterCaseSensitive":{case_sensitive}}}}}]"#,
            serde_json::to_string(filter).unwrap()
        ));
        !eval(&e, u, None, ResourceType::Script).is_empty()
    }

    #[test]
    fn url_filter_syntax() {
        let yes = |f, u| assert!(filter_matches(f, false, u), "{f} should match {u}");
        let no = |f, u| assert!(!filter_matches(f, false, u), "{f} should not match {u}");
        yes("||example.com^", "https://example.com/");
        yes("||example.com^", "https://sub.example.com/x");
        yes("||example.com^", "https://example.com:8080/");
        no("||example.com^", "https://notexample.com/");
        no("||example.com^", "https://example.com.evil.net/");
        no("||example.com^", "https://evil.net/?u=example.com/");
        yes("||example.com/ads", "https://a.example.com/ads/1.js");
        yes("|https://a.com/x|", "https://a.com/x");
        no("|https://a.com/x|", "https://a.com/x/y");
        no("|a.com", "https://a.com/");
        yes("ads*banner", "https://x.com/ads/123/banner.png");
        no("ads*banner", "https://x.com/banner/ads");
        yes("/ad^", "https://x.com/ad?x=1");
        yes("/ad^", "https://x.com/ad");
        no("/ad^", "https://x.com/ads");
        no("/ad^", "https://x.com/ad.js");
        yes("/a^^", "https://x.com/a//");
        no("/a^^", "https://x.com/a");
        yes(".js|", "https://x.com/app.js");
        no(".js|", "https://x.com/app.js?v=1");
        yes("*", "https://x.com/");
        yes("^ad_slot=", "https://x.com/p?q=1&ad_slot=2");
        no("^ad_slot=", "https://x.com/p?bad_slot=2");
        // Fragment is not part of the matched URL.
        no("frag", "https://x.com/p#frag");
        yes("ABC", "https://x.com/abc");
        assert!(filter_matches("ABC", true, "https://x.com/ABC"));
        assert!(!filter_matches("ABC", true, "https://x.com/abc"));
        assert!(!filter_matches("abc", true, "https://x.com/ABC"));
        let (_, w) = Ruleset::parse(
            r#"[{"id":1,"action":{"type":"block"},"condition":{"urlFilter":"||*x"}}]"#,
        )
        .unwrap();
        assert_eq!(w.len(), 1);
    }

    #[test]
    fn request_domains() {
        let e = engine(
            r#"[{"id":1,"action":{"type":"block"},"condition":{"requestDomains":["b.com","x.y.b.com"],"excludedRequestDomains":["y.b.com"]}},
                {"id":2,"action":{"type":"block"},"condition":{"requestDomains":["1.2.3.4","org"]}}]"#,
        );
        let hit = |u| {
            eval(&e, u, None, ResourceType::Image)
                .first()
                .map(|m| m.rule_id)
        };
        assert_eq!(hit("https://b.com/"), Some(1));
        assert_eq!(hit("https://a.b.com/"), Some(1));
        assert_eq!(hit("https://ab.com/"), None);
        assert_eq!(hit("https://y.b.com/"), None);
        assert_eq!(hit("https://z.y.b.com/"), None);
        // The more specific inclusion beats the exclusion.
        assert_eq!(hit("https://q.x.y.b.com/"), Some(1));
        assert_eq!(hit("http://1.2.3.4/x"), Some(2));
        assert_eq!(hit("https://wikipedia.org/"), Some(2));
    }

    #[test]
    fn initiator_conditions() {
        let e = engine(
            r#"[{"id":1,"action":{"type":"block"},"condition":{"urlFilter":"one","initiatorDomains":["site.com"]}},
                {"id":2,"action":{"type":"block"},"condition":{"urlFilter":"two","excludedInitiatorDomains":["site.com"]}},
                {"id":3,"action":{"type":"block"},"condition":{"urlFilter":"three","domains":["site.com"]}}]"#,
        );
        let hit = |u, i| !eval(&e, u, i, ResourceType::Script).is_empty();
        assert!(hit(
            "https://cdn.net/one",
            Some("https://www.site.com/page")
        ));
        assert!(!hit("https://cdn.net/one", Some("https://other.com/")));
        assert!(!hit("https://cdn.net/one", None));
        assert!(!hit("https://cdn.net/two", Some("https://site.com/")));
        assert!(hit("https://cdn.net/two", Some("https://other.com/")));
        assert!(hit("https://cdn.net/two", None));
        assert!(hit("https://cdn.net/three", Some("https://a.site.com/")));
    }

    #[test]
    fn domain_type() {
        let e = engine(
            r#"[{"id":1,"action":{"type":"block"},"condition":{"urlFilter":"third","domainType":"thirdParty"}},
                {"id":2,"action":{"type":"block"},"condition":{"urlFilter":"first","domainType":"firstParty"}}]"#,
        );
        let hit = |u, i| !eval(&e, u, i, ResourceType::Script).is_empty();
        assert!(!hit(
            "https://cdn.site.co.uk/third",
            Some("https://www.site.co.uk/")
        ));
        assert!(hit(
            "https://cdn.other.co.uk/third",
            Some("https://www.site.co.uk/")
        ));
        assert!(hit("https://cdn.net/third", None));
        assert!(hit(
            "https://a.example.com/first",
            Some("http://example.com/")
        ));
        assert!(!hit(
            "https://a.github.io/first",
            Some("https://b.github.io/")
        ));
        assert!(hit("http://10.0.0.1/first", Some("http://10.0.0.1:8080/")));
    }

    #[test]
    fn resource_types_and_methods_and_tabs() {
        let e = engine(
            r#"[{"id":1,"action":{"type":"block"},"condition":{"urlFilter":"any"}},
                {"id":2,"action":{"type":"block"},"condition":{"urlFilter":"notscript","excludedResourceTypes":["script"]}},
                {"id":3,"action":{"type":"block"},"condition":{"urlFilter":"post","requestMethods":["post"]}},
                {"id":4,"action":{"type":"block"},"condition":{"urlFilter":"tab","tabIds":[7]}},
                {"id":5,"action":{"type":"block"},"condition":{"urlFilter":"xhr","resourceTypes":["xmlhttprequest","websocket"]}}]"#,
        );
        let hit = |u, t, m, tab| !eval_full(&e, u, None, t, m, tab).is_empty();
        use ResourceType::*;
        assert!(!hit("https://x.com/any", MainFrame, "GET", None));
        assert!(hit("https://x.com/any", SubFrame, "GET", None));
        assert!(hit("https://x.com/notscript", MainFrame, "GET", None));
        assert!(!hit("https://x.com/notscript", Script, "GET", None));
        assert!(hit("https://x.com/post", Script, "POST", None));
        assert!(!hit("https://x.com/post", Script, "GET", None));
        assert!(hit("https://x.com/tab", Script, "GET", Some(7)));
        assert!(!hit("https://x.com/tab", Script, "GET", None));
        assert!(hit("https://x.com/xhr", XmlHttpRequest, "GET", None));
        assert!(hit("wss://x.com/xhr", WebSocket, "GET", None));
        assert!(!hit("https://x.com/xhr", Image, "GET", None));
    }

    #[test]
    fn priority_and_tie_break() {
        let rules = |a: &str, pa: i64, b: &str, pb: i64| {
            let action = |t: &str| match t {
                "redirect" => {
                    r#"{"type":"redirect","redirect":{"url":"https://r.com/"}}"#.to_string()
                },
                t => format!(r#"{{"type":"{t}"}}"#),
            };
            engine(&format!(
                r#"[{{"id":1,"priority":{pa},"action":{},"condition":{{"urlFilter":"x","resourceTypes":["main_frame","sub_frame"]}}}},
                    {{"id":2,"priority":{pb},"action":{},"condition":{{"urlFilter":"x","resourceTypes":["main_frame","sub_frame"]}}}}]"#,
                action(a),
                action(b)
            ))
        };
        let winner =
            |e: &Engine| eval(e, "http://a.com/x", None, ResourceType::MainFrame)[0].rule_id;
        assert_eq!(winner(&rules("block", 1, "allow", 1)), 2);
        assert_eq!(winner(&rules("block", 2, "allow", 1)), 1);
        assert_eq!(winner(&rules("redirect", 1, "block", 1)), 2);
        assert_eq!(winner(&rules("redirect", 1, "upgradeScheme", 1)), 2);
        assert_eq!(winner(&rules("block", 1, "allowAllRequests", 1)), 2);
        assert_eq!(winner(&rules("allowAllRequests", 1, "allow", 1)), 2);
        assert_eq!(winner(&rules("redirect", 5, "allow", 4)), 1);
        let e = rules("upgradeScheme", 1, "block", 1);
        assert_eq!(
            ids(eval(&e, "http://a.com/x", None, ResourceType::SubFrame)),
            vec![(2, Outcome::Block)]
        );
        let e = rules("upgradeScheme", 2, "block", 1);
        assert_eq!(
            ids(eval(&e, "http://a.com/x", None, ResourceType::SubFrame)),
            vec![(1, Outcome::UpgradeScheme(url("https://a.com/x")))]
        );
        // Not upgradeable: the top rule is a no-op and still masks the lower block (Chromium).
        assert!(eval(&e, "https://a.com/x", None, ResourceType::SubFrame).is_empty());
    }

    #[test]
    fn modify_headers() {
        let e = engine(
            r#"[{"id":1,"priority":2,"action":{"type":"allow"},"condition":{"urlFilter":"x"}},
                {"id":2,"priority":2,"action":{"type":"modifyHeaders","responseHeaders":[{"header":"x-a","operation":"set","value":"1"}]},"condition":{"urlFilter":"x"}},
                {"id":3,"priority":3,"action":{"type":"modifyHeaders","requestHeaders":[{"header":"cookie","operation":"remove"}]},"condition":{"urlFilter":"x"}},
                {"id":4,"priority":9,"action":{"type":"modifyHeaders","responseHeaders":[{"header":"csp","operation":"append","value":"a"}]},"condition":{"urlFilter":"x"}},
                {"id":5,"priority":5,"action":{"type":"block"},"condition":{"urlFilter":"blocked"}}]"#,
        );
        let r = eval(&e, "https://a.com/x", None, ResourceType::Script);
        assert_eq!(
            r.iter().map(|m| m.rule_id).collect::<Vec<_>>(),
            vec![1, 4, 3]
        );
        assert_eq!(r[0].action, Outcome::Allow);
        assert_eq!(
            r[2].action,
            Outcome::ModifyHeaders {
                request: vec![HeaderOp {
                    header: "cookie".into(),
                    operation: HeaderOperation::Remove,
                    value: None
                }],
                response: vec![],
            }
        );
        let r = eval(&e, "https://a.com/x/blocked", None, ResourceType::Script);
        assert_eq!(ids(r), vec![(5, Outcome::Block)]);
        let (_, w) = Ruleset::parse(
            r#"[{"id":1,"action":{"type":"modifyHeaders","requestHeaders":[{"header":"x-foo","operation":"append","value":"1"}]},"condition":{}},
                {"id":2,"action":{"type":"modifyHeaders","requestHeaders":[{"header":"x-foo","operation":"set"}]},"condition":{}},
                {"id":3,"action":{"type":"modifyHeaders"},"condition":{}}]"#,
        )
        .unwrap();
        assert_eq!(w.len(), 3, "{w:?}");
    }

    #[test]
    fn allow_all_requests() {
        let (rs, w) = Ruleset::parse(
            r#"[{"id":1,"action":{"type":"allowAllRequests"},"condition":{"urlFilter":"x"}},
                {"id":2,"action":{"type":"allowAllRequests"},"condition":{"urlFilter":"x","resourceTypes":["main_frame","script"]}},
                {"id":3,"action":{"type":"allowAllRequests"},"condition":{"urlFilter":"||a.com^","resourceTypes":["main_frame","sub_frame"]}},
                {"id":4,"action":{"type":"block"},"condition":{"urlFilter":"||a.com^","resourceTypes":["main_frame"]}}]"#,
        )
        .unwrap();
        assert_eq!((rs.len(), w.len()), (2, 2));
        let e = Engine {
            extensions: vec![ExtensionRules {
                ext_id: "e".into(),
                base_url: url(BASE),
                rulesets: vec![("r".into(), Arc::new(rs))],
            }],
        };
        assert_eq!(
            ids(eval(&e, "https://a.com/", None, ResourceType::MainFrame)),
            vec![(3, Outcome::AllowAllRequests)]
        );
    }

    #[test]
    fn redirects() {
        let e = engine(
            r#"[{"id":1,"action":{"type":"redirect","redirect":{"extensionPath":"/war/noop.js"}},"condition":{"urlFilter":"||ads.com^"}},
                {"id":2,"action":{"type":"redirect","redirect":{"transform":{"queryTransform":{"removeParams":["utm_source","utm_medium"]}}}},"condition":{"urlFilter":"utm_"}},
                {"id":3,"action":{"type":"redirect","redirect":{"regexSubstitution":"https://\\1.org/\\2?from=\\\\"}},"condition":{"regexFilter":"^https://www\\.([a-z]+)\\.com/(.*)$"}},
                {"id":4,"action":{"type":"redirect","redirect":{"transform":{"scheme":"https","host":"new.net","port":"8443","path":"/p","queryTransform":{"addOrReplaceParams":[{"key":"a","value":"x y"},{"key":"b","value":"2","replaceOnly":true}]}}}},"condition":{"urlFilter":"||move.me^"}},
                {"id":5,"action":{"type":"redirect","redirect":{"transform":{"query":""}}},"condition":{"requestDomains":["strip.me"]}}]"#,
        );
        let redirect = |u: &str| match eval(&e, u, None, ResourceType::Script)
            .pop()
            .map(|m| m.action)
        {
            Some(Outcome::Redirect(u)) => Some(u.to_string()),
            None => None,
            o => panic!("{o:?}"),
        };
        assert_eq!(
            redirect("https://ads.com/a.js").as_deref(),
            Some("chrome-extension://ext/war/noop.js")
        );
        assert_eq!(
            redirect("https://x.com/p?utm_source=a&id=1&utm_medium=b#f").as_deref(),
            Some("https://x.com/p?id=1#f")
        );
        assert_eq!(
            redirect("https://x.com/p?utm_source=a").as_deref(),
            Some("https://x.com/p")
        );
        assert_eq!(redirect("https://x.com/utm_/p?id=1"), None);
        assert_eq!(
            redirect("https://www.abc.com/x/y").as_deref(),
            Some("https://abc.org/x/y?from=\\")
        );
        assert_eq!(
            redirect("http://move.me/old?b=1&c=3").as_deref(),
            Some("https://new.net:8443/p?b=2&c=3&a=x+y")
        );
        assert_eq!(
            redirect("https://strip.me/x?y=1").as_deref(),
            Some("https://strip.me/x")
        );
        assert_eq!(redirect("https://strip.me/x"), None);
        assert!(eval(&e, "wss://ads.com/a", None, ResourceType::WebSocket).is_empty());
        let (_, w) = Ruleset::parse(
            r#"[{"id":1,"action":{"type":"redirect","redirect":{"extensionPath":"noslash"}},"condition":{}},
                {"id":2,"action":{"type":"redirect","redirect":{"regexSubstitution":"\\1"}},"condition":{"urlFilter":"x"}},
                {"id":3,"action":{"type":"redirect","redirect":{"regexSubstitution":"\\2"}},"condition":{"regexFilter":"(a)"}},
                {"id":4,"action":{"type":"redirect","redirect":{"url":"javascript:alert(1)"}},"condition":{}},
                {"id":5,"action":{"type":"redirect"},"condition":{}}]"#,
        )
        .unwrap();
        assert_eq!(w.len(), 5, "{w:?}");
    }

    #[test]
    fn across_extensions() {
        let allow =
            r#"[{"id":1,"priority":100,"action":{"type":"allow"},"condition":{"urlFilter":"x"}}]"#;
        let block = r#"[{"id":2,"action":{"type":"block"},"condition":{"urlFilter":"x"}}]"#;
        let redirect = |to: &str| {
            format!(
                r#"[{{"id":3,"action":{{"type":"redirect","redirect":{{"url":"{to}"}}}},"condition":{{"urlFilter":"x"}}}}]"#
            )
        };
        let run = |exts: Vec<ExtensionRules>| {
            let e = Engine { extensions: exts };
            eval(&e, "https://a.com/x", None, ResourceType::Script)
                .into_iter()
                .map(|m| (m.ext_id, m.action))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            run(vec![ext("a", allow), ext("b", block)]),
            vec![("b".into(), Outcome::Block)]
        );
        assert_eq!(
            run(vec![ext("b", block), ext("a", allow)]),
            vec![("b".into(), Outcome::Block)]
        );
        assert_eq!(
            run(vec![
                ext("a", &redirect("https://one/")),
                ext("b", &redirect("https://two/"))
            ]),
            vec![("b".into(), Outcome::Redirect(url("https://two/")))]
        );
        assert_eq!(
            run(vec![ext("a", &redirect("https://one/")), ext("b", block)]),
            vec![("b".into(), Outcome::Block)]
        );
        assert!(
            eval(
                &engine(block),
                "chrome-extension://ext/x",
                None,
                ResourceType::Script
            )
            .is_empty()
        );
    }

    #[test]
    fn serde_round_trip_and_invalid_rules() {
        let json = r#"[{"id":1,"priority":3,"condition":{"urlFilter":"a","resourceTypes":["xmlhttprequest","main_frame","csp_report"],"domainType":"thirdParty"},"action":{"type":"block"}}]"#;
        let rules: Vec<Rule> = serde_json::from_str(json).unwrap();
        assert_eq!(serde_json::to_string(&rules).unwrap(), json);
        let (rs, w) = Ruleset::parse(
            r#"[{"id":1,"action":{"type":"block"},"condition":{"resourceTypes":["bogus"]}},
                {"id":0,"action":{"type":"block"},"condition":{}},
                {"id":2,"priority":0,"action":{"type":"block"},"condition":{}},
                {"id":3,"action":{"type":"block"},"condition":{"urlFilter":"a","regexFilter":"a"}},
                {"id":4,"action":{"type":"block"},"condition":{"responseHeaders":[{"header":"server"}]}},
                {"id":5,"action":{"type":"block"},"condition":{"requestDomains":[]}},
                {"id":6,"action":{"type":"block"},"condition":{"regexFilter":"(unclosed"}},
                {"id":7,"action":{"type":"block"},"condition":{}}]"#,
        )
        .unwrap();
        assert_eq!((rs.len(), w.len()), (1, 7), "{w:?}");
        assert!(Ruleset::parse("{}").is_err());
    }

    #[test]
    fn regex_support() {
        assert_eq!(is_regex_supported(r"^https?://[^/]+/ads?/"), Ok(()));
        assert_eq!(is_regex_supported("(a"), Err("syntaxError".into()));
        assert_eq!(is_regex_supported("é"), Err("syntaxError".into()));
        assert_eq!(
            is_regex_supported(r"[a-z]{1000}[0-9]{1000}"),
            Err("memoryLimitExceeded".into())
        );
    }

    // Real uBO Lite rulesets are third-party data and are never copied into the tree; tests
    // that need them read DNR_RULESETS_DIR and are skipped when it is absent.
    const DEFAULT_RULESETS: [&str; 6] = [
        "ublock-filters",
        "easylist",
        "easyprivacy",
        "pgl",
        "ublock-badware",
        "urlhaus-full",
    ];

    fn rulesets_dir() -> String {
        std::env::var("DNR_RULESETS_DIR").unwrap_or_else(|_| {
            "/private/tmp/claude-501/-Applications-codes-browser/e9642f9d-aca6-4d2f-9a29-d0b2692c8750/scratchpad/realext/x_ddkjiahejlhfcafbddmgiahcphecmpfh/rulesets/main".into()
        })
    }

    fn load_real() -> Option<(Vec<String>, Engine, std::time::Duration, usize)> {
        let dir = rulesets_dir();
        let jsons: Vec<String> = DEFAULT_RULESETS
            .iter()
            .map(|n| std::fs::read_to_string(format!("{dir}/{n}.json")).ok())
            .collect::<Option<_>>()?;
        let start = std::time::Instant::now();
        let mut rulesets = Vec::new();
        let mut warnings = 0;
        for (name, json) in DEFAULT_RULESETS.iter().zip(&jsons) {
            let (rs, w) = Ruleset::parse(json).unwrap();
            warnings += w.len();
            rulesets.push((name.to_string(), Arc::new(rs)));
        }
        let elapsed = start.elapsed();
        let ext = ExtensionRules {
            ext_id: "ubol".into(),
            base_url: url("chrome-extension://ubol/"),
            rulesets,
        };
        Some((
            jsons,
            Engine {
                extensions: vec![ext],
            },
            elapsed,
            warnings,
        ))
    }

    #[test]
    fn real_ubol_rules() {
        let Some((jsons, e, _, warnings)) = load_real() else {
            eprintln!(
                "skipping: uBO Lite rulesets not found in {}",
                rulesets_dir()
            );
            return;
        };
        let total: usize = e.extensions[0].rulesets.iter().map(|(_, r)| r.len()).sum();
        eprintln!("loaded {total} rules, {warnings} skipped");
        // The index must find exactly the rules a full scan finds.
        let mut matched = 0;
        for (u, i, t) in bench_requests(&jsons).iter().take(2000) {
            let cx = Ctx::new(&RequestInfo {
                url: u,
                initiator: Some(i),
                resource_type: *t,
                method: "GET",
                tab_id: None,
            });
            for (_, rs) in &e.extensions[0].rulesets {
                let mut indexed = Vec::new();
                rs.for_each_candidate(&cx, |r| {
                    if r.matches(&cx) {
                        indexed.push(r.id)
                    }
                });
                indexed.sort_unstable();
                indexed.dedup();
                let all: Vec<i64> = rs
                    .rules
                    .iter()
                    .filter(|r| r.matches(&cx))
                    .map(|r| r.id)
                    .collect();
                assert_eq!(indexed, all, "{u}");
                matched += all.len();
            }
        }
        eprintln!("index agrees with full scan on 2000 requests ({matched} rule matches)");
        let check = |u: &str, i: &str, t| {
            let r = eval(&e, u, Some(i), t);
            eprintln!(
                "{u} <- {i}: {:?}",
                r.first().map(|m| (&m.ruleset_id, m.rule_id, &m.action))
            );
            r.first().map(|m| m.action.clone())
        };
        use ResourceType::*;
        let blocked = |o: Option<Outcome>| matches!(o, Some(Outcome::Block | Outcome::Redirect(_)));
        assert!(blocked(check(
            "https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js",
            "https://news.example/",
            Script
        )));
        assert!(blocked(check(
            "https://www.google-analytics.com/analytics.js",
            "https://shop.example/",
            Script
        )));
        assert!(blocked(check(
            "https://securepubads.g.doubleclick.net/tag/js/gpt.js",
            "https://news.example/",
            Script
        )));
        assert!(blocked(check(
            "https://connect.facebook.net/en_US/fbevents.js",
            "https://shop.example/",
            Script
        )));
        assert_eq!(
            check("https://example.com/app.js", "https://example.com/", Script),
            None
        );
        // uBO's generic permissions-policy modifyHeaders rule applies to every main_frame.
        assert!(!blocked(check(
            "https://www.wikipedia.org/",
            "https://www.google.com/",
            MainFrame
        )));
        assert_eq!(
            check(
                "https://cdn.jsdelivr.net/npm/jquery@3/dist/jquery.min.js",
                "https://blog.example/",
                Script
            ),
            None
        );
    }

    fn bench_requests(jsons: &[String]) -> Vec<(Url, Url, ResourceType)> {
        // Hosts and paths harvested from the rules themselves so matching paths get exercised.
        let mut rule_hosts = Vec::new();
        let mut rule_paths = Vec::new();
        for json in jsons {
            let v: Vec<serde_json::Value> = serde_json::from_str(json).unwrap();
            for r in &v {
                let c = &r["condition"];
                if let Some(d) = c["requestDomains"]
                    .as_array()
                    .and_then(|a| a.first())
                    .and_then(|d| d.as_str())
                {
                    rule_hosts.push(d.to_string());
                }
                if let Some(f) = c["urlFilter"].as_str() {
                    if let Some(h) = f.strip_prefix("||").and_then(|f| f.strip_suffix('^')) {
                        if !h.contains(['*', '/', '^']) {
                            rule_hosts.push(h.to_string());
                        }
                    } else if f.starts_with('/') && !f.contains(['*', '^', '|']) {
                        rule_paths.push(f.to_string());
                    }
                }
            }
        }
        let sites = [
            "www.google.com",
            "news.ycombinator.com",
            "www.nytimes.com",
            "www.bbc.co.uk",
            "github.com",
            "www.reddit.com",
            "en.wikipedia.org",
            "www.amazon.com",
            "www.youtube.com",
            "stackoverflow.com",
            "www.theguardian.com",
            "edition.cnn.com",
            "www.speedtest.net",
            "www.twitch.tv",
            "medium.com",
        ];
        let paths = [
            "/",
            "/static/js/app.3f9a1c.js",
            "/assets/css/main.css?v=12",
            "/img/logo.png",
            "/api/v1/items?id=42&page=3",
            "/pagead/js/adsbygoogle.js",
            "/analytics.js",
            "/gtag/js?id=G-XYZ",
            "/wp-content/plugins/foo/bar.js",
            "/b/ss/rsid/1/JS-2.22.0/s123?AQB=1&ndh=1",
            "/collect?v=2&tid=G-1",
            "/video/segment_00042.ts",
            "/fonts/inter-var.woff2",
            "/search?q=rust+regex&hl=en",
        ];
        let types = [
            ResourceType::Script,
            ResourceType::Image,
            ResourceType::XmlHttpRequest,
            ResourceType::SubFrame,
            ResourceType::Stylesheet,
            ResourceType::MainFrame,
            ResourceType::Ping,
            ResourceType::Media,
        ];
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let mut reqs = Vec::new();
        for i in 0..5000 {
            let host = match i % 3 {
                0 => sites[rnd(sites.len())].to_string(),
                _ => rule_hosts[rnd(rule_hosts.len())].clone(),
            };
            let path = match i % 4 {
                0 if !rule_paths.is_empty() => rule_paths[rnd(rule_paths.len())].clone(),
                _ => paths[rnd(paths.len())].to_string(),
            };
            let Ok(u) = Url::parse(&format!("https://{host}{path}")) else {
                continue;
            };
            let initiator = url(&format!("https://{}/", sites[rnd(sites.len())]));
            reqs.push((u, initiator, types[rnd(types.len())]));
        }

        reqs
    }

    /// cargo test --release -- --ignored --nocapture bench_ubol
    #[test]
    #[ignore]
    fn bench_ubol() {
        let Some((jsons, e, parse_time, warnings)) = load_real() else {
            eprintln!(
                "skipping: uBO Lite rulesets not found in {}",
                rulesets_dir()
            );
            return;
        };
        let total: usize = e.extensions[0].rulesets.iter().map(|(_, r)| r.len()).sum();
        eprintln!("parse+compile {total} rules ({warnings} skipped): {parse_time:?}");
        for (name, rs) in &e.extensions[0].rulesets {
            eprintln!("  {name}: {} rules, {} generic", rs.len(), rs.generic.len());
        }

        let reqs = bench_requests(&jsons);
        let mut times = Vec::with_capacity(reqs.len());
        let mut matched = 0;
        for _ in 0..3 {
            times.clear();
            matched = 0;
            for (u, i, t) in &reqs {
                let req = RequestInfo {
                    url: u,
                    initiator: Some(i),
                    resource_type: *t,
                    method: "GET",
                    tab_id: Some(1),
                };
                let start = std::time::Instant::now();
                let r = e.evaluate(&req);
                times.push(start.elapsed());
                matched += !r.is_empty() as usize;
            }
        }
        times.sort();
        let pct = |p: f64| times[((times.len() - 1) as f64 * p) as usize];
        eprintln!(
            "evaluate over {} requests ({matched} matched): median {:?}, p90 {:?}, p99 {:?}, max {:?}",
            times.len(),
            pct(0.5),
            pct(0.9),
            pct(0.99),
            times.last().unwrap()
        );
    }
}
