/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
// Portions Copyright 2012 The Chromium Authors. BSD-3-Clause; see LICENSE-CHROMIUM.

//! WebExtension match patterns and globs.
//!
//! Semantics follow Chromium's extensions/common/url_pattern.cc (BSD-3-Clause), which this
//! ports in simplified form: `*` scheme, file-host handling, subdomain matching, and path
//! matching against "path?query" with only `*` as a wildcard.

use serde::{Deserialize, Serialize};
use url::Url;

const ALL_URLS_SCHEMES: &[&str] = &["http", "https", "ws", "wss", "ftp", "data", "file"];
const WILDCARD_SCHEMES: &[&str] = &["http", "https", "ws", "wss"];
const HOST_SCHEMES: &[&str] = &["http", "https", "ws", "wss", "ftp", "file"];
/// Schemes whose patterns have no host part: "urn:*", "data:*".
const PATH_ONLY_SCHEMES: &[&str] = &["urn", "data"];

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct MatchPattern {
    all_urls: bool,
    /// "*" or a concrete scheme.
    scheme: String,
    /// Canonical host; empty means any host (or no host for file/path-only schemes).
    host: String,
    match_subdomains: bool,
    port: Option<u16>,
    path: String,
}

impl MatchPattern {
    pub fn parse(s: &str) -> Result<Self, String> {
        if s == "<all_urls>" {
            return Ok(MatchPattern {
                all_urls: true,
                scheme: "*".into(),
                host: String::new(),
                match_subdomains: true,
                port: None,
                path: "/*".into(),
            });
        }
        let err = |m: &str| Err(format!("invalid match pattern {s:?}: {m}"));
        let (scheme, rest) = match s.split_once("://") {
            Some((scheme, rest))
                if scheme == "*"
                    || HOST_SCHEMES.contains(&scheme.to_ascii_lowercase().as_str()) =>
            {
                (scheme.to_ascii_lowercase(), rest)
            },
            _ => match s.split_once(':') {
                Some((scheme, path))
                    if PATH_ONLY_SCHEMES.contains(&scheme.to_ascii_lowercase().as_str()) =>
                {
                    let scheme = scheme.to_ascii_lowercase();
                    return Ok(MatchPattern {
                        all_urls: false,
                        scheme,
                        host: String::new(),
                        match_subdomains: false,
                        port: None,
                        path: path.into(),
                    });
                },
                _ => return err("unsupported scheme"),
            },
        };
        let (authority, path) = match rest.find('/') {
            Some(i) => rest.split_at(i),
            // Chromium allows "file://*" and "file://foo*" as "file:///*" and "file:///foo*".
            None if scheme == "file" => return Ok(Self::file(format!("/{rest}"))),
            None => return err("missing path"),
        };
        if scheme == "file" {
            // The host of a file pattern is ignored, as in Chromium (file://localhost/x == file:///x).
            return Ok(Self::file(path.into()));
        }
        let (host, port) = match authority.rfind(':') {
            Some(i) if !authority[i..].contains(']') => {
                (&authority[..i], Some(&authority[i + 1..]))
            },
            _ => (authority, None),
        };
        let port = match port {
            None | Some("*") => None,
            Some(p) => Some(
                p.parse::<u16>()
                    .map_err(|_| format!("invalid match pattern {s:?}: bad port"))?,
            ),
        };
        let (host, match_subdomains) = match host.strip_prefix("*.") {
            _ if host == "*" => ("", true),
            Some(h) if !h.is_empty() => (h, true),
            _ => (host, false),
        };
        if host.contains('*') {
            return err("'*' in host must be alone or a leading '*.'");
        }
        let host = match host.strip_suffix('.').unwrap_or(host) {
            _ if host.is_empty() && match_subdomains => String::new(),
            "" => return err("missing host"),
            h => url::Host::parse(h)
                .map_err(|e| format!("invalid match pattern {s:?}: {e}"))?
                .to_string(),
        };
        Ok(MatchPattern {
            all_urls: false,
            scheme,
            host,
            match_subdomains,
            port,
            path: path.into(),
        })
    }

    fn file(path: String) -> Self {
        MatchPattern {
            all_urls: false,
            scheme: "file".into(),
            host: String::new(),
            match_subdomains: true,
            port: None,
            path,
        }
    }

    pub fn matches(&self, url: &Url) -> bool {
        let scheme = url.scheme();
        let scheme_ok = if self.all_urls {
            ALL_URLS_SCHEMES.contains(&scheme)
        } else if self.scheme == "*" {
            WILDCARD_SCHEMES.contains(&scheme)
        } else {
            self.scheme == scheme
        };
        if !scheme_ok {
            return false;
        }
        if self.all_urls {
            return true;
        }
        if PATH_ONLY_SCHEMES.contains(&scheme) {
            return glob(
                &self.path,
                &url[url::Position::BeforePath..url::Position::AfterQuery],
                false,
            );
        }
        if scheme != "file" {
            if !url.host_str().is_some_and(|h| self.matches_host(h)) {
                return false;
            }
            if self.port.is_some() && self.port != url.port_or_known_default() {
                return false;
            }
        }
        glob(
            &self.path,
            &url[url::Position::BeforePath..url::Position::AfterQuery],
            false,
        )
    }

    pub fn matches_host(&self, host: &str) -> bool {
        if self.host.is_empty() && self.match_subdomains {
            return true;
        }
        let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
        if host == self.host {
            return true;
        }
        let is_ip = host.starts_with('[') || host.parse::<std::net::Ipv4Addr>().is_ok();
        self.match_subdomains
            && !is_ip
            && host.len() > self.host.len()
            && host.ends_with(&self.host)
            && host.as_bytes()[host.len() - self.host.len() - 1] == b'.'
    }
}

/// Content-script glob: `*` matches any run of characters, `?` exactly one.
pub fn glob_matches(glob_pattern: &str, s: &str) -> bool {
    glob(glob_pattern, s, true)
}

/// Iterative wildcard match with single-star backtracking (linear memory, O(n*m) worst case).
fn glob(pattern: &str, s: &str, question_is_wildcard: bool) -> bool {
    let (p, s): (Vec<char>, Vec<char>) = (pattern.chars().collect(), s.chars().collect());
    let (mut pi, mut si) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while si < s.len() {
        if pi < p.len() && p[pi] == '*' {
            star = Some((pi, si));
            pi += 1;
        } else if pi < p.len() && (p[pi] == s[si] || (question_is_wildcard && p[pi] == '?')) {
            pi += 1;
            si += 1;
        } else if let Some((sp, ss)) = star {
            pi = sp + 1;
            si = ss + 1;
            star = Some((sp, ss + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct UrlFilter {
    matches: Vec<MatchPattern>,
    exclude_matches: Vec<MatchPattern>,
    include_globs: Vec<String>,
    exclude_globs: Vec<String>,
}

impl UrlFilter {
    /// Invalid patterns are skipped.
    pub fn new(
        matches: &[String],
        exclude_matches: &[String],
        include_globs: &[String],
        exclude_globs: &[String],
    ) -> Self {
        let parse = |v: &[String]| {
            v.iter()
                .filter_map(|s| MatchPattern::parse(s).ok())
                .collect()
        };
        UrlFilter {
            matches: parse(matches),
            exclude_matches: parse(exclude_matches),
            include_globs: include_globs.to_vec(),
            exclude_globs: exclude_globs.to_vec(),
        }
    }

    pub fn matches(&self, url: &Url) -> bool {
        let spec = url.as_str();
        self.matches.iter().any(|p| p.matches(url))
            && !self.exclude_matches.iter().any(|p| p.matches(url))
            && (self.include_globs.is_empty()
                || self.include_globs.iter().any(|g| glob_matches(g, spec)))
            && !self.exclude_globs.iter().any(|g| glob_matches(g, spec))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(pattern: &str, url: &str) -> bool {
        MatchPattern::parse(pattern)
            .unwrap()
            .matches(&Url::parse(url).unwrap())
    }

    #[test]
    fn parse_errors() {
        for bad in [
            "",
            "foo",
            "http://",
            "http://*foo/bar",
            "http://foo.*.com/",
            "chrome://extensions/*",
            "about:blank",
            "javascript:*",
            "http://a.com",
            "http://a.com:abc/*",
            "https://*.",
            "https://*../*",
            "http:///*",
            "ht*p://a.com/*",
        ] {
            assert!(MatchPattern::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn all_urls() {
        for url in [
            "http://a.com/",
            "https://a.com:8443/x?y#z",
            "ws://a/",
            "wss://a/",
            "ftp://a/",
            "file:///tmp/x",
            "data:text/plain,hi",
        ] {
            assert!(m("<all_urls>", url), "{url}");
        }
        for url in [
            "about:blank",
            "chrome://settings/",
            "moz-extension://abc/x.html",
            "urn:uuid:123",
            "blob:https://a.com/1",
        ] {
            assert!(!m("<all_urls>", url), "{url}");
        }
    }

    #[test]
    fn schemes_hosts_ports() {
        assert!(m("*://*/*", "https://example.com/"));
        assert!(m("*://*/*", "wss://example.com/socket"));
        assert!(!m("*://*/*", "ftp://example.com/"));
        assert!(!m("*://*/*", "file:///etc/hosts"));

        assert!(m("*://*.example.com/*", "https://example.com/"));
        assert!(m("*://*.example.com/*", "http://a.b.example.com/x"));
        assert!(m("*://*.example.com/*", "http://EXAMPLE.com./x"));
        assert!(!m("*://*.example.com/*", "http://badexample.com/"));
        assert!(!m("*://*.example.com/*", "http://example.com.evil.org/"));
        assert!(!m("https://example.com/*", "http://example.com/"));
        assert!(!m("https://example.com/*", "https://www.example.com/"));

        assert!(m("http://127.0.0.1/*", "http://127.0.0.1:8080/x"));
        assert!(!m("*://*.0.0.1/*", "http://127.0.0.1/"));
        assert!(m("http://[::1]/*", "http://[::1]:3000/"));
        assert!(m("http://localhost:8080/*", "http://localhost:8080/a"));
        assert!(!m("http://localhost:8080/*", "http://localhost:8081/a"));
        assert!(m("https://a.com:443/*", "https://a.com/"));
        assert!(m("http://a.com:*/*", "http://a.com:1234/"));
        assert!(m("*://BÜCHER.de/*", "https://xn--bcher-kva.de/"));
    }

    #[test]
    fn paths() {
        assert!(m("https://a.com/path*", "https://a.com/path"));
        assert!(m("https://a.com/path*", "https://a.com/pathology?x=1"));
        assert!(!m("https://a.com/path*", "https://a.com/other"));
        assert!(m("https://a.com/*?q=1", "https://a.com/x?q=1#frag"));
        assert!(
            !m("https://a.com/p?", "https://a.com/px"),
            "'?' is literal in match patterns"
        );
        assert!(m("https://a.com/", "https://a.com"));
        assert!(!m("https://a.com/", "https://a.com/x"));
        assert!(m("https://a.com/*/b/*", "https://a.com/x/y/b/z"));
    }

    #[test]
    fn file_and_path_only() {
        assert!(m("file:///*", "file:///Users/me/a.html"));
        assert!(m("file://*/*", "file:///Users/me/a.html"));
        assert!(m("file://*", "file:///x"));
        assert!(m("file:///Users/*", "file:///Users/me"));
        assert!(!m("file:///Users/*", "file:///etc/hosts"));
        assert!(!m("file:///*", "http://a.com/"));
        assert!(m("urn:*", "urn:uuid:6e8bc430-9c3a-11d9-9669-0800200c9a66"));
        assert!(!m("urn:*", "https://a.com/"));
        assert!(m("data:text/html*", "data:text/html,<b>x</b>"));
    }

    #[test]
    fn host_only() {
        let p = MatchPattern::parse("*://*.example.com/*").unwrap();
        assert!(p.matches_host("example.com"));
        assert!(p.matches_host("www.Example.com"));
        assert!(!p.matches_host("example.org"));
        assert!(
            MatchPattern::parse("<all_urls>")
                .unwrap()
                .matches_host("anything")
        );
    }

    #[test]
    fn globs() {
        assert!(glob_matches("*", ""));
        assert!(glob_matches("a*c", "abbbc"));
        assert!(glob_matches("a?c", "abc"));
        assert!(!glob_matches("a?c", "ac"));
        assert!(glob_matches(
            "*://*.nytimes.com/*",
            "https://www.nytimes.com/x"
        ));
        assert!(glob_matches(
            "*a*a*a*a*a*b",
            &format!("{}b", "a".repeat(200))
        ));
        assert!(!glob_matches("*a*a*a*a*a*b", &"a".repeat(200)));
        assert!(glob_matches("ü?", "üö"));
        assert!(!glob_matches("abc", "abcd"));
    }

    #[test]
    fn url_filter() {
        let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let f = UrlFilter::new(
            &s(&["*://*.example.com/*", "not a pattern"]),
            &s(&["*://*/*private*"]),
            &s(&["*/news/*", "*/sport/*"]),
            &s(&["*draft*"]),
        );
        let u = |s: &str| Url::parse(s).unwrap();
        assert!(f.matches(&u("https://www.example.com/news/1")));
        assert!(!f.matches(&u("https://www.example.com/weather/1")));
        assert!(!f.matches(&u("https://www.example.com/news/private")));
        assert!(!f.matches(&u("https://www.example.com/sport/draft-1")));
        assert!(!f.matches(&u("https://other.com/news/1")));
        assert!(!UrlFilter::new(&[], &[], &[], &[]).matches(&u("https://a.com/")));
        assert!(UrlFilter::new(&s(&["<all_urls>"]), &[], &[], &[]).matches(&u("https://a.com/")));
    }
}
