/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Downloads: deciding that a response is saved instead of rendered, asking the embedder where
//! to save it, and streaming the body to `<name>.part` in the network thread pool.
//!
//! <https://html.spec.whatwg.org/multipage/#process-a-navigate-response> ("should download")
//! and <https://html.spec.whatwg.org/multipage/#downloading-hyperlinks>.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use content_security_policy as csp;
use embedder_traits::{DownloadId, DownloadInfo, DownloadUpdate, GenericEmbedderProxy};
use headers::{ContentLength, ContentType, HeaderMapExt};
use http::StatusCode;
use http::header::{CONTENT_DISPOSITION, CONTENT_ENCODING, HeaderMap, HeaderValue};
use mime::Mime;
use net_traits::http_status::HttpStatus;
use net_traits::mime_classifier::{MediaType, MimeClassifier};
use net_traits::request::{Initiator, Request, RequestMode};
use net_traits::response::Response;
use net_traits::{FetchResponseMsg, FetchTaskTarget};
use servo_base::generic_channel::GenericCallback;
use servo_url::ServoUrl;
use tokio::io::AsyncWriteExt;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;

use crate::async_runtime::spawn_task;
use crate::embedder::NetToEmbedderMsg;
use crate::fetch::methods::CancellationListener;

const PROGRESS_INTERVAL: Duration = Duration::from_millis(200);

/// Whether `request`'s response is saved to a file rather than handed to its requester: a
/// fetch for `<a download>`, or a successful navigation response that is an attachment or of a
/// type that cannot be rendered.
pub(crate) fn is_download(request: &Request, status: &HttpStatus, headers: &HeaderMap) -> bool {
    if request.initiator == Initiator::Download {
        return true;
    }
    if request.mode != RequestMode::Navigate ||
        !status.in_range(200..300) ||
        status.in_range(204..=205)
    {
        return false;
    }
    let attachment = headers
        .get(CONTENT_DISPOSITION)
        .is_some_and(|value| is_attachment(&lossy(value)));
    attachment ||
        headers
            .typed_get::<ContentType>()
            .map(Mime::from)
            .is_some_and(|mime| !renders(&mime))
}

/// Whether a document of this type can be shown. Types that the browsing-context sniffer
/// replaces are left to it.
fn renders(mime: &Mime) -> bool {
    if matches!(
        mime.essence_str(),
        "unknown/unknown" | "application/unknown" | "*/*"
    ) {
        return true;
    }
    !matches!(
        MimeClassifier::get_media_type(mime),
        None | Some(MediaType::Font)
    )
}

fn lossy(value: &HeaderValue) -> String {
    String::from_utf8_lossy(value.as_bytes()).into_owned()
}

// The parsing below is ported from Chromium's `net/http/http_content_disposition.cc`, which
// copes with the broken headers found on real servers (unknown types, a missing type, RFC 2047
// and percent-escaped file names):
//   Copyright 2012 The Chromium Authors. Use of this source code is governed by a BSD-style
//   license (BSD-3-Clause) that can be found at https://chromium.googlesource.com/chromium/src/+/main/LICENSE

fn is_token(value: &str) -> bool {
    !value.is_empty() &&
        value
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && !b"()<>@,;:\\\"/[]?={}".contains(&byte))
}

/// Split a `Content-Disposition` value into its lowercase type and its parameters. A value
/// that does not start with a token type, such as `filename=a.txt`, is all parameters.
/// <https://www.rfc-editor.org/rfc/rfc6266#section-4.1>
fn parse_parameters(value: &str) -> (String, Vec<(String, String)>) {
    let (first, rest) = value.split_once(';').unwrap_or((value, ""));
    if !is_token(first.trim()) {
        return (String::new(), parse_parameter_list(&format!(";{value}")));
    }
    (
        first.trim().to_ascii_lowercase(),
        parse_parameter_list(&format!(";{rest}")),
    )
}

/// `;name=value;name="quoted"...`, starting at a `;`.
fn parse_parameter_list(list: &str) -> Vec<(String, String)> {
    let mut chars = list.chars().peekable();
    let mut parameters = Vec::new();
    // Each round starts on a `;` or at the end.
    while chars.next().is_some() {
        let mut name = String::new();
        while let Some(c) = chars.next_if(|c| *c != '=' && *c != ';') {
            name.push(c);
        }
        let mut parameter_value = String::new();
        if chars.next_if_eq(&'=').is_some() {
            while chars.next_if(|c| c.is_whitespace()).is_some() {}
            if chars.next_if_eq(&'"').is_some() {
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => parameter_value.extend(chars.next()),
                        c => parameter_value.push(c),
                    }
                }
                while chars.next_if(|c| *c != ';').is_some() {}
            } else {
                while let Some(c) = chars.next_if(|c| *c != ';') {
                    parameter_value.push(c);
                }
                parameter_value.truncate(parameter_value.trim_end().len());
            }
        }
        parameters.push((name.trim().to_ascii_lowercase(), parameter_value));
    }
    parameters
}

/// Unknown disposition types are treated as `attachment` (RFC 6266 section 4.2).
pub fn is_attachment(value: &str) -> bool {
    let (kind, _) = parse_parameters(value);
    !kind.is_empty() && kind != "inline"
}

/// The file name a `Content-Disposition` value asks for; `filename*` wins over `filename`.
pub fn content_disposition_filename(value: &str) -> Option<String> {
    let (_, parameters) = parse_parameters(value);
    let find = |wanted: &str| {
        parameters
            .iter()
            .find(|(name, _)| name == wanted)
            .map(|(_, value)| value.as_str())
    };
    find("filename*")
        .and_then(decode_ext_value)
        .or_else(|| find("filename").map(decode_filename_value))
        .filter(|name| !name.trim().is_empty())
}

fn decode_charset(charset: &str, bytes: Vec<u8>) -> Option<String> {
    if charset.eq_ignore_ascii_case("utf-8") {
        String::from_utf8(bytes).ok()
    } else if ["iso-8859-1", "latin1", "us-ascii"]
        .iter()
        .any(|name| charset.eq_ignore_ascii_case(name))
    {
        Some(bytes.into_iter().map(char::from).collect())
    } else {
        None
    }
}

/// `charset'language'percent-encoded`. <https://www.rfc-editor.org/rfc/rfc8187#section-3.2>
fn decode_ext_value(value: &str) -> Option<String> {
    let mut parts = value.splitn(3, '\'');
    let charset = parts.next()?;
    let _language = parts.next()?;
    decode_charset(
        charset,
        percent_encoding::percent_decode_str(parts.next()?).collect(),
    )
}

/// A plain `filename` value: RFC 2047 encoded words, percent-escaped UTF-8 (as IE sent it), or
/// the value as is.
fn decode_filename_value(value: &str) -> String {
    if let Some(decoded) = decode_rfc2047(value) {
        return decoded;
    }
    match percent_encoding::percent_decode_str(value).decode_utf8() {
        Ok(decoded) => decoded.into_owned(),
        Err(_) => value.to_owned(),
    }
}

/// `=?charset?B?base64?=` or `=?charset?Q?quoted-printable?=` words separated by whitespace.
/// <https://www.rfc-editor.org/rfc/rfc2047#section-4>
fn decode_rfc2047(value: &str) -> Option<String> {
    use base64::Engine;
    let mut decoded = String::new();
    for word in value.split_whitespace() {
        let inner = word.strip_prefix("=?")?.strip_suffix("?=")?;
        let mut parts = inner.splitn(3, '?');
        let (charset, encoding, text) = (parts.next()?, parts.next()?, parts.next()?);
        let bytes = match encoding {
            "B" | "b" => base64::engine::general_purpose::STANDARD
                .decode(text)
                .ok()?,
            "Q" | "q" => {
                let mut bytes = Vec::new();
                let mut input = text.bytes();
                while let Some(byte) = input.next() {
                    match byte {
                        b'_' => bytes.push(b' '),
                        b'=' => {
                            let hex = [input.next()?, input.next()?];
                            bytes.push(
                                u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?,
                            );
                        },
                        byte => bytes.push(byte),
                    }
                }
                bytes
            },
            _ => return None,
        };
        decoded.push_str(&decode_charset(charset, bytes)?);
    }
    (!decoded.is_empty()).then_some(decoded)
}

/// The name to save a download as: the `Content-Disposition` file name, else the `download`
/// attribute, else the last segment of the URL path.
pub fn suggested_filename(
    headers: &HeaderMap,
    download_attribute: Option<&str>,
    url: &ServoUrl,
) -> String {
    let from_url = || {
        if !matches!(url.scheme(), "http" | "https" | "file") {
            return None;
        }
        let segment = url.path_segments()?.next_back()?;
        Some(
            percent_encoding::percent_decode_str(segment)
                .decode_utf8_lossy()
                .into_owned(),
        )
    };
    let name = headers
        .get(CONTENT_DISPOSITION)
        .and_then(|value| content_disposition_filename(&lossy(value)))
        .or_else(|| {
            download_attribute
                .filter(|name| !name.trim().is_empty())
                .map(str::to_owned)
        })
        .or_else(from_url)
        .unwrap_or_default();
    sanitize_filename(&name)
}

/// Make `name` safe as a single file name, following Gecko's
/// `nsExternalHelperAppService::SanitizeFileName` (MPL-2.0): path separators, characters
/// reserved on common file systems, `%` and invisible formatting characters become `_`; control
/// characters are dropped; whitespace is collapsed; leading dots (hidden files) and trailing
/// dots and spaces are trimmed; the name is cut to 255 bytes keeping its extension; and
/// extensions that act as shortcuts or launchers get `.download` appended.
pub fn sanitize_filename(name: &str) -> String {
    const MAX_BYTES: usize = 255;
    let is_format = |c: char| {
        matches!(c, '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' |
            '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206f}')
    };
    let mut sanitized = String::new();
    let mut last_was_space = false;
    for c in name.chars() {
        if matches!(
            c,
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '%'
        ) || is_format(c)
        {
            sanitized.push('_');
        } else if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
            continue;
        } else if c.is_whitespace() || c == '\u{feff}' {
            if sanitized.is_empty() || last_was_space {
                continue;
            }
            sanitized.push(' ');
        } else if c == '.' && sanitized.is_empty() {
            continue;
        } else {
            sanitized.push(c);
        }
        last_was_space = sanitized.ends_with(' ');
    }
    sanitized.truncate(sanitized.trim_end_matches([' ', '.']).len());

    let (mut stem, extension) = match sanitized.rfind('.') {
        Some(dot) => (
            sanitized[..dot].to_owned(),
            sanitized[dot..].replace(' ', ""),
        ),
        None => (sanitized.clone(), String::new()),
    };
    let suffix = if [".lnk", ".local", ".url", ".scf", ".desktop"]
        .iter()
        .any(|dangerous| extension.eq_ignore_ascii_case(dangerous))
    {
        ".download"
    } else {
        ""
    };
    let (extension, limit) = if extension.len() + suffix.len() >= MAX_BYTES {
        (String::new(), MAX_BYTES - suffix.len())
    } else {
        let limit = MAX_BYTES - extension.len() - suffix.len();
        (extension, limit)
    };
    if stem.len() > limit {
        while stem.len() > limit {
            stem.pop();
        }
        stem.truncate(stem.trim_end_matches([' ', '.']).len());
    }
    if stem.is_empty() && extension.is_empty() {
        return "download".into();
    }
    stem + &extension + suffix
}

/// `<path>.part`, where a download is written until it is complete.
fn part_path(path: &Path) -> PathBuf {
    let mut part = path.as_os_str().to_owned();
    part.push(".part");
    PathBuf::from(part)
}

enum Body {
    Chunk(Bytes),
    Done,
    Failed(DownloadUpdate),
}

/// A fetch target that turns the response into a download when [`is_download`] says so, and
/// otherwise passes everything on to the navigation listener in script.
pub(crate) struct DownloadTarget {
    /// The script navigation listener; `None` for `<a download>` and embedder requests.
    navigation: Option<GenericCallback<FetchResponseMsg>>,
    download_attribute: Option<String>,
    embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
    cancellation_listener: Arc<CancellationListener>,
    body: Option<UnboundedSender<Body>>,
}

impl DownloadTarget {
    pub(crate) fn new(
        navigation: Option<GenericCallback<FetchResponseMsg>>,
        download_attribute: Option<String>,
        embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
        cancellation_listener: Arc<CancellationListener>,
    ) -> Self {
        Self {
            navigation,
            download_attribute,
            embedder_proxy,
            cancellation_listener,
            body: None,
        }
    }

    fn start(&mut self, request: &Request, response: &Response) {
        let Some(webview_id) = request.target_webview_id else {
            return;
        };
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let headers = &response.headers;
        let url = request.current_url();
        let info = DownloadInfo {
            id: DownloadId(NEXT_ID.fetch_add(1, Ordering::Relaxed)),
            suggested_filename: suggested_filename(
                headers,
                self.download_attribute.as_deref(),
                &url,
            ),
            mime_type: headers
                .typed_get::<ContentType>()
                .map(|content_type| Mime::from(content_type).to_string()),
            expected_size: headers
                .typed_get::<ContentLength>()
                .filter(|_| !headers.contains_key(CONTENT_ENCODING))
                .map(|length| length.0),
            inline: self.navigation.is_some() &&
                !headers
                    .get(CONTENT_DISPOSITION)
                    .is_some_and(|value| is_attachment(&lossy(value))),
            url: url.into_url(),
        };
        let (decision_sender, decision) = oneshot::channel();
        let listener = self.cancellation_listener.clone();
        self.embedder_proxy.send(NetToEmbedderMsg::RequestDownload(
            webview_id,
            info.clone(),
            Arc::new(move || listener.cancel()),
            decision_sender,
        ));
        let (sender, receiver) = unbounded_channel();
        self.body = Some(sender);
        spawn_task(save(
            info,
            receiver,
            decision,
            self.embedder_proxy.clone(),
            self.cancellation_listener.clone(),
        ));

        // End the navigation the way the 204 branch of "process a navigate response" does: no
        // document is created and session history is untouched, so the current page stays.
        if let Some(mut navigation) = self.navigation.take() {
            let no_content = HttpStatus::new(StatusCode::NO_CONTENT, b"No Content".to_vec());
            let mut ended = response.clone();
            if let Some(internal) = ended.internal_response.as_mut() {
                internal.status = no_content.clone();
            }
            ended.status = no_content;
            navigation.process_response(request, &ended);
            navigation.process_response_eof(request, &ended);
        }
    }

    fn send(&self, body: Body) {
        if let Some(sender) = &self.body {
            let _ = sender.send(body);
        }
    }
}

impl FetchTaskTarget for DownloadTarget {
    fn process_request_body(&mut self, request: &Request) {
        if let Some(navigation) = &mut self.navigation {
            navigation.process_request_body(request);
        }
    }

    fn process_response(&mut self, request: &Request, response: &Response) {
        if !response.is_network_error() && is_download(request, &response.status, &response.headers)
        {
            self.start(request, response);
        }
        if let Some(navigation) = &mut self.navigation {
            navigation.process_response(request, response);
        }
    }

    fn process_response_chunk(&mut self, request: &Request, chunk: Bytes) {
        if self.body.is_some() {
            self.send(Body::Chunk(chunk));
        } else if let Some(navigation) = &mut self.navigation {
            navigation.process_response_chunk(request, chunk);
        }
    }

    fn process_response_eof(&mut self, request: &Request, response: &Response) {
        if self.body.is_some() {
            let body = if response.aborted.load(Ordering::Acquire) {
                Body::Failed(DownloadUpdate::Canceled)
            } else if let Some(error) = response.get_network_error() {
                Body::Failed(DownloadUpdate::Failed(format!("{error:?}")))
            } else {
                Body::Done
            };
            self.send(body);
        } else if let Some(navigation) = &mut self.navigation {
            navigation.process_response_eof(request, response);
        }
    }

    fn process_csp_violations(&mut self, request: &Request, violations: Vec<csp::Violation>) {
        if let Some(navigation) = &mut self.navigation {
            navigation.process_csp_violations(request, violations);
        }
    }

    fn process_response_length_hint(&mut self, request: &Request, length: usize) {
        if let Some(navigation) = &mut self.navigation {
            navigation.process_response_length_hint(request, length);
        }
    }
}

/// Wait for the embedder to pick a path, then write the body to `<path>.part` and rename it.
async fn save(
    info: DownloadInfo,
    mut body: UnboundedReceiver<Body>,
    decision: oneshot::Receiver<Option<PathBuf>>,
    embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
    cancellation_listener: Arc<CancellationListener>,
) {
    // Until the embedder answers, HTTP bodies stop being read once the backlog limit is queued
    // (see `CancellationListener::wait_for_download_backlog`).
    let Ok(Some(path)) = decision.await else {
        cancellation_listener.cancel();
        return;
    };
    let part = part_path(&path);
    let notify = |update| embedder_proxy.send(NetToEmbedderMsg::DownloadUpdate(info.id, update));
    let result: std::io::Result<DownloadUpdate> = async {
        let mut file = tokio::fs::File::create(&part).await?;
        let mut received = 0;
        let mut reported = Instant::now();
        while let Some(message) = body.recv().await {
            match message {
                Body::Chunk(bytes) => {
                    file.write_all(&bytes).await?;
                    cancellation_listener.download_chunk_written(bytes.len());
                    received += bytes.len() as u64;
                    if reported.elapsed() >= PROGRESS_INTERVAL {
                        reported = Instant::now();
                        notify(DownloadUpdate::Progress {
                            received,
                            total: info.expected_size,
                        });
                    }
                },
                Body::Done => {
                    file.flush().await?;
                    drop(file);
                    tokio::fs::rename(&part, &path).await?;
                    return Ok(DownloadUpdate::Finished { size: received });
                },
                Body::Failed(update) => return Ok(update),
            }
        }
        Ok(DownloadUpdate::Failed("Interrupted".into()))
    }
    .await;
    let update = result.unwrap_or_else(|error| {
        cancellation_listener.cancel();
        DownloadUpdate::Failed(error.to_string())
    });
    if !matches!(update, DownloadUpdate::Finished { .. }) {
        let _ = tokio::fs::remove_file(&part).await;
    }
    notify(update);
}
