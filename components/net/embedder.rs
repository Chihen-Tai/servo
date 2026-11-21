/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::path::PathBuf;

use cookie::Cookie;
use embedder_traits::{
    AuthenticationResponse, DownloadCanceller, DownloadId, DownloadInfo, DownloadUpdate,
    EmbedderControlId, FilePickerRequest, WebResourceRequest, WebResourceResponseMsg,
};
use net_traits::CookieOperationId;
use servo_base::id::WebViewId;
use servo_url::ServoUrl;
use tokio::sync::mpsc::UnboundedSender as TokioSender;
use tokio::sync::oneshot::Sender as TokioOneshotSender;

/// Messages sent from the network threads to the embedder.
pub enum NetToEmbedderMsg {
    /// Open file dialog to select files. Set boolean flag to true allows to select multiple files.
    SelectFiles(
        EmbedderControlId,
        FilePickerRequest,
        TokioOneshotSender<Option<Vec<PathBuf>>>,
    ),
    WebResourceRequested(
        Option<WebViewId>,
        WebResourceRequest,
        TokioSender<WebResourceResponseMsg>,
    ),
    /// The response headers of a load arrived (only while an extension listens for them). The
    /// embedder answers whether to cancel the load and, optionally, replacement headers.
    WebResourceHeadersReceived(
        WebViewId,
        WebResourceRequest,
        u16,
        http::HeaderMap,
        TokioOneshotSender<(bool, Option<http::HeaderMap>)>,
    ),
    /// Request authentication for a load or navigation from the embedder.
    RequestAuthentication(
        WebViewId,
        ServoUrl,
        bool, /* for proxy */
        TokioOneshotSender<Option<AuthenticationResponse>>,
    ),
    /// Response to an asynchronous request from SiteDataManager with cookies result.
    EmbedderCookieOperationResponseWithCookies(CookieOperationId, Vec<Cookie<'static>>),
    /// Response to an asynchronous request from SiteDataManager.
    EmbedderCookieOperationResponse(CookieOperationId),
    /// A response is to be saved to a file. The embedder answers with the path to save it to,
    /// or `None` to cancel.
    RequestDownload(
        WebViewId,
        DownloadInfo,
        DownloadCanceller,
        TokioOneshotSender<Option<PathBuf>>,
    ),
    /// Progress or the outcome of an accepted download.
    DownloadUpdate(DownloadId, DownloadUpdate),
}
