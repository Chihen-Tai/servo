/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The Storage Access API: <https://privacycg.github.io/storage-access/>.
//!
//! Third-party documents start with partitioned cookies and storage (Total Cookie Protection).
//! `requestStorageAccess()` asks the user, after a click in the frame, whether the embedded site
//! may use its unpartitioned cookies and storage on this top-level site; net keeps the grant.

use embedder_traits::{AllowOrDeny, EmbedderMsg, PermissionFeature};
use js::context::JSContext;
use js::realm::CurrentRealm;
use net_traits::CoreResourceMsg;
use servo_base::generic_channel::GenericSend;
use servo_config::pref;

use crate::dom::bindings::error::Error;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::document::Document;
use crate::dom::promise::{Promise, RootedPromise};
use crate::routed_promise::{RoutedPromiseListener, callback_promise};

impl Document {
    /// <https://privacycg.github.io/storage-access/#dom-document-hasstorageaccess>
    pub(crate) fn has_storage_access_promise(&self, cx: &mut CurrentRealm) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        if !self.is_fully_active() {
            promise.reject_error(cx, Error::InvalidState(None));
            return promise;
        }
        if !self.origin().is_tuple() {
            promise.resolve_native(cx, &false);
            return promise;
        }
        promise.resolve_native(cx, &self.has_storage_access());
        promise
    }

    /// <https://privacycg.github.io/storage-access/#dom-document-requeststorageaccess>
    pub(crate) fn request_storage_access(&self, cx: &mut CurrentRealm) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        // Steps 4-5: a document that is not fully active, or has an opaque origin, is refused.
        if !self.is_fully_active() {
            promise.reject_error(cx, Error::InvalidState(None));
            return promise;
        }
        if !self.origin().is_tuple() {
            promise.reject_error(cx, Error::NotAllowed(None));
            return promise;
        }
        // Step 7: first-party documents already have access; so do granted pairs.
        let Some((top, own)) = self.third_party_sites() else {
            promise.resolve_native(cx, &());
            return promise;
        };
        if self.has_storage_access() {
            promise.resolve_native(cx, &());
            return promise;
        }
        // Step 13: asking needs transient activation, which is consumed.
        let window = self.window();
        if !window.has_transient_activation() {
            promise.reject_error(
                cx,
                Error::NotAllowed(Some(
                    "requestStorageAccess() needs a user gesture in the frame".into(),
                )),
            );
            return promise;
        }
        window.consume_user_activation();

        let callback = callback_promise(
            &promise,
            self,
            self.global().task_manager().dom_manipulation_task_source(),
        );
        if pref!(dom_storage_access_testing_auto_allow) {
            callback.send(AllowOrDeny::Allow).ok();
            return promise;
        }
        let Some(webview_id) = self.global().webview_id() else {
            promise.reject_error(cx, Error::NotAllowed(None));
            return promise;
        };
        self.send_to_embedder(EmbedderMsg::RequestPermission(
            webview_id,
            PermissionFeature::StorageAccess {
                embedded_site: own.serialize(),
                top_level_site: top.serialize(),
            },
            callback,
        ));
        promise
    }
}

impl RoutedPromiseListener<crate::DomTypeHolder, AllowOrDeny> for Document {
    fn handle_response(&self, cx: &mut JSContext, response: AllowOrDeny, promise: &RootedPromise) {
        match (response, self.third_party_sites()) {
            (AllowOrDeny::Allow, Some((top, own))) => {
                let _ = self
                    .global()
                    .resource_threads()
                    .send(CoreResourceMsg::GrantStorageAccess(top, own));
                self.set_storage_access(true);
                promise.resolve_native(cx, &());
            },
            _ => promise.reject_error(cx, Error::NotAllowed(Some("Storage access denied".into()))),
        }
    }
}
