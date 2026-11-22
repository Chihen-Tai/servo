/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Content features that cost nothing until they are used (ADR-0023): Reader View, the PDF
//! viewer, importing from other browsers and Sync. Their pages are `servo:` URLs served by
//! [`crate::desktop::protocols::servo`]; the scripts and styles they need are resource files.

pub(crate) mod import;
pub(crate) mod pdf;
pub(crate) mod reader;
pub(crate) mod sync;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

use headers::{ContentType, HeaderMapExt};
use serde_json::{Value, json};
use servo::EventLoopWaker;
use servo::protocol_handler::{Request, ResourceFetchTiming, Response, ResponseBody};

struct State {
    profile: Option<PathBuf>,
    waker: Box<dyn EventLoopWaker>,
    token: String,
}

static STATE: OnceLock<State> = OnceLock::new();
static CHANGED: AtomicBool = AtomicBool::new(false);

/// `profile` is the directory with `places.sqlite`; `None` when nothing is kept on disk.
pub(crate) fn init(profile: Option<&Path>, waker: Box<dyn EventLoopWaker>) {
    let _ = STATE.set(State {
        profile: profile.map(Path::to_owned),
        waker,
        token: random_hex(16),
    });
}

pub(crate) fn profile() -> Option<&'static Path> {
    STATE.get()?.profile.as_deref()
}

/// A secret that `servo:` pages get when the user navigates to them, and which their
/// requests to act on the user's data (import, sync) must carry. Web pages can fetch `servo:`
/// URLs, but they never see a page that was loaded by navigation.
pub(crate) fn token() -> &'static str {
    STATE.get().map_or("", |state| state.token.as_str())
}

pub(crate) fn random_hex(bytes: usize) -> String {
    let mut buffer = vec![0; bytes];
    aws_lc_rs::rand::fill(&mut buffer).expect("system random source");
    buffer.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Ask the UI thread to redraw, for state it reads (the Reader View button).
pub(crate) fn notify() {
    CHANGED.store(true, Ordering::Release);
    if let Some(state) = STATE.get() {
        state.waker.wake();
    }
}

pub(crate) fn take_changed() -> bool {
    CHANGED.swap(false, Ordering::Acquire)
}

pub(crate) fn wake() {
    if let Some(state) = STATE.get() {
        state.waker.wake();
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The value of `name` in a URL query.
pub(crate) fn query_param(url: &url::Url, name: &str) -> Option<String> {
    url.query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
}

/// JSON that can sit inside a `<script type="application/json">` element.
pub(crate) fn script_json(value: &serde_json::Value) -> String {
    value
        .to_string()
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
}

pub(crate) type ResponseFuture = Pin<Box<dyn Future<Output = Response> + Send>>;

/// The `servo:` pages of these features, or `None` for other paths.
pub(crate) fn load(request: &Request, path: &str) -> Option<ResponseFuture> {
    let url = request.current_url().into_url();
    let navigation = request.is_navigation_request();
    // Requests that act on the user's data need the token of a page the user navigated to.
    let authorized = query_param(&url, "token").as_deref() == Some(token());
    Some(match path {
        "reader" => {
            let data = reader::page_data(&url, navigation);
            page(request, "reader/reader.html", &[
                ("<!-- reader data -->", script_json(&data)),
                ("<!-- reader settings -->", script_json(&reader::settings())),
            ])
        },
        "reader-settings" => {
            reader::save_settings(&url);
            respond(request, ContentType::json(), b"{}".to_vec())
        },
        "import" => page(request, "import.html", &[(
            "<!-- import data -->",
            script_json(&json!({"token": if navigation { token() } else { "" }})),
        )]),
        "sync" => page(request, "sync.html", &[(
            "<!-- sync data -->",
            script_json(&json!({"token": if navigation { token() } else { "" }})),
        )]),
        "import-sources" | "import-run" | "sync-status" | "sync-run" if !authorized => {
            respond(request, ContentType::json(), br#"{"error":"forbidden"}"#.to_vec())
        },
        "import-sources" => json_response(request, async { import::sources() }),
        "import-run" => {
            let options = import::Options::from_url(&url);
            json_response(request, import::run(options))
        },
        "sync-status" => json_response(request, async { sync::status() }),
        "sync-run" => json_response(request, sync::run()),
        _ => return None,
    })
}

fn page(request: &Request, file: &str, replacements: &[(&str, String)]) -> ResponseFuture {
    let path = crate::resources::resource_protocol_dir_path().join(file);
    let mut html = std::fs::read_to_string(path).unwrap_or_default();
    for (placeholder, value) in replacements {
        html = html.replace(placeholder, value);
    }
    respond(request, ContentType::html(), html.into_bytes())
}

fn respond(request: &Request, content_type: ContentType, body: Vec<u8>) -> ResponseFuture {
    let mut response = Response::new(
        request.current_url(),
        ResourceFetchTiming::new(request.timing_type()),
    );
    response.headers.typed_insert(content_type);
    *response.body.lock() = ResponseBody::Done(body);
    Box::pin(std::future::ready(response))
}

fn json_response(
    request: &Request,
    value: impl Future<Output = Value> + Send + 'static,
) -> ResponseFuture {
    let (url, timing) = (request.current_url(), request.timing_type());
    Box::pin(async move {
        let mut response = Response::new(url, ResourceFetchTiming::new(timing));
        response.headers.typed_insert(ContentType::json());
        *response.body.lock() = ResponseBody::Done(value.await.to_string().into_bytes());
        response
    })
}

/// What the address bar shows: Firefox's `about:reader?url=…`, and a PDF's own URL in the
/// viewer.
pub(crate) fn display_url(url: url::Url) -> url::Url {
    if url.scheme() == "servo" && url.path() == "reader" {
        return url::Url::parse(&url.as_str().replacen("servo:", "about:", 1)).unwrap_or(url);
    }
    pdf::source_url(&url).unwrap_or(url)
}
