/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The containers (contextual identities) of a profile: their resource and storage threads,
//! started on first use, and the clearing of their data, so that "delete cookies and site
//! data" and "clear cache" reach every container. A container that is not running has its
//! data deleted on disk (`<config>/containers/<id>/`).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use net_traits::ResourceThreads;
use net_traits::pub_domains::registered_domain_name;
use rustc_hash::FxHashMap;
use servo_url::ServoUrl;
use storage_traits::StorageThreads;
use storage_traits::webstorage_thread::WebStorageType;

pub type ContainerThreads = (ResourceThreads, StorageThreads);
/// Starts the resource and storage threads of a container, given its id.
pub type Start = Box<dyn Fn(u32) -> ContainerThreads + Send>;

struct State {
    start: Start,
    started: FxHashMap<u32, ContainerThreads>,
}

impl std::ops::Deref for State {
    type Target = FxHashMap<u32, ContainerThreads>;
    fn deref(&self) -> &Self::Target {
        &self.started
    }
}

pub struct Containers {
    /// `<config>/containers`, if the profile is on disk.
    directory: Option<PathBuf>,
    state: Mutex<State>,
}

impl Containers {
    pub fn new(directory: Option<PathBuf>, start: Start) -> Arc<Self> {
        Arc::new(Self {
            directory,
            state: Mutex::new(State {
                start,
                started: Default::default(),
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// The threads of a container, started if needed.
    pub fn threads(&self, user_context_id: u32) -> ContainerThreads {
        let mut state = self.lock();
        if let Some(threads) = state.started.get(&user_context_id) {
            return threads.clone();
        }
        let threads = (state.start)(user_context_id);
        state.started.insert(user_context_id, threads.clone());
        threads
    }

    pub fn started(&self) -> Vec<ContainerThreads> {
        self.lock().values().cloned().collect()
    }

    /// The containers that are not running but have data on disk.
    fn stopped_on_disk(&self, started: &FxHashMap<u32, ContainerThreads>) -> Vec<(u32, PathBuf)> {
        let Some(entries) = self
            .directory
            .as_deref()
            .and_then(|directory| std::fs::read_dir(directory).ok())
        else {
            return vec![];
        };
        entries
            .filter_map(Result::ok)
            .filter_map(|entry| Some((entry.file_name().to_str()?.parse().ok()?, entry.path())))
            .filter(|(id, _)| !started.contains_key(id))
            .collect()
    }

    /// Delete all cookies, partitioned ones included, and all Web Storage of every container.
    pub fn clear_site_data(&self) {
        let started = self.lock();
        for (resource_threads, storage_threads) in started.values() {
            clear_site_data(resource_threads, storage_threads);
        }
        // Everything a stopped container keeps is site data (cookies, storage, HSTS, auth).
        for (_, directory) in self.stopped_on_disk(&started) {
            let _ = std::fs::remove_dir_all(directory);
        }
    }

    /// Delete all cookies of every container, keeping other site data.
    pub fn clear_cookies(&self) {
        let started = self.lock();
        for (resource_threads, _) in started.values() {
            resource_threads.clear_cookies();
        }
        for (_, directory) in self.stopped_on_disk(&started) {
            remove_cookie_files(&directory);
        }
    }

    /// Delete the cookies of the given sites (registrable domains) in every container.
    pub fn clear_cookies_for_sites(&self, sites: &[&str]) {
        for (resource_threads, _) in self.all_on_disk() {
            resource_threads.clear_cookies_for_sites(sites);
        }
    }

    /// Delete the Web Storage of the given sites in every container.
    pub fn clear_webstorage_for_sites(&self, storage_type: WebStorageType, sites: &[&str]) {
        for (_, storage_threads) in self.all_on_disk() {
            storage_threads.clear_webstorage_for_sites(storage_type, sites);
        }
    }

    /// Delete the cookies created since `since` in every container.
    pub fn clear_cookies_since(&self, since: SystemTime) {
        for (resource_threads, _) in self.all_on_disk() {
            resource_threads.clear_cookies_since(since);
        }
    }

    /// Clear the HTTP cache of every running container (the others keep none).
    pub fn clear_cache(&self) {
        for (resource_threads, _) in self.started() {
            resource_threads.clear_cache();
        }
    }

    /// The threads of every container that runs or has data on disk, starting the others,
    /// for selective clearing that cannot just delete files.
    fn all_on_disk(&self) -> Vec<ContainerThreads> {
        let stopped: Vec<u32> = self
            .stopped_on_disk(&self.lock())
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        for id in stopped {
            self.threads(id);
        }
        self.started()
    }
}

/// Delete all cookies (with the partitioned jars) and all localStorage and sessionStorage of
/// one profile or container.
pub fn clear_site_data(resource_threads: &ResourceThreads, storage_threads: &StorageThreads) {
    resource_threads.clear_cookies();
    for storage_type in [WebStorageType::Local, WebStorageType::Session] {
        let sites: Vec<String> = storage_threads
            .webstorage_origins(storage_type)
            .iter()
            .filter_map(|origin| ServoUrl::parse(&origin.name).ok())
            .filter_map(|url| registered_domain_name(&url).map(|domain| domain.to_string()))
            .collect();
        let sites: Vec<&str> = sites.iter().map(String::as_str).collect();
        storage_threads.clear_webstorage_for_sites(storage_type, &sites);
    }
}

fn remove_cookie_files(directory: &Path) {
    for file in ["cookie_jar.json", "cookie_jar_partitioned.json"] {
        let _ = std::fs::remove_file(directory.join(file));
    }
}
