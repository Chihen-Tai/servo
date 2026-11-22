/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Firefox Sync (storage protocol 1.5) for bookmarks and history, against a self-hosted server
//! only (syncstorage-rs and its token server). Mozilla's production servers are refused: whether a
//! non-Firefox client may use them is an open question (PROGRESS, "Open decisions").
//!
//! Implemented: the token server exchange (an OAuth access token for Hawk credentials), Hawk
//! request signing, `meta/global` and `crypto/keys`, record encryption (AES-256-CBC with
//! HMAC-SHA256, keys derived from the account's sync key kB), downloading and merging history and
//! bookmarks into `places.sqlite`, and uploading local changes. Not implemented: the Firefox
//! Accounts sign-in that yields the access token and kB (the credentials come from
//! `<profile>/sync.json`), deletions, and moving or re-parenting existing bookmarks. ADR-0023.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aws_lc_rs::cipher::{
    AES_256, DecryptionContext, PaddedBlockDecryptingKey, PaddedBlockEncryptingKey,
    UnboundCipherKey,
};
use aws_lc_rs::{digest, hkdf, hmac};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use url::Url;

use crate::places::{ensure_place, now, update_frecency};

const HISTORY_UPLOAD_LIMIT: i64 = 1000;
const VISITS_PER_RECORD: i64 = 20;
const POST_BATCH: usize = 100;
/// Hosts whose servers Ferrate does not use.
const REFUSED_DOMAINS: [&str; 3] = ["mozilla.com", "mozilla.org", "firefox.com"];

/// Sync IDs of the bookmark roots and their GUIDs in `places.sqlite`.
const ROOTS: [(&str, &str); 5] = [
    ("places", "root________"),
    ("menu", "menu________"),
    ("toolbar", "toolbar_____"),
    ("unfiled", "unfiled_____"),
    ("mobile", "mobile______"),
];

fn local_guid(sync_id: &str) -> &str {
    ROOTS
        .iter()
        .find(|(id, _)| *id == sync_id)
        .map_or(sync_id, |(_, guid)| guid)
}

fn sync_id(guid: &str) -> &str {
    ROOTS
        .iter()
        .find(|(_, local)| *local == guid)
        .map_or(guid, |(id, _)| id)
}

fn config_path(name: &str) -> Option<std::path::PathBuf> {
    super::profile().map(|profile| profile.join(name))
}

fn read_json(name: &str) -> Value {
    config_path(name)
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn write_json(name: &str, value: &Value) {
    if let Some(path) = config_path(name) {
        let _ = std::fs::write(path, value.to_string());
    }
}

pub(crate) fn status() -> Value {
    let config = read_json("sync.json");
    let state = read_json("sync-state.json");
    json!({
        "configured": config["token_server"].is_string(),
        "server": config["token_server"].as_str().and_then(|url| Url::parse(url).ok())
            .and_then(|url| url.host_str().map(str::to_owned)),
        "last_sync": state["last_sync"],
        "last_result": state["last_result"],
    })
}

/// Sync now; the result is also kept for the status.
pub(crate) async fn run() -> Value {
    let result = match sync().await {
        Ok(summary) => summary,
        Err(error) => json!({"error": error}),
    };
    let mut state = read_json("sync-state.json");
    if result["error"].is_null() {
        state["last_sync"] = (now() / 1000).into();
    }
    state["last_result"] = result.clone();
    write_json("sync-state.json", &state);
    result
}

async fn blocking<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> T {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = sender.send(job());
    });
    receiver.await.expect("sync thread")
}

async fn sync() -> Result<Value, String> {
    let config = read_json("sync.json");
    let places = crate::places::get().ok_or("This profile keeps no history")?;
    let mut state = read_json("sync-state.json");
    let since = state["collections"].clone();
    let remote = blocking(move || download(&config, &since)).await?;
    let Remote {
        session,
        history,
        bookmarks,
        server_bookmark_ids,
        modified,
    } = remote;
    let history_since = state["history_uploaded"].as_i64().unwrap_or(0);
    let (received, outgoing) = places
        .transaction(move |conn| {
            let history_in = apply_history(conn, &history)?;
            let bookmarks_in = apply_bookmarks(conn, &bookmarks)?;
            let mut known: HashSet<String> = server_bookmark_ids;
            known.extend(bookmarks.iter().filter_map(|record| record["id"].as_str().map(str::to_owned)));
            let outgoing = Outgoing {
                history: outgoing_history(conn, history_since)?,
                bookmarks: outgoing_bookmarks(conn, &known)?,
            };
            Ok(((history_in, bookmarks_in), outgoing))
        })
        .await?;
    let (history_out, bookmarks_out) = (outgoing.history.len(), outgoing.bookmarks.len());
    let uploaded = blocking(move || upload(&session, outgoing)).await?;
    for (collection, time) in modified.into_iter().chain(uploaded) {
        state["collections"][collection] = time.into();
    }
    state["history_uploaded"] = now().into();
    write_json("sync-state.json", &state);
    Ok(json!({
        "history_received": received.0,
        "bookmarks_received": received.1,
        "history_sent": history_out,
        "bookmarks_sent": bookmarks_out,
    }))
}

// ---------------------------------------------------------------------------------------------
// HTTP, Hawk and the token server.

struct HttpResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpResponse {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn json(&self) -> Result<Value, String> {
        serde_json::from_slice(&self.body).map_err(|error| format!("Invalid server response: {error}"))
    }
}

trait Stream: Read + Write {}
impl<T: Read + Write> Stream for T {}

/// A minimal blocking HTTP/1.1 client (one request per connection), enough for the sync
/// protocol's small JSON requests.
fn http(method: &str, url: &Url, headers: &[(&str, String)], body: Option<&[u8]>) -> Result<HttpResponse, String> {
    let host = url.host_str().ok_or("URL without host")?;
    if REFUSED_DOMAINS
        .iter()
        .any(|domain| host == *domain || host.ends_with(&format!(".{domain}")))
    {
        return Err(format!("{host}: Ferrate only syncs with self-hosted servers"));
    }
    let port = url.port_or_known_default().ok_or("URL without port")?;
    let address = (host, port)
        .to_socket_addrs()
        .map_err(|error| error.to_string())?
        .next()
        .ok_or("Unknown host")?;
    let tcp = TcpStream::connect_timeout(&address, Duration::from_secs(20)).map_err(|error| error.to_string())?;
    tcp.set_read_timeout(Some(Duration::from_secs(60))).map_err(|error| error.to_string())?;
    let mut stream: Box<dyn Stream> = match url.scheme() {
        "http" => Box::new(tcp),
        "https" => {
            use rustls_platform_verifier::ConfigVerifierExt;
            let config = rustls::ClientConfig::with_platform_verifier().map_err(|error| error.to_string())?;
            let name = rustls::pki_types::ServerName::try_from(host.to_owned()).map_err(|error| error.to_string())?;
            let connection = rustls::ClientConnection::new(Arc::new(config), name).map_err(|error| error.to_string())?;
            Box::new(rustls::StreamOwned::new(connection, tcp))
        },
        scheme => return Err(format!("Unsupported scheme {scheme}")),
    };
    let target = &url[url::Position::BeforePath..url::Position::AfterQuery];
    let mut request = format!("{method} {target} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\nAccept: application/json\r\n");
    for (name, value) in headers {
        request += &format!("{name}: {value}\r\n");
    }
    let body = body.unwrap_or_default();
    request += &format!("Content-Length: {}\r\n\r\n", body.len());
    stream.write_all(request.as_bytes()).map_err(|error| error.to_string())?;
    stream.write_all(body).map_err(|error| error.to_string())?;
    let mut raw = vec![];
    // A TLS peer that closes without close_notify still delivered the whole response.
    if let Err(error) = stream.read_to_end(&mut raw) &&
        raw.is_empty()
    {
        return Err(error.to_string());
    }
    parse_response(&raw)
}

fn parse_response(raw: &[u8]) -> Result<HttpResponse, String> {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("Malformed HTTP response")?;
    let head = String::from_utf8_lossy(&raw[..split]);
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or("Malformed status line")?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
        .collect();
    let mut body = raw[split + 4..].to_vec();
    let chunked = headers
        .iter()
        .any(|(name, value)| name.eq_ignore_ascii_case("transfer-encoding") && value.contains("chunked"));
    if chunked {
        let (mut decoded, mut rest) = (vec![], &body[..]);
        while let Some(end) = rest.windows(2).position(|window| window == b"\r\n") {
            let size = usize::from_str_radix(String::from_utf8_lossy(&rest[..end]).split(';').next().unwrap_or("0").trim(), 16)
                .map_err(|_| "Malformed chunk")?;
            if size == 0 || rest.len() < end + 2 + size {
                break;
            }
            decoded.extend_from_slice(&rest[end + 2..end + 2 + size]);
            rest = &rest[(end + 4 + size).min(rest.len())..];
        }
        body = decoded;
    }
    Ok(HttpResponse { status, headers, body })
}

#[derive(Clone)]
struct Session {
    endpoint: String,
    hawk_id: String,
    hawk_key: Vec<u8>,
    keys: KeyBundle,
}

fn hawk_header(id: &str, key: &[u8], method: &str, url: &Url, content: Option<(&str, &[u8])>, ts: u64, nonce: &str, ext: &str) -> String {
    let hash = content.map(|(content_type, body)| {
        let mut payload = format!("hawk.1.payload\n{content_type}\n").into_bytes();
        payload.extend_from_slice(body);
        payload.push(b'\n');
        STANDARD.encode(digest::digest(&digest::SHA256, &payload))
    });
    let resource = &url[url::Position::BeforePath..url::Position::AfterQuery];
    let normalized = format!(
        "hawk.1.header\n{ts}\n{nonce}\n{method}\n{resource}\n{}\n{}\n{}\n{ext}\n",
        url.host_str().unwrap_or_default().to_lowercase(),
        url.port_or_known_default().unwrap_or(0),
        hash.as_deref().unwrap_or_default(),
    );
    let mac = STANDARD.encode(hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), normalized.as_bytes()));
    let mut header = format!(r#"Hawk id="{id}", ts="{ts}", nonce="{nonce}""#);
    if let Some(hash) = hash {
        header += &format!(r#", hash="{hash}""#);
    }
    if !ext.is_empty() {
        header += &format!(r#", ext="{ext}""#);
    }
    header + &format!(r#", mac="{mac}""#)
}

impl Session {
    fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<HttpResponse, String> {
        let url = Url::parse(&format!("{}/{path}", self.endpoint.trim_end_matches('/'))).map_err(|error| error.to_string())?;
        let body = body.map(|body| body.to_string().into_bytes());
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs());
        let content = body.as_deref().map(|body| ("application/json", body));
        let authorization = hawk_header(&self.hawk_id, &self.hawk_key, method, &url, content, ts, &super::random_hex(8), "");
        let mut headers = vec![("Authorization", authorization)];
        if body.is_some() {
            headers.push(("Content-Type", "application/json".into()));
        }
        let response = http(method, &url, &headers, body.as_deref())?;
        match response.status {
            200..=299 | 404 => Ok(response),
            status => Err(format!("{method} {path}: HTTP {status} {}", String::from_utf8_lossy(&response.body))),
        }
    }
}

/// Exchange the account's OAuth access token for storage credentials.
fn token_exchange(config: &Value, keys: KeyBundle) -> Result<Session, String> {
    let token_server = Url::parse(config["token_server"].as_str().ok_or("Sync is not set up (no sync.json)")?)
        .map_err(|error| error.to_string())?;
    let kb = kb(config)?;
    let key_id = format!(
        "{}-{}",
        config["keys_changed_at"].as_i64().unwrap_or(0),
        URL_SAFE_NO_PAD.encode(&digest::digest(&digest::SHA256, &kb).as_ref()[..16])
    );
    let access_token = config["access_token"].as_str().unwrap_or_default();
    let response = http(
        "GET",
        &token_server,
        &[("Authorization", format!("Bearer {access_token}")), ("X-KeyID", key_id)],
        None,
    )?;
    if response.status != 200 {
        return Err(format!("Token server: HTTP {} {}", response.status, String::from_utf8_lossy(&response.body)));
    }
    let token = response.json()?;
    let field = |name: &str| token[name].as_str().map(str::to_owned).ok_or(format!("Token server: no {name}"));
    let endpoint = field("api_endpoint")?;
    let endpoint_host = Url::parse(&endpoint).map_err(|error| error.to_string())?;
    if endpoint_host.host_str().is_none() {
        return Err("Token server: bad endpoint".into());
    }
    Ok(Session {
        endpoint,
        hawk_id: field("id")?,
        hawk_key: field("key")?.into_bytes(),
        keys,
    })
}

// ---------------------------------------------------------------------------------------------
// Keys and record encryption.

#[derive(Clone)]
struct KeyBundle {
    encryption: Vec<u8>,
    hmac: Vec<u8>,
}

struct Length(usize);
impl hkdf::KeyType for Length {
    fn len(&self) -> usize {
        self.0
    }
}

fn kb(config: &Value) -> Result<Vec<u8>, String> {
    let hex = config["kb"].as_str().ok_or("sync.json: no kb")?;
    (0..hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(hex.get(index..index + 2).unwrap_or("x"), 16))
        .collect::<Result<Vec<_>, _>>()
        .ok()
        .filter(|kb| kb.len() == 32)
        .ok_or_else(|| "sync.json: kb must be 64 hex digits".into())
}

/// The key bundle that encrypts `crypto/keys`, derived from kB as Firefox does.
fn sync_key_bundle(kb: &[u8]) -> KeyBundle {
    let mut out = [0u8; 64];
    hkdf::Salt::new(hkdf::HKDF_SHA256, &[])
        .extract(kb)
        .expand(&[b"identity.mozilla.com/picl/v1/oldsync"], Length(64))
        .and_then(|okm| okm.fill(&mut out))
        .expect("HKDF output length is valid");
    KeyBundle {
        encryption: out[..32].to_vec(),
        hmac: out[32..].to_vec(),
    }
}

fn random_bytes(length: usize) -> Vec<u8> {
    let mut bytes = vec![0; length];
    aws_lc_rs::rand::fill(&mut bytes).expect("system random source");
    bytes
}

fn encrypt(keys: &KeyBundle, cleartext: &Value) -> String {
    let key = UnboundCipherKey::new(&AES_256, &keys.encryption).expect("32-byte key");
    let mut data = cleartext.to_string().into_bytes();
    let context = PaddedBlockEncryptingKey::cbc_pkcs7(key)
        .and_then(|key| key.encrypt(&mut data))
        .expect("AES-CBC encryption");
    let iv = match &context {
        DecryptionContext::Iv128(iv) => STANDARD.encode(iv.as_ref()),
        _ => unreachable!("CBC uses a 128-bit IV"),
    };
    let ciphertext = STANDARD.encode(&data);
    let mac = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &keys.hmac), ciphertext.as_bytes());
    let mac: String = mac.as_ref().iter().map(|byte| format!("{byte:02x}")).collect();
    json!({"ciphertext": ciphertext, "IV": iv, "hmac": mac}).to_string()
}

fn decrypt(keys: &KeyBundle, payload: &str) -> Result<Value, String> {
    let payload: Value = serde_json::from_str(payload).map_err(|_| "Malformed record")?;
    let ciphertext = payload["ciphertext"].as_str().ok_or("Malformed record")?;
    let expected: String = hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &keys.hmac), ciphertext.as_bytes())
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if payload["hmac"].as_str() != Some(expected.as_str()) {
        return Err("Record HMAC mismatch (wrong sync key?)".into());
    }
    let iv: [u8; 16] = STANDARD
        .decode(payload["IV"].as_str().unwrap_or_default())
        .ok()
        .and_then(|iv| iv.try_into().ok())
        .ok_or("Malformed IV")?;
    let mut data = STANDARD.decode(ciphertext).map_err(|_| "Malformed ciphertext")?;
    let key = UnboundCipherKey::new(&AES_256, &keys.encryption).map_err(|_| "Bad key")?;
    let plain = PaddedBlockDecryptingKey::cbc_pkcs7(key)
        .and_then(|key| key.decrypt(&mut data, DecryptionContext::Iv128(iv.into())).map(|plain| plain.to_vec()))
        .map_err(|_| "Record decryption failed")?;
    serde_json::from_slice(&plain).map_err(|_| "Malformed record".into())
}

fn keys_from_json(keys: &Value) -> Option<KeyBundle> {
    let decode = |index: usize| STANDARD.decode(keys["default"][index].as_str()?).ok();
    Some(KeyBundle {
        encryption: decode(0)?,
        hmac: decode(1)?,
    })
}

// ---------------------------------------------------------------------------------------------
// Download and upload.

struct Remote {
    session: Session,
    history: Vec<Value>,
    bookmarks: Vec<Value>,
    server_bookmark_ids: HashSet<String>,
    /// `X-Last-Modified` of each collection, for the next `newer=`.
    modified: Vec<(&'static str, String)>,
}

fn download(config: &Value, since: &Value) -> Result<Remote, String> {
    let root_keys = sync_key_bundle(&kb(config)?);
    let mut session = token_exchange(config, root_keys.clone())?;

    let meta = session.request("GET", "storage/meta/global", None)?;
    if meta.status == 404 {
        let engine = |version: u32| json!({"version": version, "syncID": URL_SAFE_NO_PAD.encode(random_bytes(9))});
        let payload = json!({"syncID": URL_SAFE_NO_PAD.encode(random_bytes(9)), "storageVersion": 5,
            "engines": {"bookmarks": engine(2), "history": engine(1)}, "declined": []});
        session.request("PUT", "storage/meta/global", Some(&json!({"id": "global", "payload": payload.to_string()})))?;
    } else {
        let payload: Value = serde_json::from_str(meta.json()?["payload"].as_str().unwrap_or("{}")).unwrap_or_default();
        if payload["storageVersion"] != 5 {
            return Err(format!("Unsupported storage version {}", payload["storageVersion"]));
        }
    }

    let keys = session.request("GET", "storage/crypto/keys", None)?;
    session.keys = if keys.status == 404 {
        let bundle = json!({"id": "keys", "collection": "crypto", "collections": {},
            "default": [STANDARD.encode(random_bytes(32)), STANDARD.encode(random_bytes(32))]});
        session.request("PUT", "storage/crypto/keys", Some(&json!({"id": "keys", "payload": encrypt(&root_keys, &bundle)})))?;
        keys_from_json(&bundle).expect("generated keys")
    } else {
        let bundle = decrypt(&root_keys, keys.json()?["payload"].as_str().unwrap_or_default())?;
        keys_from_json(&bundle).ok_or("Malformed crypto/keys")?
    };

    let mut modified = vec![];
    let mut fetch = |collection: &'static str| -> Result<Vec<Value>, String> {
        let newer = since[collection].as_str().unwrap_or("0");
        let response = session.request("GET", &format!("storage/{collection}?full=1&newer={newer}"), None)?;
        if let Some(time) = response.header("X-Last-Modified") {
            modified.push((collection, time.to_owned()));
        }
        if response.status == 404 {
            return Ok(vec![]);
        }
        let records = response.json()?;
        records
            .as_array()
            .into_iter()
            .flatten()
            .map(|bso| decrypt(&session.keys, bso["payload"].as_str().unwrap_or_default()))
            .collect()
    };
    let history = fetch("history")?;
    let bookmarks = fetch("bookmarks")?;
    let ids = session.request("GET", "storage/bookmarks", None)?;
    let server_bookmark_ids = if ids.status == 404 {
        HashSet::new()
    } else {
        ids.json()?
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|id| id.as_str().map(str::to_owned))
            .collect()
    };
    Ok(Remote {
        session,
        history,
        bookmarks,
        server_bookmark_ids,
        modified,
    })
}

struct Outgoing {
    history: Vec<Value>,
    bookmarks: Vec<Value>,
}

fn upload(session: &Session, outgoing: Outgoing) -> Result<Vec<(&'static str, String)>, String> {
    let mut modified = vec![];
    for (collection, records) in [("history", outgoing.history), ("bookmarks", outgoing.bookmarks)] {
        for batch in records.chunks(POST_BATCH) {
            let bsos: Vec<Value> = batch
                .iter()
                .map(|record| json!({"id": record["id"], "payload": encrypt(&session.keys, record)}))
                .collect();
            let response = session.request("POST", &format!("storage/{collection}"), Some(&Value::Array(bsos)))?;
            let result = response.json()?;
            if result["failed"].as_object().is_some_and(|failed| !failed.is_empty()) {
                return Err(format!("The server rejected {collection} records: {}", result["failed"]));
            }
            if let Some(time) = response.header("X-Last-Modified") {
                modified.push((collection, time.to_owned()));
            }
        }
    }
    Ok(modified)
}

// ---------------------------------------------------------------------------------------------
// Merging into places.sqlite.

fn recordable(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| crate::places::recordable(&url))
}

/// Add incoming pages and visits (visits already present are skipped). Returns the pages.
fn apply_history(conn: &Connection, records: &[Value]) -> rusqlite::Result<usize> {
    let now = now();
    let mut count = 0;
    for record in records {
        let (Some(id), Some(url)) = (record["id"].as_str(), record["histUri"].as_str()) else {
            continue;
        };
        if record["deleted"] == true || !recordable(url) {
            continue;
        }
        let place = ensure_place(conn, url, record["title"].as_str())?;
        conn.execute(
            "UPDATE moz_places SET guid = ?2 WHERE id = ?1 AND guid IS NOT ?2 AND
             NOT EXISTS (SELECT 1 FROM moz_places WHERE guid = ?2)",
            params![place, id],
        )?;
        for visit in record["visits"].as_array().into_iter().flatten() {
            let (Some(date), kind) = (visit["date"].as_i64(), visit["type"].as_i64().unwrap_or(1)) else {
                continue;
            };
            conn.execute(
                "INSERT INTO moz_historyvisits (place_id, visit_date, visit_type, from_visit, session)
                 SELECT ?1, ?2, ?3, 0, 0 WHERE NOT EXISTS
                 (SELECT 1 FROM moz_historyvisits WHERE place_id = ?1 AND visit_date = ?2)",
                params![place, date, kind],
            )?;
        }
        conn.execute(
            "UPDATE moz_places SET
                 visit_count = (SELECT COUNT(*) FROM moz_historyvisits WHERE place_id = ?1),
                 last_visit_date = (SELECT MAX(visit_date) FROM moz_historyvisits WHERE place_id = ?1)
             WHERE id = ?1",
            [place],
        )?;
        update_frecency(conn, place, now)?;
        count += 1;
    }
    Ok(count)
}

fn bookmark_id(conn: &Connection, guid: &str) -> rusqlite::Result<Option<i64>> {
    conn.query_row("SELECT id FROM moz_bookmarks WHERE guid = ?1", [guid], |row| row.get(0))
        .optional()
}

/// Add incoming bookmarks, folders and separators that are not here yet, under their parent
/// (folders first, whatever order the server sends them in). Returns how many were added.
fn apply_bookmarks(conn: &Connection, records: &[Value]) -> rusqlite::Result<usize> {
    let mut pending: Vec<&Value> = records
        .iter()
        .filter(|record| record["deleted"] != true)
        .filter(|record| matches!(record["type"].as_str(), Some("bookmark" | "folder" | "separator")))
        .filter(|record| record["id"].as_str().is_some_and(|id| !ROOTS.iter().any(|(root, _)| *root == id)))
        .collect();
    let mut added = 0;
    loop {
        let before = pending.len();
        let mut waiting = vec![];
        for record in pending {
            let guid = local_guid(record["id"].as_str().unwrap_or_default());
            if bookmark_id(conn, guid)?.is_some() {
                continue;
            }
            let Some(parent) = bookmark_id(conn, local_guid(record["parentid"].as_str().unwrap_or_default()))? else {
                waiting.push(record);
                continue;
            };
            let (kind, place) = match record["type"].as_str() {
                Some("folder") => (2, None),
                Some("separator") => (3, None),
                _ => match record["bmkUri"].as_str().filter(|url| recordable(url)) {
                    Some(url) => (1, Some(ensure_place(conn, url, record["title"].as_str())?)),
                    None => continue,
                },
            };
            let added_at = record["dateAdded"].as_i64().map_or_else(now, |ms| ms * 1000);
            conn.execute(
                "INSERT INTO moz_bookmarks (type, fk, parent, position, title, dateAdded, lastModified, guid)
                 VALUES (?1, ?2, ?3, (SELECT COUNT(*) FROM moz_bookmarks WHERE parent = ?3), ?4, ?5, ?5, ?6)",
                params![kind, place, parent, record["title"].as_str(), added_at, guid],
            )?;
            if let Some(place) = place {
                update_frecency(conn, place, now())?;
            }
            added += 1;
        }
        if waiting.is_empty() || waiting.len() == before {
            return Ok(added);
        }
        pending = waiting;
    }
}

/// Pages visited since the last upload, newest first, with their latest visits.
fn outgoing_history(conn: &Connection, since: i64) -> rusqlite::Result<Vec<Value>> {
    let mut places = conn.prepare(
        "SELECT id, guid, url, title FROM moz_places WHERE last_visit_date > ?1
         ORDER BY last_visit_date DESC LIMIT ?2",
    )?;
    let mut visits = conn.prepare(
        "SELECT visit_date, visit_type FROM moz_historyvisits WHERE place_id = ?1
         ORDER BY visit_date DESC LIMIT ?2",
    )?;
    let rows = places
        .query_map(params![since, HISTORY_UPLOAD_LIMIT], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, Option<String>>(3)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut records = vec![];
    for (id, guid, url, title) in rows {
        let visits: Vec<Value> = visits
            .query_map(params![id, VISITS_PER_RECORD], |row| {
                Ok(json!({"date": row.get::<_, i64>(0)?, "type": row.get::<_, i64>(1)?}))
            })?
            .collect::<rusqlite::Result<_>>()?;
        records.push(json!({"id": guid, "histUri": url, "title": title.unwrap_or_default(), "visits": visits}));
    }
    Ok(records)
}

/// Local bookmarks the server does not have, and the folders that contain them (with their
/// full child lists, so other clients can place them).
fn outgoing_bookmarks(conn: &Connection, server: &HashSet<String>) -> rusqlite::Result<Vec<Value>> {
    struct Item {
        id: i64,
        kind: i64,
        parent: i64,
        title: Option<String>,
        added: Option<i64>,
        guid: String,
        url: Option<String>,
    }
    let mut statement = conn.prepare(
        "SELECT b.id, b.type, b.parent, b.title, b.dateAdded, b.guid, p.url
         FROM moz_bookmarks b LEFT JOIN moz_places p ON p.id = b.fk
         WHERE b.guid != 'tags________' AND b.parent != 4 ORDER BY b.parent, b.position",
    )?;
    let items = statement
        .query_map([], |row| {
            Ok(Item {
                id: row.get(0)?,
                kind: row.get(1)?,
                parent: row.get(2)?,
                title: row.get(3)?,
                added: row.get(4)?,
                guid: row.get(5)?,
                url: row.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let by_id: HashMap<i64, &Item> = items.iter().map(|item| (item.id, item)).collect();
    let mut children: HashMap<i64, Vec<&str>> = HashMap::new();
    for item in &items {
        children.entry(item.parent).or_default().push(sync_id(&item.guid));
    }
    let mut send: Vec<&Item> = items
        .iter()
        .filter(|item| item.guid != "root________" && !server.contains(sync_id(&item.guid)))
        .collect();
    let parents: Vec<&Item> = send
        .iter()
        .filter_map(|item| by_id.get(&item.parent).copied())
        .filter(|parent| parent.guid != "root________")
        .collect();
    send.extend(parents);
    let mut seen = HashSet::new();
    send.retain(|item| seen.insert(item.id));
    Ok(send
        .into_iter()
        .map(|item| {
            let parent = by_id.get(&item.parent).map_or("places", |parent| sync_id(&parent.guid));
            let mut record = json!({
                "id": sync_id(&item.guid),
                "parentid": parent,
                "title": item.title.clone().unwrap_or_default(),
                "dateAdded": item.added.unwrap_or(0) / 1000,
            });
            match item.kind {
                2 => {
                    record["type"] = "folder".into();
                    record["children"] = json!(children.get(&item.id).cloned().unwrap_or_default());
                },
                3 => record["type"] = "separator".into(),
                _ => {
                    record["type"] = "bookmark".into();
                    record["bmkUri"] = item.url.clone().unwrap_or_default().into();
                },
            }
            record
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_round_trip() {
        let keys = sync_key_bundle(&[7; 32]);
        let record = json!({"id": "abc", "histUri": "https://example.com/"});
        assert_eq!(decrypt(&keys, &encrypt(&keys, &record)).unwrap(), record);
        let other = sync_key_bundle(&[8; 32]);
        assert!(decrypt(&other, &encrypt(&keys, &record)).is_err());
    }

    #[test]
    fn hawk_matches_the_specification_example() {
        // From the Hawk README: GET /resource/1?b=1&a=2 on example.com:8000.
        let url = Url::parse("http://example.com:8000/resource/1?b=1&a=2").unwrap();
        let header = hawk_header("dh37fgj492je", b"werxhqb98rpaxn39848xrunpaw3489ruxnpa98w4rxn", "GET", &url, None, 1353832234, "j4h3g2", "some-app-ext-data");
        assert!(header.contains(r#"mac="6R4rV5iE+NPoym+WwjeHzjAGXUtLNIxmo1vpMofpLAE=""#), "{header}");
    }

    #[test]
    fn refuses_mozilla_servers() {
        for url in ["https://token.services.mozilla.com/1.0/sync/1.5", "https://accounts.firefox.com/"] {
            let error = http("GET", &Url::parse(url).unwrap(), &[], None).err().unwrap();
            assert!(error.contains("self-hosted"), "{error}");
        }
        assert_eq!(local_guid("menu"), "menu________");
        assert_eq!(sync_id("toolbar_____"), "toolbar");
    }

    #[test]
    fn chunked_responses() {
        let response = parse_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\n{\"a\r\n4\r\n\":1}\r\n0\r\n\r\n").unwrap();
        assert_eq!(response.json().unwrap(), json!({"a": 1}));
    }
}
