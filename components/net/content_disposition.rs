/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
// Portions Copyright 2012 The Chromium Authors. BSD-3-Clause; see LICENSE-CHROMIUM.

//! `Content-Disposition` parsing and download file name sanitizing. Dependency-free apart from
//! `base64` and `percent_encoding`, so that `fuzz/` can build it on its own.

// The parsing below is ported from Chromium's `net/http/http_content_disposition.cc`, which
// copes with the broken headers found on real servers (unknown types, a missing type, RFC 2047
// and percent-escaped file names):
//   Copyright 2012 The Chromium Authors. Use of this source code is governed by a BSD-style
//   license (BSD-3-Clause) that can be found in LICENSE-CHROMIUM.

fn is_token(value: &str) -> bool {
    !value.is_empty() &&
        value
            .bytes()
            .all(|byte| byte.is_ascii_graphic() && !b"()<>@,;:\\\"/[]?={}".contains(&byte))
}

/// Split a `Content-Disposition` value into its lowercase type and its parameters. A value
/// that does not start with a token type, such as `filename=a.txt`, is all parameters.
/// <https://www.rfc-editor.org/rfc/rfc6266#section-4.1>
fn parse_parameters(value: &str) -> (String, Vec<(String, String)>) {
    let (first, rest) = value.split_once(';').unwrap_or((value, ""));
    if !is_token(first.trim()) {
        return (String::new(), parse_parameter_list(&format!(";{value}")));
    }
    (
        first.trim().to_ascii_lowercase(),
        parse_parameter_list(&format!(";{rest}")),
    )
}

/// `;name=value;name="quoted"...`, starting at a `;`.
fn parse_parameter_list(list: &str) -> Vec<(String, String)> {
    let mut chars = list.chars().peekable();
    let mut parameters = Vec::new();
    // Each round starts on a `;` or at the end.
    while chars.next().is_some() {
        let mut name = String::new();
        while let Some(c) = chars.next_if(|c| *c != '=' && *c != ';') {
            name.push(c);
        }
        let mut parameter_value = String::new();
        if chars.next_if_eq(&'=').is_some() {
            while chars.next_if(|c| c.is_whitespace()).is_some() {}
            if chars.next_if_eq(&'"').is_some() {
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => parameter_value.extend(chars.next()),
                        c => parameter_value.push(c),
                    }
                }
                while chars.next_if(|c| *c != ';').is_some() {}
            } else {
                while let Some(c) = chars.next_if(|c| *c != ';') {
                    parameter_value.push(c);
                }
                parameter_value.truncate(parameter_value.trim_end().len());
            }
        }
        parameters.push((name.trim().to_ascii_lowercase(), parameter_value));
    }
    parameters
}

/// Unknown disposition types are treated as `attachment` (RFC 6266 section 4.2).
pub fn is_attachment(value: &str) -> bool {
    let (kind, _) = parse_parameters(value);
    !kind.is_empty() && kind != "inline"
}

/// The file name a `Content-Disposition` value asks for; `filename*` wins over `filename`.
pub fn content_disposition_filename(value: &str) -> Option<String> {
    let (_, parameters) = parse_parameters(value);
    let find = |wanted: &str| {
        parameters
            .iter()
            .find(|(name, _)| name == wanted)
            .map(|(_, value)| value.as_str())
    };
    find("filename*")
        .and_then(decode_ext_value)
        .or_else(|| find("filename").map(decode_filename_value))
        .filter(|name| !name.trim().is_empty())
}

fn decode_charset(charset: &str, bytes: Vec<u8>) -> Option<String> {
    if charset.eq_ignore_ascii_case("utf-8") {
        String::from_utf8(bytes).ok()
    } else if ["iso-8859-1", "latin1", "us-ascii"]
        .iter()
        .any(|name| charset.eq_ignore_ascii_case(name))
    {
        Some(bytes.into_iter().map(char::from).collect())
    } else {
        None
    }
}

/// `charset'language'percent-encoded`. <https://www.rfc-editor.org/rfc/rfc8187#section-3.2>
fn decode_ext_value(value: &str) -> Option<String> {
    let mut parts = value.splitn(3, '\'');
    let charset = parts.next()?;
    let _language = parts.next()?;
    decode_charset(
        charset,
        percent_encoding::percent_decode_str(parts.next()?).collect(),
    )
}

/// A plain `filename` value: RFC 2047 encoded words, percent-escaped UTF-8 (as IE sent it), or
/// the value as is.
fn decode_filename_value(value: &str) -> String {
    if let Some(decoded) = decode_rfc2047(value) {
        return decoded;
    }
    match percent_encoding::percent_decode_str(value).decode_utf8() {
        Ok(decoded) => decoded.into_owned(),
        Err(_) => value.to_owned(),
    }
}

/// `=?charset?B?base64?=` or `=?charset?Q?quoted-printable?=` words separated by whitespace.
/// <https://www.rfc-editor.org/rfc/rfc2047#section-4>
fn decode_rfc2047(value: &str) -> Option<String> {
    use base64::Engine;
    let mut decoded = String::new();
    for word in value.split_whitespace() {
        let inner = word.strip_prefix("=?")?.strip_suffix("?=")?;
        let mut parts = inner.splitn(3, '?');
        let (charset, encoding, text) = (parts.next()?, parts.next()?, parts.next()?);
        let bytes = match encoding {
            "B" | "b" => base64::engine::general_purpose::STANDARD
                .decode(text)
                .ok()?,
            "Q" | "q" => {
                let mut bytes = Vec::new();
                let mut input = text.bytes();
                while let Some(byte) = input.next() {
                    match byte {
                        b'_' => bytes.push(b' '),
                        b'=' => {
                            let hex = [input.next()?, input.next()?];
                            bytes.push(
                                u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?,
                            );
                        },
                        byte => bytes.push(byte),
                    }
                }
                bytes
            },
            _ => return None,
        };
        decoded.push_str(&decode_charset(charset, bytes)?);
    }
    (!decoded.is_empty()).then_some(decoded)
}

/// Make `name` safe as a single file name, following Gecko's
/// `nsExternalHelperAppService::SanitizeFileName` (MPL-2.0): path separators, characters
/// reserved on common file systems, `%` and invisible formatting characters become `_`; control
/// characters are dropped; whitespace is collapsed; leading dots (hidden files) and trailing
/// dots and spaces are trimmed; the name is cut to 255 bytes keeping its extension; and
/// extensions that act as shortcuts or launchers get `.download` appended.
pub fn sanitize_filename(name: &str) -> String {
    const MAX_BYTES: usize = 255;
    let is_format = |c: char| {
        matches!(c, '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' |
            '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206f}')
    };
    let mut sanitized = String::new();
    let mut last_was_space = false;
    for c in name.chars() {
        if matches!(
            c,
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '%'
        ) || is_format(c)
        {
            sanitized.push('_');
        } else if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
            continue;
        } else if c.is_whitespace() || c == '\u{feff}' {
            if sanitized.is_empty() || last_was_space {
                continue;
            }
            sanitized.push(' ');
        } else if c == '.' && sanitized.is_empty() {
            continue;
        } else {
            sanitized.push(c);
        }
        last_was_space = sanitized.ends_with(' ');
    }
    sanitized.truncate(sanitized.trim_end_matches([' ', '.']).len());

    let (mut stem, extension) = match sanitized.rfind('.') {
        Some(dot) => (
            sanitized[..dot].to_owned(),
            sanitized[dot..].replace(' ', ""),
        ),
        None => (sanitized.clone(), String::new()),
    };
    let suffix = if [".lnk", ".local", ".url", ".scf", ".desktop"]
        .iter()
        .any(|dangerous| extension.eq_ignore_ascii_case(dangerous))
    {
        ".download"
    } else {
        ""
    };
    // An extension too long to leave room for the stem is dropped: keeping it could cut the
    // stem to nothing and leave a hidden ".ext" file (found by fuzz/content_disposition).
    const MAX_EXTENSION_BYTES: usize = 64;
    let (extension, limit) = if extension.len() > MAX_EXTENSION_BYTES {
        (String::new(), MAX_BYTES - suffix.len())
    } else {
        let limit = MAX_BYTES - extension.len() - suffix.len();
        (extension, limit)
    };
    let truncated = stem.len() > limit;
    while stem.len() > limit {
        stem.pop();
    }
    // A cut stem, or one that ends the name because the extension was dropped, must not end in
    // a dot or space either (found by fuzz/content_disposition).
    if truncated || extension.is_empty() {
        stem.truncate(stem.trim_end_matches([' ', '.']).len());
    }
    if stem.is_empty() && extension.is_empty() {
        return "download".into();
    }
    stem + &extension + suffix
}
