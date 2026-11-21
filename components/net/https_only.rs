/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! HTTPS-Only Mode: http navigations are upgraded to https. When the upgraded load fails,
//! the parser shows an interstitial whose "Continue to HTTP Site" link carries
//! [`EXEMPT_PARAM`] and the privileged secret as the last query parameter. Net strips it and
//! exempts the host for the session.

use std::collections::HashSet;
use std::sync::LazyLock;

use net_traits::request::{Request, RequestMode};
use parking_lot::RwLock;
use servo_config::pref;
use servo_url::{Host, ServoUrl};

const EXEMPT_PARAM: &str = "ferrule-https-only-exempt=";

static EXEMPT_HOSTS: LazyLock<RwLock<HashSet<String>>> = LazyLock::new(Default::default);

/// Hosts that Firefox does not upgrade either: loopback, private networks, `.local`.
fn is_local(url: &ServoUrl) -> bool {
    match url.host() {
        Some(Host::Domain(domain)) => {
            domain == "localhost" || domain.ends_with(".localhost") || domain.ends_with(".local")
        },
        Some(Host::Ipv4(ip)) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => true,
    }
}

fn exempt_param() -> String {
    format!("{EXEMPT_PARAM}{}", *net_traits::PRIVILEGED_SECRET)
}

/// Upgrade `request` to https if HTTPS-Only Mode applies. Returns the URL for the
/// interstitial's "Continue to HTTP Site" link if the upgraded load fails.
pub(crate) fn upgrade(request: &mut Request) -> Option<String> {
    if request.mode != RequestMode::Navigate || request.current_url().scheme() != "http" {
        return None;
    }
    let url = request.current_url_mut();
    let host = url.host_str()?.to_owned();
    let exempt = exempt_param();
    if let Some(rest) = url
        .query()
        .and_then(|query| query.strip_suffix(exempt.as_str()))
    {
        let rest = rest.trim_end_matches('&').to_owned();
        url.as_mut_url()
            .set_query(Some(rest.as_str()).filter(|rest| !rest.is_empty()));
        EXEMPT_HOSTS.write().insert(host);
        return None;
    }
    if !pref!(network_https_only_enabled) || is_local(url) || EXEMPT_HOSTS.read().contains(&host) {
        return None;
    }
    let mut continue_url = url.clone().into_url();
    continue_url.set_fragment(None);
    let query = match continue_url.query() {
        Some(query) if !query.is_empty() => format!("{query}&{exempt}"),
        _ => exempt,
    };
    continue_url.set_query(Some(&query));
    url.as_mut_url().set_scheme("https").ok()?;
    Some(continue_url.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_hosts_are_not_upgraded() {
        let local = |s: &str| is_local(&ServoUrl::parse(s).unwrap());
        assert!(local("http://localhost:8000/"));
        assert!(local("http://127.0.0.1/"));
        assert!(local("http://192.168.1.2/"));
        assert!(local("http://printer.local/"));
        assert!(!local("http://example.com/"));
        assert!(!local("http://8.8.8.8/"));
    }
}
