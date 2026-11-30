/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
// Portions Copyright 2017 The Chromium Authors. BSD-3-Clause; see LICENSE-CHROMIUM.

// Parts of the parsed data are only read by tests and future APIs.
#![allow(dead_code)]

//! Reading extension packages: CRX2/CRX3 (Chrome), XPI/zip (Firefox) and unpacked directories.

use std::collections::HashSet;
use std::io::Read;
use std::path::Path;
use std::{fmt, fs};

use aws_lc_rs::{digest, signature};

/// Total uncompressed size we are willing to inflate from one archive (zip-bomb guard).
const MAX_UNCOMPRESSED: u64 = 1 << 30;

/// SHA-256 of the Chrome Web Store publisher key's SPKI.
/// Ported from Chromium's components/crx_file/crx_verifier.cc (kPublisherKeyHash, BSD-3-Clause).
const CWS_PUBLISHER_KEY_HASH: [u8; 32] = [
    0x61, 0xf7, 0xf2, 0xa6, 0xbf, 0xcf, 0x74, 0xcd, 0x0b, 0xc1, 0xfe, 0x24, 0x97, 0xcc, 0x9b, 0x04,
    0x25, 0x4c, 0x65, 0x8f, 0x79, 0xf2, 0x14, 0x53, 0x92, 0x86, 0x7e, 0xa8, 0x36, 0x63, 0x67, 0xcf,
];

#[derive(Clone, Debug)]
pub struct Package {
    /// Relative '/'-separated paths; directories are omitted.
    pub files: Vec<(String, Vec<u8>)>,
    pub crx: Option<CrxInfo>,
}

#[derive(Clone, Debug)]
pub struct CrxInfo {
    pub version: u32,
    pub id: String,
    /// SPKI DER of the key the id derives from.
    pub public_key: Vec<u8>,
    pub signature_verified: bool,
    pub publisher_signed: bool,
}

#[derive(Debug)]
pub enum PackageError {
    Io(std::io::Error),
    UnknownFormat,
    Crx(String),
    Zip(String),
    UnsafePath(String),
}

impl fmt::Display for PackageError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            PackageError::Io(e) => write!(f, "I/O error: {e}"),
            PackageError::UnknownFormat => f.write_str("not a CRX or zip archive"),
            PackageError::Crx(m) => write!(f, "invalid CRX: {m}"),
            PackageError::Zip(m) => write!(f, "invalid zip: {m}"),
            PackageError::UnsafePath(p) => write!(f, "unsafe path in package: {p:?}"),
        }
    }
}

impl std::error::Error for PackageError {}

impl From<std::io::Error> for PackageError {
    fn from(e: std::io::Error) -> Self {
        PackageError::Io(e)
    }
}

impl Package {
    pub fn get(&self, path: &str) -> Option<&[u8]> {
        self.files
            .iter()
            .find(|(p, _)| p == path)
            .map(|(_, d)| d.as_slice())
    }
}

pub fn read_package(bytes: &[u8]) -> Result<Package, PackageError> {
    if bytes.starts_with(b"Cr24") {
        let (crx, archive) = read_crx(bytes)?;
        Ok(Package {
            files: read_zip(archive)?,
            crx: Some(crx),
        })
    } else if bytes.starts_with(b"PK\x03\x04") {
        Ok(Package {
            files: read_zip(bytes)?,
            crx: None,
        })
    } else {
        Err(PackageError::UnknownFormat)
    }
}

pub fn read_unpacked_dir(dir: &Path) -> Result<Package, PackageError> {
    fn walk(
        dir: &Path,
        prefix: &str,
        out: &mut Vec<(String, Vec<u8>)>,
    ) -> Result<(), PackageError> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|n| PackageError::UnsafePath(n.to_string_lossy().into()))?;
            let rel = format!("{prefix}{name}");
            let path = entry.path();
            let ty = entry.file_type()?;
            if ty.is_dir() {
                walk(&path, &format!("{rel}/"), out)?;
            } else if ty.is_file() || (ty.is_symlink() && fs::metadata(&path)?.is_file()) {
                // Symlinked files are followed; symlinked directories are skipped (no loops).
                out.push((rel, fs::read(&path)?));
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    walk(dir, "", &mut files)?;
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(Package { files, crx: None })
}

pub fn extract_to(pkg: &Package, dir: &Path) -> Result<(), PackageError> {
    for (name, data) in &pkg.files {
        check_path(name)?;
        let dest = dir.join(name);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(dest, data)?;
    }
    Ok(())
}

/// Chrome's extension id: SHA-256 of the input, first 16 bytes, each nibble mapped to 'a'..='p'.
fn id_from_bytes(data: &[u8]) -> String {
    let hash = digest::digest(&digest::SHA256, data);
    hash.as_ref()[..16]
        .iter()
        .flat_map(|b| [b >> 4, b & 15])
        .map(|n| (b'a' + n) as char)
        .collect()
}

pub fn crx_id_from_public_key(spki_der: &[u8]) -> String {
    id_from_bytes(spki_der)
}

/// Chrome's id for unpacked extensions: the id mapping over the absolute path's bytes.
/// Like Chrome (base::MakeAbsoluteFilePath) the path is resolved with realpath when possible.
pub fn id_from_path(path: &Path) -> String {
    let abs = fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_owned());
    id_from_bytes(abs.as_os_str().as_encoded_bytes())
}

fn check_path(p: &str) -> Result<(), PackageError> {
    let bad = p.is_empty()
        || p.starts_with('/')
        || p.contains(['\\', '\0'])
        || p.as_bytes().get(1) == Some(&b':')
        || p.split('/').any(|c| c == "..");
    if bad {
        Err(PackageError::UnsafePath(p.into()))
    } else {
        Ok(())
    }
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

// --- CRX -------------------------------------------------------------------

fn crx_err(m: &str) -> PackageError {
    PackageError::Crx(m.into())
}

fn read_crx(bytes: &[u8]) -> Result<(CrxInfo, &[u8]), PackageError> {
    let version = u32_at(bytes, 4).ok_or_else(|| crx_err("truncated"))?;
    match version {
        2 => read_crx2(bytes),
        3 => read_crx3(bytes),
        v => Err(PackageError::Crx(format!("unsupported version {v}"))),
    }
}

fn read_crx2(bytes: &[u8]) -> Result<(CrxInfo, &[u8]), PackageError> {
    let truncated = || crx_err("truncated");
    let key_len = u32_at(bytes, 8).ok_or_else(truncated)? as usize;
    let sig_len = u32_at(bytes, 12).ok_or_else(truncated)? as usize;
    let key = bytes.get(16..16 + key_len).ok_or_else(truncated)?;
    let sig = bytes
        .get(16 + key_len..16 + key_len + sig_len)
        .ok_or_else(truncated)?;
    let archive = &bytes[16 + key_len + sig_len..];
    let verified = signature::UnparsedPublicKey::new(
        &signature::RSA_PKCS1_1024_8192_SHA1_FOR_LEGACY_USE_ONLY,
        key,
    )
    .verify(archive, sig)
    .is_ok();
    let info = CrxInfo {
        version: 2,
        id: crx_id_from_public_key(key),
        public_key: key.to_vec(),
        signature_verified: verified,
        publisher_signed: false,
    };
    Ok((info, archive))
}

/// Minimal protobuf reader: returns (field number, payload) for every length-delimited field,
/// skipping varint and fixed-size fields.
fn proto_fields(mut b: &[u8]) -> Result<Vec<(u64, &[u8])>, PackageError> {
    fn varint(b: &mut &[u8]) -> Result<u64, PackageError> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let (&byte, rest) = b
                .split_first()
                .ok_or_else(|| crx_err("bad protobuf varint"))?;
            *b = rest;
            v |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err(crx_err("bad protobuf varint"))
    }
    let mut out = Vec::new();
    while !b.is_empty() {
        let tag = varint(&mut b)?;
        let skip = match tag & 7 {
            0 => {
                varint(&mut b)?;
                0
            },
            1 => 8,
            5 => 4,
            2 => {
                let len =
                    usize::try_from(varint(&mut b)?).map_err(|_| crx_err("bad protobuf length"))?;
                let payload = b
                    .get(..len)
                    .ok_or_else(|| crx_err("truncated protobuf field"))?;
                out.push((tag >> 3, payload));
                len
            },
            _ => return Err(crx_err("unsupported protobuf wire type")),
        };
        b = b
            .get(skip..)
            .ok_or_else(|| crx_err("truncated protobuf field"))?;
    }
    Ok(out)
}

fn read_crx3(bytes: &[u8]) -> Result<(CrxInfo, &[u8]), PackageError> {
    let header_size = u32_at(bytes, 8).ok_or_else(|| crx_err("truncated"))? as usize;
    let header = bytes
        .get(12..12 + header_size)
        .ok_or_else(|| crx_err("truncated header"))?;
    let archive = &bytes[12 + header_size..];

    // Ported from Chromium's components/crx_file/crx_verifier.cc: a header containing zip
    // end-of-central-directory tokens could make the file parse differently as a plain zip.
    if [b"PK\x05\x06", b"PK\x06\x07", b"PK\x06\x06"]
        .iter()
        .any(|t| header.windows(4).any(|w| w == *t))
    {
        return Err(crx_err("header contains zip EOCD signature"));
    }

    let mut proofs = Vec::new(); // (is_rsa, public_key, signature)
    let mut signed_header_data: &[u8] = &[];
    for (field, payload) in proto_fields(header)? {
        match field {
            2 | 3 => {
                let (mut key, mut sig): (&[u8], &[u8]) = (&[], &[]);
                for (f, p) in proto_fields(payload)? {
                    match f {
                        1 => key = p,
                        2 => sig = p,
                        _ => {},
                    }
                }
                proofs.push((field == 2, key, sig));
            },
            10000 => signed_header_data = payload,
            _ => {},
        }
    }
    let crx_id = proto_fields(signed_header_data)?
        .into_iter()
        .find(|(f, _)| *f == 1)
        .map(|(_, p)| p)
        .filter(|p| p.len() == 16)
        .ok_or_else(|| crx_err("missing crx_id in signed header"))?;
    let declared_id: String = crx_id
        .iter()
        .flat_map(|b| [b >> 4, b & 15])
        .map(|n| (b'a' + n) as char)
        .collect();

    let mut message = Vec::with_capacity(20 + signed_header_data.len() + archive.len());
    message.extend_from_slice(b"CRX3 SignedData\x00");
    message.extend_from_slice(&(signed_header_data.len() as u32).to_le_bytes());
    message.extend_from_slice(signed_header_data);
    message.extend_from_slice(archive);

    let results: Vec<bool> = proofs
        .iter()
        .map(|&(is_rsa, key, sig)| {
            let alg: &'static dyn signature::VerificationAlgorithm = if is_rsa {
                &signature::RSA_PKCS1_2048_8192_SHA256
            } else {
                &signature::ECDSA_P256_SHA256_ASN1
            };
            signature::UnparsedPublicKey::new(alg, key)
                .verify(&message, sig)
                .is_ok()
        })
        .collect();
    let id_index = proofs
        .iter()
        .position(|(_, key, _)| crx_id_from_public_key(key) == declared_id)
        .ok_or_else(|| crx_err("no proof matches the declared crx_id"))?;
    // The current CWS publisher key is a P-256 key, so (like Chromium) any proof type counts.
    let publisher_signed = proofs.iter().zip(&results).any(|((_, key, _), ok)| {
        *ok && digest::digest(&digest::SHA256, key).as_ref() == CWS_PUBLISHER_KEY_HASH
    });
    let info = CrxInfo {
        version: 3,
        id: declared_id,
        public_key: proofs[id_index].1.to_vec(),
        // Like Chromium, any proof that fails to verify invalidates the file.
        signature_verified: results.iter().all(|ok| *ok),
        publisher_signed,
    };
    Ok((info, archive))
}

// --- zip -------------------------------------------------------------------

fn zip_err(m: &str) -> PackageError {
    PackageError::Zip(m.into())
}

fn read_zip(zip: &[u8]) -> Result<Vec<(String, Vec<u8>)>, PackageError> {
    // End of central directory: 22 bytes + comment of up to 65535 bytes, scanned from the end.
    let lowest = zip.len().saturating_sub(22 + 0xffff);
    let eocd = (lowest..=zip.len().saturating_sub(22))
        .rev()
        .find(|&i| {
            zip[i..].starts_with(b"PK\x05\x06")
                && u16_at(zip, i + 20)
                    .is_some_and(|comment| i + 22 + comment as usize <= zip.len())
        })
        .ok_or_else(|| zip_err("end of central directory not found"))?;
    if eocd >= 20 && zip[eocd - 20..].starts_with(b"PK\x06\x07") {
        return Err(zip_err("zip64 archives are not supported"));
    }
    let entries = u16_at(zip, eocd + 10).unwrap();
    let cd_offset = u32_at(zip, eocd + 16).unwrap();
    if entries == 0xffff || cd_offset == 0xffff_ffff {
        return Err(zip_err("zip64 archives are not supported"));
    }
    if u16_at(zip, eocd + 4) != Some(0) || u16_at(zip, eocd + 6) != Some(0) {
        return Err(zip_err("multi-disk archives are not supported"));
    }

    let truncated = || zip_err("truncated central directory");
    let mut pos = cd_offset as usize;
    let mut files = Vec::with_capacity(entries as usize);
    let mut seen = HashSet::new();
    let mut total: u64 = 0;
    for _ in 0..entries {
        if !zip
            .get(pos..)
            .ok_or_else(truncated)?
            .starts_with(b"PK\x01\x02")
        {
            return Err(zip_err("bad central directory signature"));
        }
        let flags = u16_at(zip, pos + 8).ok_or_else(truncated)?;
        let method = u16_at(zip, pos + 10).ok_or_else(truncated)?;
        let crc = u32_at(zip, pos + 16).ok_or_else(truncated)?;
        let csize = u32_at(zip, pos + 20).ok_or_else(truncated)?;
        let usize_ = u32_at(zip, pos + 24).ok_or_else(truncated)?;
        let name_len = u16_at(zip, pos + 28).ok_or_else(truncated)? as usize;
        let extra_len = u16_at(zip, pos + 30).ok_or_else(truncated)? as usize;
        let comment_len = u16_at(zip, pos + 32).ok_or_else(truncated)? as usize;
        let local = u32_at(zip, pos + 42).ok_or_else(truncated)? as usize;
        let name = zip
            .get(pos + 46..pos + 46 + name_len)
            .ok_or_else(truncated)?;
        pos += 46 + name_len + extra_len + comment_len;

        let name = String::from_utf8(name.to_vec()).map_err(|_| zip_err("non-UTF-8 file name"))?;
        if name.ends_with('/') {
            continue;
        }
        check_path(&name)?;
        if csize == 0xffff_ffff || usize_ == 0xffff_ffff || local == 0xffff_ffff {
            return Err(zip_err("zip64 entries are not supported"));
        }
        if flags & 1 != 0 {
            return Err(PackageError::Zip(format!(
                "{name}: encrypted entries are not supported"
            )));
        }
        if !seen.insert(name.clone()) {
            return Err(PackageError::Zip(format!("{name}: duplicate entry")));
        }
        total += u64::from(usize_);
        if total > MAX_UNCOMPRESSED {
            return Err(zip_err("archive too large when uncompressed"));
        }

        let lh_truncated = || PackageError::Zip(format!("{name}: truncated local header"));
        if !zip
            .get(local..)
            .ok_or_else(lh_truncated)?
            .starts_with(b"PK\x03\x04")
        {
            return Err(PackageError::Zip(format!(
                "{name}: bad local header signature"
            )));
        }
        let start = local
            + 30
            + u16_at(zip, local + 26).ok_or_else(lh_truncated)? as usize
            + u16_at(zip, local + 28).ok_or_else(lh_truncated)? as usize;
        let raw = zip
            .get(start..start + csize as usize)
            .ok_or_else(lh_truncated)?;
        let data = match method {
            0 => raw.to_vec(),
            8 => {
                let mut out = Vec::with_capacity(usize_ as usize);
                flate2::read::DeflateDecoder::new(raw)
                    .take(u64::from(usize_) + 1)
                    .read_to_end(&mut out)
                    .map_err(|e| PackageError::Zip(format!("{name}: {e}")))?;
                out
            },
            m => {
                return Err(PackageError::Zip(format!(
                    "{name}: unsupported compression method {m}"
                )));
            },
        };
        let mut actual = flate2::Crc::new();
        actual.update(&data);
        if data.len() != usize_ as usize || actual.sum() != crc {
            return Err(PackageError::Zip(format!("{name}: size or CRC mismatch")));
        }
        files.push((name, data));
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::path::PathBuf;

    use super::*;

    const REAL: &str = "/private/tmp/claude-501/-Applications-codes-browser/e9642f9d-aca6-4d2f-9a29-d0b2692c8750/scratchpad/realext";

    fn real(name: &str) -> Option<Vec<u8>> {
        let bytes = fs::read(Path::new(REAL).join(name)).ok();
        if bytes.is_none() {
            eprintln!("skipping: {name} not present");
        }
        bytes
    }

    /// Writes a zip with entries (name, data, deflate?) and an archive comment.
    fn make_zip(entries: &[(&str, &[u8], bool)], comment: &[u8]) -> Vec<u8> {
        let (mut out, mut cd) = (Vec::new(), Vec::new());
        for &(name, data, deflate) in entries {
            let body = if deflate {
                let mut e =
                    flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                e.write_all(data).unwrap();
                e.finish().unwrap()
            } else {
                data.to_vec()
            };
            let mut crc = flate2::Crc::new();
            crc.update(data);
            let method: u16 = if deflate { 8 } else { 0 };
            let offset = out.len() as u32;
            let common = |v: &mut Vec<u8>| {
                v.extend_from_slice(&[20, 0, 0, 0]);
                v.extend_from_slice(&method.to_le_bytes());
                v.extend_from_slice(&[0; 4]);
                v.extend_from_slice(&crc.sum().to_le_bytes());
                v.extend_from_slice(&(body.len() as u32).to_le_bytes());
                v.extend_from_slice(&(data.len() as u32).to_le_bytes());
                v.extend_from_slice(&(name.len() as u16).to_le_bytes());
                v.extend_from_slice(&[0, 0]);
            };
            out.extend_from_slice(b"PK\x03\x04");
            common(&mut out);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(&body);
            cd.extend_from_slice(b"PK\x01\x02\x14\x00");
            common(&mut cd);
            cd.extend_from_slice(&[0; 10]);
            cd.extend_from_slice(&offset.to_le_bytes());
            cd.extend_from_slice(name.as_bytes());
        }
        let cd_offset = out.len() as u32;
        out.extend_from_slice(&cd);
        out.extend_from_slice(b"PK\x05\x06\0\0\0\0");
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(cd.len() as u32).to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&(comment.len() as u16).to_le_bytes());
        out.extend_from_slice(comment);
        out
    }

    #[test]
    fn zip_stored_deflate_and_comment() {
        let text = b"hello hello hello hello hello".repeat(50);
        let zip = make_zip(
            &[
                ("manifest.json", b"{}", false),
                ("dir/", b"", false),
                ("js/a.js", &text, true),
            ],
            b"comment with PK\x05\x06 inside",
        );
        let pkg = read_package(&zip).unwrap();
        assert_eq!(pkg.files.len(), 2);
        assert_eq!(pkg.get("manifest.json"), Some(&b"{}"[..]));
        assert_eq!(pkg.get("js/a.js"), Some(&text[..]));
        assert!(pkg.crx.is_none());
    }

    #[test]
    fn zip_rejects_bad_input() {
        for evil in [
            "../evil.js",
            "/etc/passwd",
            "a/../../b",
            "a\\b",
            "C:/x",
            "a\0b",
        ] {
            let zip = make_zip(&[(evil, b"x", false)], b"");
            assert!(
                matches!(read_package(&zip), Err(PackageError::UnsafePath(_))),
                "{evil:?}"
            );
        }
        let dup = make_zip(&[("a", b"1", false), ("a", b"2", false)], b"");
        assert!(read_package(&dup).is_err());
        let mut corrupt = make_zip(&[("a", b"abc", false)], b"");
        corrupt[30 + 1] = b'X';
        assert!(matches!(read_package(&corrupt), Err(PackageError::Zip(_))));
        assert!(matches!(
            read_package(b"PK\x03\x04garbage"),
            Err(PackageError::Zip(_))
        ));
        assert!(matches!(
            read_package(b"hello"),
            Err(PackageError::UnknownFormat)
        ));
        assert!(read_package(b"Cr24\x03\0\0\0\xff\xff\0\0").is_err());
    }

    #[test]
    fn extract_rejects_zip_slip_and_writes_files() {
        let dir = std::env::temp_dir().join(format!("ferrate-pkg-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let evil = Package {
            files: vec![("../escape.txt".into(), b"x".to_vec())],
            crx: None,
        };
        assert!(matches!(
            extract_to(&evil, &dir),
            Err(PackageError::UnsafePath(_))
        ));
        assert!(!dir.parent().unwrap().join("escape.txt").exists());

        let good = Package {
            files: vec![
                ("a/b/c.txt".into(), b"hi".to_vec()),
                ("m.json".into(), b"{}".to_vec()),
            ],
            crx: None,
        };
        extract_to(&good, &dir).unwrap();
        assert_eq!(fs::read(dir.join("a/b/c.txt")).unwrap(), b"hi");
        let back = read_unpacked_dir(&dir).unwrap();
        assert_eq!(back.files, good.files);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ids() {
        assert_eq!(id_from_bytes(b"").len(), 32);
        // sha256("") = e3b0c442...: e->o, 3->d, b->l, 0->a
        assert!(id_from_bytes(b"").starts_with("odlameec"));
        let p = PathBuf::from("/nonexistent/ferrate/ext");
        let abs = std::path::absolute(&p).unwrap();
        assert_eq!(
            id_from_path(&p),
            id_from_bytes(abs.as_os_str().as_encoded_bytes())
        );
    }

    #[test]
    fn real_crx3_packages() {
        for id in [
            "ddkjiahejlhfcafbddmgiahcphecmpfh",
            "eimadpbcbfnmbkopoojfekhnkhdbieeh",
            "nngceckbapebfimnlniiiahkandclblb",
        ] {
            let Some(bytes) = real(&format!("{id}.crx")) else {
                continue;
            };
            let pkg = read_package(&bytes).unwrap();
            let crx = pkg.crx.as_ref().unwrap();
            assert_eq!(crx.version, 3);
            assert_eq!(crx.id, id);
            assert_eq!(crx_id_from_public_key(&crx.public_key), id);
            assert!(crx.signature_verified, "{id}");
            assert!(crx.publisher_signed, "{id}");
            assert!(pkg.get("manifest.json").is_some());

            let mut tampered = bytes.clone();
            let middle = tampered.len() / 2;
            tampered[middle] ^= 1;
            let (info, _) = read_crx(&tampered).unwrap();
            assert!(
                !info.signature_verified && !info.publisher_signed,
                "{id} tampered"
            );
        }
    }

    #[test]
    fn real_xpis() {
        for name in ["ublock.xpi", "darkreader.xpi"] {
            let Some(bytes) = real(name) else { continue };
            let pkg = read_package(&bytes).unwrap();
            assert!(pkg.crx.is_none());
            let manifest: serde_json::Value =
                serde_json::from_slice(pkg.get("manifest.json").unwrap()).unwrap();
            assert_eq!(manifest["manifest_version"], 2);
            if name == "ublock.xpi" {
                assert_eq!(
                    manifest["browser_specific_settings"]["gecko"]["id"],
                    "uBlock0@raymondhill.net"
                );
            }
            assert!(pkg.files.iter().all(|(p, _)| !p.ends_with('/')));
        }
    }

    #[test]
    fn real_unpacked_dir_matches_crx() {
        let id = "eimadpbcbfnmbkopoojfekhnkhdbieeh";
        let (Some(bytes), true) = (
            real(&format!("{id}.crx")),
            Path::new(REAL).join(format!("x_{id}")).is_dir(),
        ) else {
            return;
        };
        let packed = read_package(&bytes).unwrap();
        let unpacked = read_unpacked_dir(&Path::new(REAL).join(format!("x_{id}"))).unwrap();
        let mut packed_files = packed.files;
        packed_files.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(packed_files, unpacked.files);
    }
}
