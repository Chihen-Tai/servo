/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Types shared by the embedder's WebExtensions host and script: the content-script
//! registry, and the messages between extension contexts and the embedder.

use std::sync::{Arc, OnceLock, RwLock};

use serde::{Deserialize, Serialize};
use servo_base::id::BrowsingContextId;
use servo_url::ServoUrl;

use crate::match_pattern::UrlFilter;

/// URL schemes whose documents are extension pages.
pub fn is_extension_scheme(scheme: &str) -> bool {
    matches!(scheme, "chrome-extension" | "moz-extension")
}

/// The internal add-ons manager page, which gets the extension bridge as the
/// pseudo-extension [`ADDONS_PAGE_ID`].
pub const ADDONS_PAGE_URL: &str = "servo:addons";
pub const ADDONS_PAGE_ID: &str = "__addons__";

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum RunAt {
    DocumentStart,
    DocumentEnd,
    DocumentIdle,
}

#[derive(Deserialize, Serialize)]
pub struct ContentScript {
    pub filter: UrlFilter,
    /// (file name for error reports, source)
    pub js: Vec<(String, Arc<str>)>,
    pub css: Vec<Arc<str>>,
    pub run_at: RunAt,
    pub all_frames: bool,
    pub match_about_blank: bool,
    /// MV3 `world: "MAIN"`: run in the page's own global, without extension APIs.
    pub main_world: bool,
}

#[derive(Deserialize, Serialize)]
pub struct ExtensionContent {
    pub id: String,
    /// The host of the extension's origin: the id for `chrome-extension:`, a UUID for
    /// `moz-extension:`.
    pub host: String,
    /// JSON handed to the API shim of every context of this extension.
    pub init: Arc<str>,
    pub content_scripts: Vec<ContentScript>,
}

#[derive(Deserialize, Serialize)]
pub struct ExtensionRuntime {
    /// A JS expression evaluating to `function (send, init, kind)` that installs the
    /// extension APIs on the current global and returns the function that receives
    /// messages from the embedder. `kind` is "page", "content" or "addons".
    pub shim: Arc<str>,
    pub extensions: Vec<ExtensionContent>,
}

/// The registry of this process. The embedder sets it in the main process; with `-M` the
/// constellation hands a copy to each content process when it starts and sends every later
/// change to all of them (see [`set_extension_runtime_listener`]).
static RUNTIME: RwLock<Option<Arc<ExtensionRuntime>>> = RwLock::new(None);
static LISTENER: OnceLock<Box<dyn Fn() + Send + Sync>> = OnceLock::new();

/// Replace the extension registry. `None` when no extension is enabled, which keeps every
/// extension hook in script a single pointer check.
pub fn set_extension_runtime(runtime: Option<Arc<ExtensionRuntime>>) {
    *RUNTIME.write().unwrap() = runtime;
    if let Some(listener) = LISTENER.get() {
        listener();
    }
}

/// Called after every [`set_extension_runtime`] in this process; set once, by the main
/// process in multiprocess mode, to forward the registry to content processes.
pub fn set_extension_runtime_listener(listener: Box<dyn Fn() + Send + Sync>) {
    let _ = LISTENER.set(listener);
}

pub fn extension_runtime() -> Option<Arc<ExtensionRuntime>> {
    RUNTIME.read().unwrap().clone()
}

/// Which context sent an [`ExtensionMessage`]. Filled in by script, never by the sender.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ExtensionSender {
    pub ext_id: String,
    /// An extension page (or the add-ons page) rather than a content script.
    pub page: bool,
    pub frame: BrowsingContextId,
    pub top_level: bool,
    pub url: ServoUrl,
}

/// What the embedder asks the extension worlds of a document to do.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum ExtensionCommand {
    /// Call the world's receive function with `payload`. If the document has no such world,
    /// `if_absent` is sent back to the embedder as if that world had sent it.
    Deliver {
        ext_id: String,
        page: bool,
        payload: String,
        if_absent: Option<String>,
    },
    /// Evaluate `code` in the extension's content-script world (or the main world) and
    /// answer with an `{"type":"executed","requestId":..,"result":..}` message.
    Execute {
        ext_id: String,
        main_world: bool,
        code: String,
        request_id: u64,
    },
    InsertCss {
        ext_id: String,
        css: String,
        user_origin: bool,
    },
    RemoveCss {
        ext_id: String,
        css: String,
    },
}

/// Where an [`ExtensionCommand`] goes within a `WebView`.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub enum ExtensionTarget {
    TopLevel,
    AllFrames,
    Frame(BrowsingContextId),
}
