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
pub use crate::content_disposition::{
    content_disposition_filename, is_attachment, sanitize_filename,
};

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
