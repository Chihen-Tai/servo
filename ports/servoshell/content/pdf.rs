/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The built-in PDF viewer: pdf.js's generic viewer, a resource under `resource:///pdfjs/`.
//! A PDF that a page navigates to reaches the embedder as a download (Servo cannot render the
//! type). Inline PDFs are instead saved to a private temporary file, and the tab opens the viewer
//! at once; the viewer reads the file through `resource:///pdfjs-data/<secret>.pdf`, which
//! answers when the download is complete. Attachments are still downloaded, as in Firefox.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use headers::{ContentType, HeaderMapExt};
use servo::protocol_handler::{Request, ResourceFetchTiming, Response, ResponseBody};
use servo::{DownloadId, DownloadRequest, DownloadUpdate, WebView};
use tokio::sync::watch;
use url::Url;

use super::{ResponseFuture, lock, random_hex};

pub(crate) const VIEWER: &str = "resource:///pdfjs/web/viewer.html";
const DATA_PREFIX: &str = "/pdfjs-data/";

#[derive(Clone, Copy, PartialEq)]
enum State {
    Loading,
    Done,
    Failed,
}

struct Document {
    path: PathBuf,
    download: DownloadId,
    state: watch::Sender<State>,
}

static DOCUMENTS: Mutex<Option<HashMap<String, Document>>> = Mutex::new(None);

thread_local! {
    /// Tabs to show the viewer in, once their download has started.
    static OPEN: RefCell<HashMap<DownloadId, (WebView, Url)>> = RefCell::new(HashMap::new());
}

fn directory() -> PathBuf {
    std::env::temp_dir().join(format!("ferrate-pdf-{}", std::process::id()))
}

/// Show an inline PDF in the viewer instead of downloading it. Returns the request if it is
/// not one.
pub(crate) fn intercept(webview: &WebView, request: DownloadRequest) -> Option<DownloadRequest> {
    let is_pdf = request.mime_type().is_some_and(|mime| {
        mime.split(';').next().unwrap_or_default().trim().eq_ignore_ascii_case("application/pdf")
    });
    if !is_pdf || !request.is_inline() || std::fs::create_dir_all(directory()).is_err() {
        return Some(request);
    }
    let secret = random_hex(16);
    let path = directory().join(format!("{secret}.pdf"));
    let source = request.url().clone();
    let name = request.suggested_filename().to_owned();
    let download = request.accept(path.clone()).id();
    let (state, _) = watch::channel(State::Loading);
    lock(&DOCUMENTS).get_or_insert_with(HashMap::new).insert(
        secret.clone(),
        Document {
            path,
            download,
            state,
        },
    );
    // The tab loads the viewer at the first download update, after the PDF's navigation has
    // ended; loading it now can race with that end and be cancelled.
    let viewer = viewer_url(&secret, &name, &source);
    OPEN.with(|open| open.borrow_mut().insert(download, (webview.clone(), viewer)));
    None
}

/// The PDF is served as `resource:///pdfjs-data/<secret>/<file name>`; the viewer takes its
/// title from the last segment.
fn viewer_url(secret: &str, name: &str, source: &Url) -> Url {
    let mut file = Url::parse(&format!("resource://{DATA_PREFIX}")).expect("valid URL");
    file.path_segments_mut()
        .expect("hierarchical URL")
        .pop_if_empty()
        .push(secret)
        .push(name);
    let mut url = Url::parse(VIEWER).expect("valid URL");
    url.query_pairs_mut()
        .append_pair("file", file.as_str())
        .append_pair("src", source.as_str());
    url
}

/// The PDF a viewer URL shows, for the address bar.
pub(crate) fn source_url(url: &Url) -> Option<Url> {
    if !url.as_str().starts_with(VIEWER) {
        return None;
    }
    super::query_param(url, "src").and_then(|source| Url::parse(&source).ok())
}

/// A download update; `true` if it belongs to a PDF shown in the viewer, which the downloads
/// list does not show.
pub(crate) fn update(id: DownloadId, update: &DownloadUpdate) -> bool {
    if let Some((webview, viewer)) = OPEN.with(|open| open.borrow_mut().remove(&id)) {
        webview.load(viewer);
    }
    let documents = lock(&DOCUMENTS);
    let Some(document) = documents
        .iter()
        .flat_map(HashMap::values)
        .find(|document| document.download == id)
    else {
        return false;
    };
    match update {
        DownloadUpdate::Progress { .. } => {},
        DownloadUpdate::Finished { .. } => {
            document.state.send_replace(State::Done);
        },
        _ => {
            document.state.send_replace(State::Failed);
        },
    }
    true
}

/// `resource:///pdfjs-data/<secret>/<name>`, once the download is complete. The secret is only in
/// the viewer's URL. With `?check`, the answer comes at once and is empty: `application/pdf`
/// for a known secret, `application/x-ferrate-expired` for an unknown one (the viewer was
/// restored after a restart), after which the viewer loads the PDF again.
pub(crate) fn load(request: &Request, path: &str) -> Option<ResponseFuture> {
    let (secret, _name) = path.strip_prefix(DATA_PREFIX)?.split_once('/')?;
    let document = lock(&DOCUMENTS)
        .as_ref()
        .and_then(|documents| documents.get(secret))
        .map(|document| (document.path.clone(), document.state.subscribe()));
    let check = request.current_url().query() == Some("check");
    let (url, timing) = (request.current_url(), request.timing_type());
    Some(Box::pin(async move {
        let mut response = Response::new(url, ResourceFetchTiming::new(timing));
        if check && document.is_some() {
            response.headers.typed_insert(ContentType::from(
                "application/pdf".parse::<mime_guess::mime::Mime>().expect("valid type"),
            ));
            *response.body.lock() = ResponseBody::Done(vec![]);
            return response;
        }
        let Some((path, mut state)) = document else {
            response
                .headers
                .typed_insert(ContentType::from("application/x-ferrate-expired".parse::<mime_guess::mime::Mime>().expect("valid type")));
            *response.body.lock() = ResponseBody::Done(vec![]);
            return response;
        };
        let done = state.wait_for(|state| *state != State::Loading).await.map(|state| *state);
        match (done, tokio::fs::read(&path).await) {
            (Ok(State::Done), Ok(bytes)) => {
                response.headers.typed_insert(ContentType::from("application/pdf".parse::<mime_guess::mime::Mime>().expect("valid type")));
                *response.body.lock() = ResponseBody::Done(bytes);
                response
            },
            _ => Response::network_error(servo::protocol_handler::NetworkError::ResourceLoadError(
                "The PDF could not be loaded".into(),
            )),
        }
    }))
}

/// Remove the temporary files at exit.
pub(crate) fn shutdown() {
    if lock(&DOCUMENTS).take().is_some() {
        let _ = std::fs::remove_dir_all(directory());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewer_urls() {
        let source = Url::parse("https://example.com/a b.pdf?x=1&y").unwrap();
        let viewer = viewer_url("00ff", "a b.pdf", &source);
        assert!(viewer.as_str().starts_with(VIEWER));
        assert_eq!(super::super::query_param(&viewer, "file").as_deref(), Some("resource:///pdfjs-data/00ff/a%20b.pdf"));
        assert_eq!(source_url(&viewer), Some(source));
        assert_eq!(source_url(&Url::parse("https://example.com/").unwrap()), None);
    }
}
