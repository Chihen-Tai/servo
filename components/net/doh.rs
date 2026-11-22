/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! DNS over HTTPS (RFC 8484), following Firefox's TRR modes (`network_trr_mode`):
//! 0 uses the system resolver, 2 asks the DoH server first and falls back to the system
//! resolver when that fails, 3 uses only the DoH server. Every window shares the setting.
//!
//! The DoH server's own host name is resolved by the system resolver (Firefox's bootstrap),
//! and `localhost` and `.local` names never leave the machine. Answers are cached for their TTL.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::LazyLock;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::client::legacy::connect::dns::{GaiResolver, Name};
use parking_lot::Mutex;
use servo_config::pref;
use tower::Service;

use crate::connector::{
    BoxedBody, CACertificates, CertificateErrorOverrideManager, ServoClient, create_http_client,
    create_tls_config,
};

const TYPE_A: u16 = 1;
const TYPE_AAAA: u16 = 28;
const TIMEOUT: Duration = Duration::from_secs(3);
/// Shortest and longest time an answer is cached, as Firefox clamps TTLs.
const MIN_TTL: u32 = 60;
const MAX_TTL: u32 = 24 * 60 * 60;

/// `(DoH URL, host) → (addresses, expiry)`, so changing the server drops old answers.
type Cache = HashMap<(String, String), (Vec<IpAddr>, Instant)>;
static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Default::default);

/// The HTTP client for DoH queries. Its connector uses [`Resolver`] too, which sends the DoH
/// server's own name to the system resolver.
static CLIENT: LazyLock<ServoClient> = LazyLock::new(|| {
    create_http_client(create_tls_config(
        CACertificates::Default,
        false,
        CertificateErrorOverrideManager::new(),
    ))
});

/// The resolver of `ServoHttpConnector`.
#[derive(Clone)]
pub struct Resolver {
    system: GaiResolver,
}

impl Default for Resolver {
    fn default() -> Self {
        Self {
            system: GaiResolver::new(),
        }
    }
}

type Addrs = std::vec::IntoIter<SocketAddr>;

impl Service<Name> for Resolver {
    type Response = Addrs;
    type Error = io::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Addrs, io::Error>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), io::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, name: Name) -> Self::Future {
        let mode = pref!(network_trr_mode);
        let uri = pref!(network_trr_uri);
        let mut system = self.system.clone();
        Box::pin(async move {
            let host = name.as_str().trim_end_matches('.').to_ascii_lowercase();
            if (mode == 2 || mode == 3) && uses_doh(&host, &uri) {
                match resolve(&uri, &host).await {
                    Ok(addrs) if !addrs.is_empty() => {
                        return Ok(addrs
                            .into_iter()
                            .map(|ip| SocketAddr::new(ip, 0))
                            .collect::<Vec<_>>()
                            .into_iter());
                    },
                    result if mode == 3 => {
                        let reason = result.err().unwrap_or_else(|| "no address".into());
                        return Err(io::Error::other(format!(
                            "DNS over HTTPS could not resolve {host}: {reason}"
                        )));
                    },
                    result => {
                        log::info!("DoH failed for {host}, using the system resolver: {result:?}")
                    },
                }
            }
            Ok(system.call(name).await?.collect::<Vec<_>>().into_iter())
        })
    }
}

/// Whether `host` goes to the DoH server at `uri`: not local names, not the server itself.
fn uses_doh(host: &str, uri: &str) -> bool {
    let server = url::Url::parse(uri)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase));
    host != "localhost"
        && !host.ends_with(".localhost")
        && !host.ends_with(".local")
        && server.as_deref() != Some(host)
}

async fn resolve(uri: &str, host: &str) -> Result<Vec<IpAddr>, String> {
    let key = (uri.to_owned(), host.to_owned());
    if let Some((addrs, expiry)) = CACHE.lock().get(&key)
        && *expiry > Instant::now()
    {
        return Ok(addrs.clone());
    }
    let (v4, v6) =
        futures::future::join(query(uri, host, TYPE_A), query(uri, host, TYPE_AAAA)).await;
    // Some servers refuse AAAA; one answer is enough.
    let (mut addrs, ttl) = match (v4, v6) {
        (Err(error), Err(_)) => return Err(error),
        (v4, v6) => {
            let (mut addrs, mut ttl) = v4.unwrap_or((vec![], MAX_TTL));
            let (more, ttl6) = v6.unwrap_or((vec![], MAX_TTL));
            addrs.extend(more);
            ttl = ttl.min(ttl6);
            (addrs, ttl)
        },
    };
    addrs.dedup();
    let ttl = Duration::from_secs(ttl.clamp(MIN_TTL, MAX_TTL) as u64);
    CACHE
        .lock()
        .insert(key, (addrs.clone(), Instant::now() + ttl));
    Ok(addrs)
}

async fn query(uri: &str, host: &str, record_type: u16) -> Result<(Vec<IpAddr>, u32), String> {
    let url = url::Url::parse(uri).map_err(|error| error.to_string())?;
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    // Like Firefox, only https servers, except a local one (for tests and local proxies).
    if url.scheme() != "https" && !loopback {
        return Err(format!("{uri} is not an https URL"));
    }
    let body: BoxedBody = Full::new(Bytes::from(encode_query(host, record_type)?))
        .map_err(|never| match never {})
        .boxed();
    let request = hyper::Request::post(uri)
        .header(http::header::CONTENT_TYPE, "application/dns-message")
        .header(http::header::ACCEPT, "application/dns-message")
        .body(body)
        .map_err(|error| error.to_string())?;
    let response = tokio::time::timeout(TIMEOUT, CLIENT.request(request))
        .await
        .map_err(|_| "timed out".to_owned())?
        .map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    let body = tokio::time::timeout(TIMEOUT, response.into_body().collect())
        .await
        .map_err(|_| "timed out".to_owned())?
        .map_err(|error| error.to_string())?
        .to_bytes();
    parse_response(&body)
}

/// A DNS query in wire format (RFC 1035 §4.1), id 0 as RFC 8484 asks, recursion desired.
fn encode_query(host: &str, record_type: u16) -> Result<Vec<u8>, String> {
    let mut message = vec![0, 0, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in host.split('.').filter(|label| !label.is_empty()) {
        if label.len() > 63 {
            return Err(format!("label too long in {host}"));
        }
        message.push(label.len() as u8);
        message.extend_from_slice(label.as_bytes());
    }
    message.push(0);
    message.extend_from_slice(&record_type.to_be_bytes());
    message.extend_from_slice(&1u16.to_be_bytes());
    Ok(message)
}

/// The A and AAAA records of a DNS response, and their smallest TTL.
fn parse_response(message: &[u8]) -> Result<(Vec<IpAddr>, u32), String> {
    let short = || "truncated DNS response".to_owned();
    let u16_at = |at: usize| -> Result<u16, String> {
        Ok(u16::from_be_bytes(
            message
                .get(at..at + 2)
                .ok_or_else(short)?
                .try_into()
                .unwrap(),
        ))
    };
    let skip_name = |mut at: usize| -> Result<usize, String> {
        loop {
            let length = *message.get(at).ok_or_else(short)?;
            match length {
                0 => return Ok(at + 1),
                // A compression pointer ends the name.
                length if length & 0xC0 == 0xC0 => return Ok(at + 2),
                length => at += 1 + length as usize,
            }
        }
    };
    let flags = u16_at(2)?;
    match flags & 0x000F {
        0 => {},
        3 => return Ok((vec![], MIN_TTL)),
        rcode => return Err(format!("DNS error {rcode}")),
    }
    let (questions, answers) = (u16_at(4)?, u16_at(6)?);
    let mut at = 12;
    for _ in 0..questions {
        at = skip_name(at)? + 4;
    }
    let mut addrs = vec![];
    let mut ttl = MAX_TTL;
    for _ in 0..answers {
        at = skip_name(at)?;
        let record_type = u16_at(at)?;
        let record_ttl = u32::from(u16_at(at + 4)?) << 16 | u32::from(u16_at(at + 6)?);
        let length = u16_at(at + 8)? as usize;
        let data = message.get(at + 10..at + 10 + length).ok_or_else(short)?;
        at += 10 + length;
        let addr = match (record_type, data.len()) {
            (TYPE_A, 4) => IpAddr::V4(Ipv4Addr::new(data[0], data[1], data[2], data[3])),
            (TYPE_AAAA, 16) => IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(data).unwrap())),
            _ => continue,
        };
        addrs.push(addr);
        ttl = ttl.min(record_ttl);
    }
    Ok((addrs, ttl))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_and_response_round_trip() {
        let query = encode_query("a.example", TYPE_A).unwrap();
        assert_eq!(&query[12..], b"\x01a\x07example\x00\x00\x01\x00\x01");

        // The query, turned into a response with a CNAME and an A record (compressed names).
        let mut response = query.clone();
        response[2] = 0x81;
        response[3] = 0x80;
        response[7] = 2;
        response.extend_from_slice(&[0xC0, 12, 0, 5, 0, 1, 0, 0, 0, 30, 0, 2, 0xC0, 12]);
        response.extend_from_slice(&[0xC0, 12, 0, 1, 0, 1, 0, 0, 1, 0, 0, 4, 10, 0, 0, 7]);
        assert_eq!(
            parse_response(&response).unwrap(),
            (vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 7))], 256)
        );

        response[3] = 0x83;
        assert!(parse_response(&response).unwrap().0.is_empty());
        response[3] = 0x82;
        assert!(parse_response(&response).is_err());
        assert!(parse_response(&response[..20]).is_err());
    }

    #[test]
    fn local_names_and_the_server_skip_doh() {
        let uri = "https://dns.example/dns-query";
        assert!(uses_doh("example.com", uri));
        assert!(!uses_doh("localhost", uri));
        assert!(!uses_doh("printer.local", uri));
        assert!(!uses_doh("dns.example", uri));
    }
}
