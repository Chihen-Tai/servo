/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://privacycg.github.io/storage-access/#the-document-object
partial interface Document {
  [Pref="dom_storage_access_enabled"] Promise<boolean> hasStorageAccess();
  [Pref="dom_storage_access_enabled"] Promise<undefined> requestStorageAccess();
};
