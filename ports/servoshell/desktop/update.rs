/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Application updates, staged like Sparkle: check a signed manifest, download and verify the
//! archive, unpack it next to the running bundle, and swap the bundles when the browser exits,
//! so the new version runs from the next start. Nothing happens unless `shell_update_url` is
//! set (empty by default: Ferrate does not phone home).
//!
//! The manifest is `{"payload": base64(JSON), "signature": base64(ed25519(payload))}` and the
//! payload is `{"product", "platform", "version", "url", "sha256", "size"}`. The signature
//! covers the archive through its SHA-256, and only a version newer than the running one is
//! accepted, so a replayed old manifest cannot downgrade the browser.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use ed25519_dalek::{Signature, VerifyingKey};
use log::{info, warn};
use serde::{Deserialize, Serialize};

const PRODUCT: &str = "ferrate";
const VERSION: &str = env!("CARGO_PKG_VERSION");
fn platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

#[derive(Deserialize)]
struct SignedManifest {
    payload: String,
    signature: String,
}

#[derive(Debug, Deserialize, PartialEq)]
pub(crate) struct Release {
    product: String,
    platform: String,
    pub version: String,
    url: String,
    sha256: String,
    size: u64,
}

/// What `<config dir>/updates/pending.json` records between staging and the swap at exit.
#[derive(Deserialize, Serialize)]
struct Pending {
    version: String,
    staged_app: PathBuf,
    app: PathBuf,
}

fn version_key(version: &str) -> Vec<u64> {
    version
        .split(['.', '-', '+'])
        .map_while(|part| part.parse().ok())
        .collect()
}

/// Verify `manifest` against `public_key` (base64, 32 raw bytes) and return the release it
/// describes if it is for this product and platform and newer than `current`.
pub(crate) fn verify_manifest(
    manifest: &[u8],
    public_key: &str,
    current: &str,
) -> Result<Release, String> {
    let key: [u8; 32] = BASE64
        .decode(public_key.trim())
        .map_err(|e| format!("bad public key: {e}"))?
        .try_into()
        .map_err(|_| "public key is not 32 bytes")?;
    let key = VerifyingKey::from_bytes(&key).map_err(|e| format!("bad public key: {e}"))?;
    let signed: SignedManifest =
        serde_json::from_slice(manifest).map_err(|e| format!("bad manifest: {e}"))?;
    let payload = BASE64
        .decode(signed.payload.trim())
        .map_err(|e| format!("bad payload: {e}"))?;
    let signature: [u8; 64] = BASE64
        .decode(signed.signature.trim())
        .map_err(|e| format!("bad signature: {e}"))?
        .try_into()
        .map_err(|_| "signature is not 64 bytes")?;
    key.verify_strict(&payload, &Signature::from_bytes(&signature))
        .map_err(|_| "manifest signature does not verify")?;
    let release: Release =
        serde_json::from_slice(&payload).map_err(|e| format!("bad payload: {e}"))?;
    if release.product != PRODUCT || release.platform != platform() {
        return Err(format!(
            "manifest is for {} {}",
            release.product, release.platform
        ));
    }
    if version_key(&release.version) <= version_key(current) {
        return Err(format!(
            "{} is not newer than {current}",
            release.version
        ));
    }
    Ok(release)
}

/// The `.app` bundle the running binary belongs to, if any.
fn running_bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    exe.ancestors()
        .find(|dir| dir.extension().is_some_and(|ext| ext == "app"))
        .map(Path::to_path_buf)
}

/// Download, verify and unpack `release` next to `app`, then record it as pending.
fn stage(release: &Release, app: &Path, updates_dir: &Path) -> Result<PathBuf, String> {
    let archive = servo::net_fetch_url(&release.url)?;
    if archive.len() as u64 != release.size {
        return Err(format!(
            "archive is {} bytes, manifest says {}",
            archive.len(),
            release.size
        ));
    }
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, &archive);
    let hex: String = digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    if !hex.eq_ignore_ascii_case(release.sha256.trim()) {
        return Err("archive SHA-256 does not match the manifest".into());
    }

    fs::create_dir_all(updates_dir).map_err(|e| e.to_string())?;
    let zip = updates_dir.join(format!("{}.zip", release.version));
    fs::write(&zip, &archive).map_err(|e| e.to_string())?;
    // Unpack on the bundle's volume so that the swap is two renames.
    let parent = app.parent().ok_or("bundle has no parent")?;
    let staging = parent.join(format!(".ferrate-update-{}", release.version));
    let _ = fs::remove_dir_all(&staging);
    // ditto keeps the symlinks, permissions and extended attributes a bundle needs.
    let status = Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(&zip)
        .arg(&staging)
        .status()
        .map_err(|e| e.to_string())?;
    let _ = fs::remove_file(&zip);
    if !status.success() {
        let _ = fs::remove_dir_all(&staging);
        return Err("could not unpack the update (is the bundle's folder writable?)".into());
    }
    let staged_app = staging.join(app.file_name().ok_or("bundle has no name")?);
    let exe_name = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.file_name().map(ToOwned::to_owned))
        .ok_or("no executable name")?;
    if !staged_app.join("Contents/MacOS").join(exe_name).is_file() {
        let _ = fs::remove_dir_all(&staging);
        return Err(format!(
            "update archive has no {}",
            app.file_name().unwrap_or_default().to_string_lossy()
        ));
    }
    // A signed build only accepts a validly signed update.
    let signed = |path: &Path| {
        Command::new("/usr/bin/codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(path)
            .status()
            .is_ok_and(|status| status.success())
    };
    if signed(app) && !signed(&staged_app) {
        let _ = fs::remove_dir_all(&staging);
        return Err("staged update is not validly signed".into());
    }
    let pending = Pending {
        version: release.version.clone(),
        staged_app: staged_app.clone(),
        app: app.to_path_buf(),
    };
    fs::write(
        updates_dir.join("pending.json"),
        serde_json::to_vec(&pending).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    Ok(staged_app)
}

fn check(url: &str, public_key: &str, app: &Path, updates_dir: &Path) -> Result<(), String> {
    let manifest = servo::net_fetch_url(url)?;
    let _ = fs::create_dir_all(updates_dir);
    let _ = fs::write(updates_dir.join("last-check"), b"");
    let release = match verify_manifest(&manifest, public_key, VERSION) {
        Ok(release) => release,
        Err(reason) => {
            info!("No update: {reason}");
            return Ok(());
        },
    };
    let staged = stage(&release, app, updates_dir)?;
    info!(
        "Ferrate {} staged at {}; it is installed when the browser quits",
        release.version,
        staged.display()
    );
    Ok(())
}

/// Start a background update check if one is configured and due.
pub(crate) fn start(config_dir: Option<&Path>, preferences: &servo::Preferences) {
    let url = preferences.shell_update_url.clone();
    let public_key = Some(preferences.shell_update_public_key.clone())
        .filter(|key| !key.is_empty())
        .or_else(|| option_env!("FERRATE_UPDATE_PUBLIC_KEY").map(str::to_owned))
        .unwrap_or_default();
    let (Some(config_dir), false) = (config_dir, url.is_empty()) else {
        return;
    };
    if public_key.is_empty() {
        return warn!("shell_update_url is set but there is no update public key");
    }
    let Some(app) = running_bundle() else {
        return info!("Not running from an app bundle; updates are off");
    };
    let updates_dir = config_dir.join("updates");
    let interval = Duration::from_secs(preferences.shell_update_interval_hours.max(0) as u64 * 3600);
    let due = fs::metadata(updates_dir.join("last-check"))
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|checked| SystemTime::now().duration_since(checked).ok())
        .is_none_or(|since| since >= interval);
    if !due || updates_dir.join("pending.json").exists() {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("UpdateCheck".into())
        .spawn(move || {
            // The network layer starts with the first window; wait for it.
            for _ in 0..30 {
                std::thread::sleep(Duration::from_secs(2));
                match check(&url, &public_key, &app, &updates_dir) {
                    Err(error) if error.contains("no HTTP client yet") => continue,
                    Err(error) => warn!("Update check failed: {error}"),
                    Ok(()) => {},
                }
                return;
            }
        });
}

/// At exit: replace the bundle with a staged update. The old bundle is moved aside first and
/// put back if the new one cannot be moved in.
pub(crate) fn install_staged(config_dir: Option<&Path>) {
    let Some(updates_dir) = config_dir.map(|dir| dir.join("updates")) else {
        return;
    };
    let pending_file = updates_dir.join("pending.json");
    let Ok(pending) = fs::read(&pending_file) else {
        return;
    };
    let _ = fs::remove_file(&pending_file);
    let Ok(pending) = serde_json::from_slice::<Pending>(&pending) else {
        return;
    };
    if running_bundle().as_deref() != Some(pending.app.as_path()) || !pending.staged_app.is_dir()
    {
        return warn!("Discarding a staged update for another bundle");
    }
    let old = pending.app.with_extension(format!("app.old-{}", std::process::id()));
    if let Err(error) = fs::rename(&pending.app, &old) {
        return warn!("Could not install update {}: {error}", pending.version);
    }
    if let Err(error) = fs::rename(&pending.staged_app, &pending.app) {
        let _ = fs::rename(&old, &pending.app);
        return warn!("Could not install update {}: {error}", pending.version);
    }
    let _ = fs::remove_dir_all(&old);
    if let Some(staging) = pending.staged_app.parent() {
        let _ = fs::remove_dir_all(staging);
    }
    info!("Installed Ferrate {}", pending.version);
}
