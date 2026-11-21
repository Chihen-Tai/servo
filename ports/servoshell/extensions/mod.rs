/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! WebExtensions: installed extensions, their `chrome-extension:`/`moz-extension:` origins and
//! the registry script reads content scripts from. The runtime side (background contexts,
//! messaging, APIs) is in [`host`]. See docs/decisions/0015-extensions.md in Ferrous.

pub(crate) mod host;
pub(crate) mod manifest;
pub(crate) mod package;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use headers::{ContentType, HeaderMapExt};
use log::{info, warn};
use manifest::{Background, Manifest, Messages, World};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use servo::extensions::{
    ContentScript, ExtensionContent, ExtensionRuntime, RunAt, set_extension_runtime,
};
use servo::match_pattern::{MatchPattern, UrlFilter};
use servo::protocol_handler::{
    DoneChannel, FetchContext, NetworkError, ProtocolHandler, Request, RequestOrigin,
    ResourceFetchTiming, Response, ResponseBody,
};

const API_JS: &str = include_str!("api.js");
pub(crate) const BACKGROUND_PAGE: &str = "_generated_background_page.html";
/// The Chromium milestone whose extension API surface Ferrous emulates. It is sent as
/// `prodversion` when downloading from the Chrome Web Store.
pub(crate) const CHROMIUM_API_LEVEL: &str = "140.0.0.0";

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Record {
    pub id: String,
    /// The extension's files: a copy under `<config>/extensions/`, or the source folder of an
    /// unpacked extension.
    pub dir: PathBuf,
    pub enabled: bool,
    /// "crx", "xpi", "zip", "store" or "unpacked".
    pub source: String,
    /// The host of its origin: the id (`chrome-extension:`), or a UUID (`moz-extension:`).
    pub host: String,
    pub scheme: String,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub installed: u64,
}

pub(crate) struct Extension {
    pub record: Record,
    pub manifest: Manifest,
    pub messages: Messages,
}

impl Extension {
    pub(crate) fn base_url(&self) -> String {
        format!("{}://{}/", self.record.scheme, self.record.host)
    }

    pub(crate) fn name(&self) -> &str {
        &self.manifest.name
    }

    pub(crate) fn read(&self, path: &str) -> Option<Vec<u8>> {
        let path = path.trim_start_matches('/');
        if path.split('/').any(|part| part == "..") {
            return None;
        }
        fs::read(self.record.dir.join(path)).ok()
    }

    /// A data URL of the best icon for `size` CSS pixels, from `icons` (falling back to the
    /// manifest's icons).
    pub(crate) fn icon_path(&self, icons: &BTreeMap<u32, String>, size: u32) -> Option<String> {
        let pick = |icons: &BTreeMap<u32, String>| {
            icons
                .range(size..)
                .next()
                .or_else(|| icons.iter().next_back())
                .map(|(_, path)| path.clone())
        };
        pick(icons).or_else(|| pick(&self.manifest.icons))
    }

    pub(crate) fn has_permission(&self, permission: &str) -> bool {
        self.manifest.permissions.iter().any(|p| p == permission)
    }

    /// Whether the extension may read and change pages at `url`.
    pub(crate) fn has_host_permission(&self, url: &url::Url) -> bool {
        self.manifest
            .host_permissions
            .iter()
            .chain(self.manifest.content_scripts.iter().flat_map(|c| c.matches.iter()))
            .filter_map(|pattern| MatchPattern::parse(pattern).ok())
            .any(|pattern| pattern.matches(url))
    }

    pub(crate) fn background_url(&self) -> Option<String> {
        Some(match self.manifest.background.as_ref()? {
            Background::Page(page) => format!("{}{}", self.base_url(), page.trim_start_matches('/')),
            _ => format!("{}{BACKGROUND_PAGE}", self.base_url()),
        })
    }

    pub(crate) fn persistent_background(&self) -> bool {
        match &self.manifest.background {
            Some(Background::Page(_)) => self.manifest.manifest_version == 2,
            Some(Background::Scripts { persistent, .. }) => *persistent,
            _ => false,
        }
    }

    /// The JSON every context of this extension gets as `init`.
    fn init_json(&self) -> String {
        let messages: Value = serde_json::from_str(&self.messages.to_json()).unwrap_or(json!({}));
        json!({
            "id": self.record.id,
            "baseUrl": self.base_url(),
            "manifest": self.manifest.raw,
            "messages": messages,
            "uiLocale": ui_locale(),
            "os": std::env::consts::OS.replace("macos", "mac"),
            "arch": if cfg!(target_arch = "aarch64") { "arm64" } else { "x86-64" },
            "version": env!("CARGO_PKG_VERSION"),
            "serviceWorker": matches!(self.manifest.background, Some(Background::ServiceWorker { .. })),
        })
        .to_string()
    }
}

pub(crate) fn ui_locale() -> String {
    std::env::var("LANG")
        .ok()
        .and_then(|lang| lang.split('.').next().map(|l| l.replace('_', "-")))
        .filter(|l| l.len() >= 2 && l != "C")
        .unwrap_or_else(|| "en-US".to_owned())
}

/// What the protocol handler needs, readable from the net threads.
struct Served {
    dir: PathBuf,
    csp: String,
    background_page: Option<String>,
    /// (resource globs, origins allowed to load them)
    web_accessible: Vec<(Vec<String>, UrlFilter, bool)>,
}

static SERVED: RwLock<BTreeMap<String, Arc<Served>>> = RwLock::new(BTreeMap::new());

thread_local! {
    static EXTENSIONS: RefCell<Option<Extensions>> = const { RefCell::new(None) };
}

/// The installed extensions. Lives on the main thread.
pub(crate) struct Extensions {
    config_dir: PathBuf,
    pub list: Vec<Extension>,
    /// Content scripts added with `scripting.registerContentScripts`, per extension.
    pub registered_scripts: BTreeMap<String, Vec<Value>>,
}

pub(crate) fn with<R>(f: impl FnOnce(&mut Extensions) -> R) -> Option<R> {
    EXTENSIONS.with_borrow_mut(|extensions| extensions.as_mut().map(f))
}

static WAKER: std::sync::OnceLock<Box<dyn servo::EventLoopWaker>> = std::sync::OnceLock::new();

/// Spin the event loop after `delay`, for deadlines the host checks in `host::tick`.
pub(crate) fn wake_after(delay: std::time::Duration) {
    if let Some(waker) = WAKER.get() {
        let waker = waker.clone_box();
        let _ = std::thread::Builder::new().name("ExtensionTimer".into()).spawn(move || {
            std::thread::sleep(delay);
            waker.wake();
        });
    }
}

/// Return freed memory to the OS after `delay`.
pub(crate) fn release_memory_after(delay: std::time::Duration) {
    let _ = std::thread::Builder::new().name("ExtensionTimer".into()).spawn(move || {
        std::thread::sleep(delay);
        servo_allocator::release_free_memory();
    });
}

/// Read the installed extensions. Costs one failed `stat` when none are installed.
pub(crate) fn init(
    config_dir: Option<&Path>,
    install: &[PathBuf],
    waker: Box<dyn servo::EventLoopWaker>,
) {
    let Some(config_dir) = config_dir else {
        return;
    };
    let index = config_dir.join("extensions").join("index.json");
    if !index.exists() && install.is_empty() {
        return;
    }
    let _ = WAKER.set(waker);
    let config_dir = &std::path::absolute(config_dir).unwrap_or_else(|_| config_dir.to_owned());
    let records: Vec<Record> = fs::read(&index)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let registered_scripts = fs::read(config_dir.join("extensions").join("registered-scripts.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let mut extensions = Extensions {
        config_dir: config_dir.to_owned(),
        list: vec![],
        registered_scripts,
    };
    for record in records {
        match load_installed(record) {
            Ok(extension) => extensions.list.push(extension),
            Err(error) => warn!("extensions: skipping an installed extension: {error}"),
        }
    }
    for path in install {
        match extensions.install_path(path) {
            Ok(id) => info!("extensions: installed {id} from {}", path.display()),
            Err(error) => warn!("extensions: could not install {}: {error}", path.display()),
        }
    }
    extensions.apply();
    EXTENSIONS.with_borrow_mut(|slot| *slot = Some(extensions));
}

fn load_installed(record: Record) -> Result<Extension, String> {
    let dir = record.dir.clone();
    let (manifest, messages) =
        Manifest::load(&|path: &str| fs::read(dir.join(path)).ok(), &ui_locale())?;
    Ok(Extension {
        record,
        manifest,
        messages,
    })
}

/// A package checked and ready to install once the user agrees to its permissions.
pub(crate) struct PendingInstall {
    pub id: String,
    pub name: String,
    pub permissions: Vec<String>,
    package: Option<package::Package>,
    source: String,
    /// For unpacked extensions: the folder itself.
    dir: Option<PathBuf>,
    scheme: &'static str,
}

/// Check a package and work out its id. `expected_id` is the id it was requested by (Chrome
/// Web Store installs), which a CRX's verified key must match.
pub(crate) fn prepare_install(
    bytes: &[u8],
    source_path: Option<&Path>,
    expected_id: Option<&str>,
) -> Result<PendingInstall, String> {
    let package = package::read_package(bytes).map_err(|e| e.to_string())?;
    let (manifest, _) = Manifest::load(
        &|path: &str| package.get(path).map(<[u8]>::to_vec),
        &ui_locale(),
    )?;
    let (id, source, scheme) = if let Some(crx) = &package.crx {
        if !crx.signature_verified {
            return Err("the CRX signature does not verify".into());
        }
        if expected_id.is_some_and(|expected| expected != crx.id) {
            return Err(format!("the CRX is signed for {}, not the requested extension", crx.id));
        }
        (crx.id.clone(), if expected_id.is_some() { "store" } else { "crx" }, "chrome-extension")
    } else if let Some(gecko_id) = &manifest.gecko_id {
        (gecko_id.clone(), "xpi", "moz-extension")
    } else if let Some(key) = manifest.key.as_ref().and_then(|key| {
        base64::prelude::BASE64_STANDARD.decode(key.split_whitespace().collect::<String>()).ok()
    }) {
        (package::crx_id_from_public_key(&key), "zip", "chrome-extension")
    } else if is_xpi(source_path) {
        (format!("{}@ferrous", random_uuid()), "xpi", "moz-extension")
    } else {
        let path = source_path.map(Path::to_owned).unwrap_or_else(|| PathBuf::from(&manifest.name));
        (package::id_from_path(&path), "zip", "chrome-extension")
    };
    Ok(PendingInstall {
        id,
        name: manifest.name.clone(),
        permissions: permission_warnings(&manifest),
        package: Some(package),
        source: source.into(),
        dir: None,
        scheme,
    })
}

fn is_xpi(path: Option<&Path>) -> bool {
    path.and_then(Path::extension).is_some_and(|ext| ext.eq_ignore_ascii_case("xpi"))
}

pub(crate) fn prepare_unpacked(dir: &Path) -> Result<PendingInstall, String> {
    let dir = dir.canonicalize().map_err(|e| e.to_string())?;
    let (manifest, _) = Manifest::load(&|path: &str| fs::read(dir.join(path)).ok(), &ui_locale())?;
    let (id, scheme) = match (&manifest.gecko_id, &manifest.key) {
        (Some(gecko_id), _) => (gecko_id.clone(), "moz-extension"),
        (None, Some(key)) => match base64::prelude::BASE64_STANDARD
            .decode(key.split_whitespace().collect::<String>())
        {
            Ok(key) => (package::crx_id_from_public_key(&key), "chrome-extension"),
            Err(_) => (package::id_from_path(&dir), "chrome-extension"),
        },
        _ => (package::id_from_path(&dir), "chrome-extension"),
    };
    Ok(PendingInstall {
        id,
        name: manifest.name.clone(),
        permissions: permission_warnings(&manifest),
        package: None,
        source: "unpacked".into(),
        dir: Some(dir),
        scheme,
    })
}

fn random_uuid() -> String {
    let a = std::collections::hash_map::RandomState::new().build_hasher().finish();
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos());
    let b = hasher.finish();
    let hex = format!("{a:016x}{b:016x}");
    format!("{}-{}-4{}-a{}-{}", &hex[0..8], &hex[8..12], &hex[13..16], &hex[17..20], &hex[20..32])
}

/// Chrome's install prompt wording for what a manifest asks for.
pub(crate) fn permission_warnings(manifest: &Manifest) -> Vec<String> {
    let mut warnings = vec![];
    let hosts: Vec<&String> = manifest
        .host_permissions
        .iter()
        .chain(manifest.content_scripts.iter().flat_map(|c| c.matches.iter()))
        .collect();
    let all = hosts
        .iter()
        .any(|h| matches!(h.as_str(), "<all_urls>" | "*://*/*" | "http://*/*" | "https://*/*"));
    if all {
        warnings.push("Read and change all your data on all websites".to_owned());
    } else {
        let mut names: Vec<String> = hosts
            .iter()
            .filter_map(|h| h.split("://").nth(1)?.split('/').next().map(str::to_owned))
            .collect();
        names.sort();
        names.dedup();
        if !names.is_empty() {
            warnings.push(format!("Read and change your data on {}", names.join(", ")));
        }
    }
    for (permission, warning) in [
        ("declarativeNetRequest", "Block content on any page"),
        ("declarativeNetRequestWithHostAccess", "Block content on any page"),
        ("tabs", "Read your browsing history"),
        ("webNavigation", "Read your browsing history"),
        ("history", "Read and change your browsing history on all your signed-in devices"),
        ("bookmarks", "Read and change your bookmarks"),
        ("downloads", "Manage your downloads"),
        ("notifications", "Display notifications"),
        ("clipboardRead", "Read data you copy and paste"),
        ("clipboardWrite", "Modify data you copy and paste"),
        ("management", "Manage your apps, extensions, and themes"),
        ("privacy", "Change your privacy-related settings"),
        ("geolocation", "Detect your physical location"),
        ("nativeMessaging", "Communicate with cooperating native applications"),
        ("userScripts", "Run scripts you add on the websites you visit"),
        ("fontSettings", "Read and change your font settings"),
        ("contentSettings", "Change your settings that control websites' access to features"),
    ] {
        if manifest.permissions.iter().any(|p| p == permission) &&
            !warnings.iter().any(|w| w == warning)
        {
            warnings.push(warning.to_owned());
        }
    }
    warnings
}

impl Extensions {
    pub(crate) fn get(&self, id: &str) -> Option<&Extension> {
        self.list.iter().find(|e| e.record.id == id)
    }

    fn save(&self) {
        let dir = self.config_dir.join("extensions");
        let _ = fs::create_dir_all(&dir);
        let records: Vec<&Record> = self.list.iter().map(|e| &e.record).collect();
        let _ = fs::write(dir.join("index.json"), serde_json::to_vec_pretty(&records).unwrap());
        // `persistAcrossSessions: false` registrations (and Firefox's `contentScripts`) last
        // for this session only.
        let persistent: BTreeMap<&String, Vec<&Value>> = self
            .registered_scripts
            .iter()
            .map(|(id, scripts)| (id, scripts.iter().filter(|s| s["persistAcrossSessions"] != false).collect()))
            .collect();
        let _ = fs::write(dir.join("registered-scripts.json"), serde_json::to_vec(&persistent).unwrap());
    }

    pub(crate) fn data_dir(&self, id: &str) -> PathBuf {
        self.config_dir.join("extensions").join("data").join(sanitize(id))
    }

    /// Install a `.crx`, `.xpi` or `.zip` file, or an unpacked folder, without asking: for
    /// `--install-extension`.
    pub(crate) fn install_path(&mut self, path: &Path) -> Result<String, String> {
        let pending = if path.is_dir() {
            prepare_unpacked(path)?
        } else {
            prepare_install(&fs::read(path).map_err(|e| e.to_string())?, Some(path), None)?
        };
        info!(
            "extensions: installing \"{}\", which can: {}",
            pending.name,
            pending.permissions.join("; ")
        );
        self.commit(pending)
    }

    pub(crate) fn commit(&mut self, pending: PendingInstall) -> Result<String, String> {
        let previous = self.list.iter().position(|e| e.record.id == pending.id);
        let previous_record = previous.map(|i| self.list.remove(i).record);
        let dir = match (&pending.dir, &pending.package) {
            (Some(dir), _) => dir.clone(),
            (None, Some(package)) => {
                let dir = self.config_dir.join("extensions").join(sanitize(&pending.id));
                let _ = fs::remove_dir_all(&dir);
                package::extract_to(package, &dir).map_err(|e| e.to_string())?;
                dir
            },
            (None, None) => return Err("nothing to install".into()),
        };
        let host = match (&previous_record, pending.scheme) {
            (Some(record), _) if record.scheme == pending.scheme => record.host.clone(),
            (_, "moz-extension") => random_uuid(),
            _ => pending.id.clone(),
        };
        let record = Record {
            id: pending.id.clone(),
            dir,
            enabled: true,
            source: pending.source,
            host,
            scheme: pending.scheme.into(),
            pinned: previous_record.as_ref().is_some_and(|r| r.pinned),
            installed: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
        };
        let extension = load_installed(record)?;
        self.list.push(extension);
        self.save();
        self.apply();
        host::extension_installed(&pending.id, previous_record.is_some());
        Ok(pending.id)
    }

    pub(crate) fn set_enabled(&mut self, id: &str, enabled: bool) {
        if let Some(extension) = self.list.iter_mut().find(|e| e.record.id == id) {
            extension.record.enabled = enabled;
        }
        self.save();
        self.apply();
        host::extension_changed(id);
    }

    pub(crate) fn set_pinned(&mut self, id: &str, pinned: bool) {
        if let Some(extension) = self.list.iter_mut().find(|e| e.record.id == id) {
            extension.record.pinned = pinned;
        }
        self.save();
    }

    pub(crate) fn remove(&mut self, id: &str) {
        let Some(index) = self.list.iter().position(|e| e.record.id == id) else {
            return;
        };
        let extension = self.list.remove(index);
        if extension.record.source != "unpacked" {
            let _ = fs::remove_dir_all(&extension.record.dir);
        }
        let _ = fs::remove_dir_all(self.data_dir(id));
        self.registered_scripts.remove(id);
        self.save();
        self.apply();
        host::extension_changed(id);
    }

    pub(crate) fn set_registered_scripts(&mut self, id: &str, scripts: Vec<Value>) {
        self.registered_scripts.insert(id.to_owned(), scripts);
        self.save();
        self.apply();
    }

    pub(crate) fn enabled(&self) -> impl Iterator<Item = &Extension> {
        self.list.iter().filter(|e| e.record.enabled)
    }

    /// Publish the enabled extensions to script (content scripts, API shim), to the
    /// protocol handler and to the network layer (DNR rules).
    pub(crate) fn apply(&self) {
        let mut served = BTreeMap::new();
        let mut contents = vec![];
        for extension in self.enabled() {
            served.insert(extension.record.host.clone(), Arc::new(served_for(extension)));
            let mut content_scripts: Vec<ContentScript> = extension
                .manifest
                .content_scripts
                .iter()
                .map(|decl| ContentScript {
                    filter: UrlFilter::new(
                        &decl.matches,
                        &decl.exclude_matches,
                        &decl.include_globs,
                        &decl.exclude_globs,
                    ),
                    js: read_sources(extension, &decl.js),
                    css: read_sources(extension, &decl.css).into_iter().map(|(_, s)| s).collect(),
                    run_at: match decl.run_at {
                        manifest::RunAt::DocumentStart => RunAt::DocumentStart,
                        manifest::RunAt::DocumentEnd => RunAt::DocumentEnd,
                        manifest::RunAt::DocumentIdle => RunAt::DocumentIdle,
                    },
                    all_frames: decl.all_frames,
                    match_about_blank: decl.match_about_blank || decl.match_origin_as_fallback,
                    main_world: decl.world == World::Main,
                })
                .collect();
            for script in self.registered_scripts.get(&extension.record.id).into_iter().flatten() {
                content_scripts.push(registered_script(extension, script));
            }
            contents.push(ExtensionContent {
                id: extension.record.id.clone(),
                host: extension.record.host.clone(),
                init: extension.init_json().into(),
                content_scripts,
            });
        }
        *SERVED.write().unwrap() = served;
        set_extension_runtime((!contents.is_empty()).then(|| {
            Arc::new(ExtensionRuntime {
                shim: API_JS.into(),
                extensions: contents,
            })
        }));
        host::update_dnr(self);
    }
}

fn sanitize(id: &str) -> String {
    id.chars()
        .map(|c| if c.is_ascii_alphanumeric() || "-_.@".contains(c) { c } else { '_' })
        .collect()
}

fn read_sources(extension: &Extension, paths: &[String]) -> Vec<(String, Arc<str>)> {
    paths
        .iter()
        .filter_map(|path| {
            let bytes = extension.read(path);
            if bytes.is_none() {
                warn!("extensions: {} has no file {path}", extension.record.id);
            }
            let source = String::from_utf8_lossy(&bytes?).into_owned();
            Some((format!("{}{}", extension.base_url(), path.trim_start_matches('/')), source.into()))
        })
        .collect()
}

/// A `scripting.registerContentScripts` entry as a content script.
fn registered_script(extension: &Extension, script: &Value) -> ContentScript {
    let strings = |key: &str| -> Vec<String> {
        script[key]
            .as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
            .unwrap_or_default()
    };
    // Entries are file names (`scripting`) or `{file}` / `{code}` objects (Firefox's
    // `contentScripts.register`).
    let sources = |key: &str| -> Vec<(String, Arc<str>)> {
        let entries = script[key].as_array().cloned().unwrap_or_default();
        entries
            .iter()
            .enumerate()
            .flat_map(|(i, entry)| match entry.get("code").and_then(Value::as_str) {
                Some(code) => {
                    let name = format!("{}{}/{key}{i}", extension.base_url(), script["id"].as_str().unwrap_or_default());
                    vec![(name, Arc::from(code))]
                },
                None => {
                    let file = entry.as_str().or_else(|| entry["file"].as_str()).unwrap_or_default();
                    read_sources(extension, &[file.to_owned()])
                },
            })
            .collect()
    };
    ContentScript {
        filter: UrlFilter::new(&strings("matches"), &strings("excludeMatches"), &[], &[]),
        js: sources("js"),
        css: sources("css").into_iter().map(|(_, s)| s).collect(),
        run_at: match script["runAt"].as_str() {
            Some("document_start") => RunAt::DocumentStart,
            Some("document_end") => RunAt::DocumentEnd,
            _ => RunAt::DocumentIdle,
        },
        all_frames: script["allFrames"].as_bool().unwrap_or(false),
        match_about_blank: script["matchOriginAsFallback"].as_bool().or(script["matchAboutBlank"].as_bool()).unwrap_or(false),
        main_world: script["world"].as_str() == Some("MAIN"),
    }
}

fn served_for(extension: &Extension) -> Served {
    let manifest = &extension.manifest;
    let csp = manifest.extension_pages_csp.clone().unwrap_or_else(|| {
        if manifest.manifest_version >= 3 {
            "script-src 'self' 'wasm-unsafe-eval'; object-src 'self';".into()
        } else {
            // Firefox's MV2 default (`extensions.webextensions.default-content-security-policy`)
            // allows WebAssembly, as Chrome's does.
            "script-src 'self' 'wasm-unsafe-eval' blob: filesystem:; object-src 'self' blob: filesystem:;".into()
        }
    });
    // The CSP crate takes origins from the `url` crate, for which every non-special scheme is
    // opaque, so 'self' never matches an extension URL: name the origin explicitly.
    let own = format!("'self' {}://{}", extension.record.scheme, extension.record.host);
    let csp = csp.replace("'self'", &own);
    let background_page = match &manifest.background {
        Some(Background::Scripts { scripts, module, .. }) => Some(background_html(scripts, *module)),
        Some(Background::ServiceWorker { script, module }) => {
            Some(background_html(std::slice::from_ref(script), *module))
        },
        _ => None,
    };
    Served {
        dir: extension.record.dir.clone(),
        csp,
        background_page,
        web_accessible: manifest
            .web_accessible_resources
            .iter()
            .map(|war| {
                let all = war.matches.is_empty() && war.extension_ids.iter().any(|id| id == "*");
                (
                    war.resources.iter().map(|r| r.trim_start_matches('/').to_owned()).collect(),
                    UrlFilter::new(&war.matches, &[], &[], &[]),
                    all,
                )
            })
            .collect(),
    }
}

fn background_html(scripts: &[String], module: bool) -> String {
    let kind = if module { r#" type="module""# } else { "" };
    let tags: String = scripts
        .iter()
        .map(|s| format!(r#"<script src="/{}"{kind}></script>"#, s.trim_start_matches('/').replace('"', "%22")))
        .collect();
    format!("<!DOCTYPE html><meta charset=\"utf-8\"><title>background</title>{tags}")
}

/// Serves `chrome-extension://<id>/` and `moz-extension://<uuid>/` from the unpacked files.
/// Other origins may load only `web_accessible_resources`.
#[derive(Default)]
pub(crate) struct ExtensionProtocolHandler;

impl ProtocolHandler for ExtensionProtocolHandler {
    fn is_fetchable(&self) -> bool {
        true
    }

    fn is_secure(&self) -> bool {
        true
    }

    fn load(
        &self,
        request: &mut Request,
        _done_chan: &mut DoneChannel,
        _context: &FetchContext,
    ) -> Pin<Box<dyn Future<Output = Response> + Send>> {
        let url = request.current_url();
        let error = |message: &str| -> Pin<Box<dyn Future<Output = Response> + Send>> {
            Box::pin(std::future::ready(Response::network_error(
                NetworkError::ResourceLoadError(message.to_owned()),
            )))
        };
        let Some(served) = url.host_str().and_then(|host| SERVED.read().unwrap().get(host).cloned())
        else {
            return error("Unknown or disabled extension");
        };
        let path = url.path().trim_start_matches('/');
        if path.split('/').any(|part| part == ".." || part.contains('\\')) {
            return error("Invalid path");
        }
        if !may_load(&served, request, path) {
            return error("Denying load: the resource is not web accessible");
        }
        let (bytes, file) = if path == BACKGROUND_PAGE {
            match &served.background_page {
                Some(html) => (html.clone().into_bytes(), PathBuf::from("page.html")),
                None => return error("No background page"),
            }
        } else {
            let file = served.dir.join(if path.is_empty() { "index.html" } else { path });
            match fs::read(&file) {
                Ok(bytes) => (bytes, file),
                Err(_) => return error("Not found"),
            }
        };
        let mut response = Response::new(url, ResourceFetchTiming::new(request.timing_type()));
        let mime = mime_guess::from_path(&file).first_or_octet_stream();
        let is_html = mime.essence_str() == "text/html";
        response.headers.typed_insert(ContentType::from(mime));
        if is_html {
            if let Ok(value) = served.csp.parse() {
                response.headers.insert("content-security-policy", value);
            }
        }
        *response.body.lock() = ResponseBody::Done(bytes);
        Box::pin(std::future::ready(response))
    }
}

fn may_load(served: &Served, request: &Request, path: &str) -> bool {
    let RequestOrigin::Origin(origin) = &request.origin else {
        // Loads the browser starts (address bar, extension UI) carry no origin.
        return true;
    };
    let url = request.current_url();
    let own = format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default());
    if origin.ascii_serialization() == own {
        return true;
    }
    let initiator = url::Url::parse(&origin.ascii_serialization()).ok();
    if !origin.is_tuple() && request.is_navigation_request() {
        return true;
    }
    served.web_accessible.iter().any(|(resources, matches, all)| {
        resources.iter().any(|glob| servo::match_pattern::glob_matches(glob, path)) &&
            (*all || initiator.as_ref().is_some_and(|initiator| matches.matches(initiator)))
    })
}
