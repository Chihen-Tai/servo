/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Firefox-style extension UI: the toolbar's extensions button and pinned action buttons,
//! the unified extensions panel and action popups.

use std::cell::{Cell, RefCell};

use servo::{WebView, WebViewId};

thread_local! {
    static POPUP: RefCell<Option<(String, WebView)>> = const { RefCell::new(None) };
    static REQUESTED_POPUP: RefCell<Option<String>> = const { RefCell::new(None) };
    static NEEDS_REPAINT: Cell<bool> = const { Cell::new(false) };
}

/// The open popup's `WebView`, if `id` is it.
pub(crate) fn popup_webview(id: WebViewId) -> Option<WebView> {
    POPUP.with_borrow(|popup| popup.as_ref().filter(|(_, w)| w.id() == id).map(|(_, w)| w.clone()))
}

/// `action.openPopup()`: open the popup on the next frame.
pub(crate) fn request_popup(ext: &str) {
    REQUESTED_POPUP.with_borrow_mut(|r| *r = Some(ext.to_owned()));
    request_repaint();
}

pub(crate) fn request_repaint() {
    NEEDS_REPAINT.set(true);
}
