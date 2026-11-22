/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Total Cookie Protection (Firefox's dynamic state partitioning) and Storage Access API grants.
//!
//! A third-party context (an embedded site different from the top-level site) gets a cookie jar
//! of its own per top-level site, unless the user granted it storage access on that site.

use std::path::Path;
use std::sync::Arc;

use net_traits::pub_domains::Site;
use net_traits::request::{Destination, Request};
use parking_lot::RwLock;
use rustc_hash::{FxHashMap, FxHashSet};
use servo_config::pref;

use crate::cookie_storage::CookieStorage;

const JARS_FILE: &str = "cookie_jar_partitioned.json";

#[derive(Default)]
pub struct Partitions {
    /// Cookie jars of third-party contexts, by top-level site.
    jars: RwLock<FxHashMap<String, Arc<RwLock<CookieStorage>>>>,
    /// Storage Access API grants: (top-level site, embedded site).
    grants: RwLock<FxHashSet<(String, String)>>,
}

pub fn site_key(site: &Site) -> String {
    site.serialize()
}

impl Partitions {
    pub fn load(config_dir: Option<&Path>) -> Self {
        let jars: FxHashMap<String, CookieStorage> = config_dir
            .and_then(|dir| servo_base::read_json_from_file(dir, JARS_FILE).ok())
            .unwrap_or_default();
        Self {
            jars: RwLock::new(
                jars.into_iter()
                    .map(|(key, jar)| (key, Arc::new(RwLock::new(jar))))
                    .collect(),
            ),
            grants: Default::default(),
        }
    }

    pub fn save(&self, config_dir: &Path) {
        let jars: FxHashMap<String, CookieStorage> = self
            .jars
            .read()
            .iter()
            .map(|(key, jar)| (key.clone(), jar.read().clone()))
            .collect();
        servo_base::write_json_to_file(&jars, config_dir, JARS_FILE);
    }

    /// The partition (top-level site) whose jar `embedded` uses under `top`, or `None` for the
    /// unpartitioned jar: first-party contexts, granted storage access, or partitioning off.
    pub fn partition(&self, top: Option<&Site>, embedded: &Site) -> Option<String> {
        let top = top.filter(|top| *top != embedded)?;
        if !pref!(network_cookie_partitioning_enabled) {
            return None;
        }
        let top = site_key(top);
        if self
            .grants
            .read()
            .contains(&(top.clone(), site_key(embedded)))
        {
            return None;
        }
        Some(top)
    }

    pub fn jar(&self, partition: &str) -> Arc<RwLock<CookieStorage>> {
        if let Some(jar) = self.jars.read().get(partition) {
            return jar.clone();
        }
        self.jars
            .write()
            .entry(partition.to_owned())
            .or_insert_with(|| Arc::new(RwLock::new(CookieStorage::new(150))))
            .clone()
    }

    /// The top-level site a request is made under, if it may be a third-party request.
    pub fn top_level_site(request: &Request) -> Option<&Site> {
        if request.destination == Destination::Document {
            return None;
        }
        request.client.as_ref()?.network_partition_key.as_ref()
    }

    /// The partition of a request to its current URL.
    pub fn partition_for_request(&self, request: &Request) -> Option<String> {
        let top = Self::top_level_site(request)?;
        self.partition(
            Some(top),
            &Site::from_origin(&request.current_url().origin()),
        )
    }

    /// The partitioned jar for a request to its current URL, or `None` for the main jar.
    pub fn jar_for_request(&self, request: &Request) -> Option<Arc<RwLock<CookieStorage>>> {
        self.partition_for_request(request)
            .map(|partition| self.jar(&partition))
    }

    pub fn has_storage_access(&self, top: &Site, embedded: &Site) -> bool {
        self.partition(Some(top), embedded).is_none()
    }

    pub fn grant_storage_access(&self, top: &Site, embedded: &Site) {
        self.grants
            .write()
            .insert((site_key(top), site_key(embedded)));
    }

    /// Forget all partitioned cookies, or those of the given registrable domains.
    pub fn clear_cookies(&self, sites: Option<&[String]>) {
        match sites {
            None => self.jars.write().clear(),
            Some(sites) => {
                let mut jars = self.jars.write();
                jars.retain(|key, _| {
                    !sites
                        .iter()
                        .any(|site| key.ends_with(&format!("://{site}")))
                });
                for jar in jars.values() {
                    jar.write().delete_cookies_for_sites(&sites.to_vec());
                }
            },
        }
    }

    pub fn clear_cookies_since(&self, since: std::time::SystemTime) {
        for jar in self.jars.read().values() {
            jar.write().delete_cookies_since(since);
        }
    }

    pub fn clear_session_cookies(&self) {
        for jar in self.jars.read().values() {
            jar.write().clear_session_cookies();
        }
    }

    pub fn size_of(&self, ops: &mut malloc_size_of::MallocSizeOfOps) -> usize {
        use malloc_size_of::MallocSizeOf;
        self.jars
            .read()
            .values()
            .map(|jar| jar.read().size_of(ops))
            .sum()
    }
}

#[cfg(test)]
mod tests {
    use servo_url::ServoUrl;

    use super::*;

    fn site(url: &str) -> Site {
        Site::from_origin(&ServoUrl::parse(url).unwrap().origin())
    }

    #[test]
    fn third_party_is_partitioned_until_granted() {
        let partitions = Partitions::default();
        let (a, b) = (site("http://a.test/"), site("http://sub.b.test:8000/"));
        assert_eq!(partitions.partition(Some(&a), &a), None);
        assert_eq!(
            partitions.partition(Some(&a), &site("http://x.a.test/")),
            None
        );
        assert_eq!(partitions.partition(None, &b), None);
        assert_eq!(
            partitions.partition(Some(&a), &b).as_deref(),
            Some("http://a.test")
        );
        assert!(!partitions.has_storage_access(&a, &b));
        partitions.grant_storage_access(&a, &b);
        assert!(partitions.has_storage_access(&a, &b));
        assert_eq!(partitions.partition(Some(&a), &b), None);
        assert!(!partitions.has_storage_access(&site("http://c.test/"), &b));
    }

    #[test]
    fn clear_recent_cookies_reaches_partitions() {
        use std::time::{Duration, SystemTime};

        use net_traits::CookieSource;

        use crate::cookie::ServoCookie;

        let partitions = Partitions::default();
        let url = ServoUrl::parse("http://b.test/").unwrap();
        let jar = partitions.jar("http://a.test");
        let before = SystemTime::now() - Duration::from_secs(1);
        let cookie = ServoCookie::from_cookie_string("id=1", &url, CookieSource::HTTP).unwrap();
        jar.write().push(cookie, &url, CookieSource::HTTP);
        partitions.clear_cookies_since(SystemTime::now() + Duration::from_secs(60));
        assert!(jar.write().cookies_for_url(&url, CookieSource::HTTP).is_some());
        partitions.clear_cookies_since(before);
        assert!(jar.write().cookies_for_url(&url, CookieSource::HTTP).is_none());
    }
}
