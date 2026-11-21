/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use http::header::{CONTENT_DISPOSITION, HeaderMap, HeaderValue};
use net::download::{
    content_disposition_filename, is_attachment, sanitize_filename, suggested_filename,
};
use servo_url::ServoUrl;

#[test]
fn content_disposition() {
    let name = |value: &str| content_disposition_filename(value);
    assert_eq!(
        name("attachment; filename=report.pdf").as_deref(),
        Some("report.pdf")
    );
    assert_eq!(
        name("attachment; filename=\"a b.zip\"").as_deref(),
        Some("a b.zip")
    );
    assert_eq!(
        name("attachment; filename=\"q\\\"uote.txt\"").as_deref(),
        Some("q\"uote.txt")
    );
    assert_eq!(
        name("attachment; filename=\"fallback.txt\"; filename*=UTF-8''%E2%82%AC%20rates.txt")
            .as_deref(),
        Some("€ rates.txt")
    );
    assert_eq!(
        name("attachment; FILENAME*=iso-8859-1'en'%A3%20rates.txt").as_deref(),
        Some("£ rates.txt")
    );
    assert_eq!(
        name("attachment; filename*=bogus''x; filename=y").as_deref(),
        Some("y")
    );
    assert_eq!(name("attachment").as_deref(), None);
    assert_eq!(name("inline; filename=\"\"").as_deref(), None);
    assert_eq!(
        name("attachment;filename = spaced.txt ;").as_deref(),
        Some("spaced.txt")
    );
    assert_eq!(
        name("attachment; filename=\"=?UTF-8?B?w6l0w6kucGRm?=\"").as_deref(),
        Some("été.pdf")
    );
    assert_eq!(
        name("attachment; filename==?utf-8?Q?a_b=C3=A9.txt?=").as_deref(),
        Some("a bé.txt")
    );
    assert_eq!(
        name("attachment; filename=%E2%82%AC.txt").as_deref(),
        Some("€.txt")
    );
    assert_eq!(
        name("attachment; filename=\"100%.txt\"").as_deref(),
        Some("100%.txt")
    );
    assert_eq!(name("filename=no-type.txt").as_deref(), Some("no-type.txt"));
}

#[test]
fn disposition_type() {
    assert!(is_attachment("attachment"));
    assert!(is_attachment("ATTACHMENT; filename=a"));
    assert!(is_attachment("x-unknown; filename=a"));
    assert!(!is_attachment("inline; filename=a"));
    assert!(!is_attachment("filename=a.txt"));
    assert!(!is_attachment(""));
}

#[test]
fn sanitize() {
    assert_eq!(sanitize_filename("../../etc/passwd"), "_.._etc_passwd");
    assert_eq!(sanitize_filename(".hidden"), "hidden");
    assert_eq!(
        sanitize_filename("a\\b:c*d?e\"f<g>h|i\nj"),
        "a_b_c_d_e_f_g_h_ij"
    );
    assert_eq!(sanitize_filename("  a \t  b.txt "), "a b.txt");
    assert_eq!(sanitize_filename("evil\u{202e}gpj.exe"), "evil_gpj.exe");
    assert_eq!(sanitize_filename("100%.txt"), "100_.txt");
    assert_eq!(sanitize_filename("run.desktop"), "run.desktop.download");
    assert_eq!(sanitize_filename("a.tar.gz"), "a.tar.gz");
    let long = format!("{}.pdf", "x".repeat(300));
    assert_eq!(sanitize_filename(&long), format!("{}.pdf", "x".repeat(251)));
    assert_eq!(sanitize_filename(" .. "), "download");
    assert_eq!(sanitize_filename(""), "download");
    assert_eq!(sanitize_filename("trailing."), "trailing");
    let long = "é".repeat(200);
    let sanitized = sanitize_filename(&long);
    assert!(sanitized.len() <= 255 && sanitized.chars().all(|c| c == 'é'));
}

#[test]
fn suggested() {
    let url = ServoUrl::parse("https://example.com/files/r%C3%A9sum%C3%A9.pdf?x=1").unwrap();
    let mut headers = HeaderMap::new();
    assert_eq!(suggested_filename(&headers, None, &url), "résumé.pdf");
    assert_eq!(suggested_filename(&headers, Some("cv.pdf"), &url), "cv.pdf");
    assert_eq!(suggested_filename(&headers, Some("  "), &url), "résumé.pdf");
    assert_eq!(
        suggested_filename(&headers, Some("a/b.txt"), &url),
        "a_b.txt"
    );
    headers.insert(
        CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"server.pdf\""),
    );
    assert_eq!(
        suggested_filename(&headers, Some("cv.pdf"), &url),
        "server.pdf"
    );
    let headers = HeaderMap::new();
    let root = ServoUrl::parse("https://example.com/").unwrap();
    assert_eq!(suggested_filename(&headers, None, &root), "download");
    let blob = ServoUrl::parse("blob:https://example.com/0b6f1a3c-2d5e-4f00-8b7a-9e1c").unwrap();
    assert_eq!(suggested_filename(&headers, None, &blob), "download");
    assert_eq!(
        suggested_filename(&headers, Some("data.csv"), &blob),
        "data.csv"
    );
}
