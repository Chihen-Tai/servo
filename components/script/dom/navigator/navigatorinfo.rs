/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use crate::dom::bindings::str::DOMString;

#[expect(non_snake_case)]
pub(crate) fn Product() -> DOMString {
    DOMString::from_static("Gecko")
}

#[expect(non_snake_case)]
pub(crate) fn ProductSub() -> DOMString {
    DOMString::from_static("20100101")
}

#[expect(non_snake_case)]
pub(crate) fn Vendor() -> DOMString {
    DOMString::new()
}

#[expect(non_snake_case)]
pub(crate) fn VendorSub() -> DOMString {
    DOMString::new()
}

#[expect(non_snake_case)]
pub(crate) fn TaintEnabled() -> bool {
    false
}

#[expect(non_snake_case)]
pub(crate) fn AppName() -> DOMString {
    DOMString::from_static("Netscape") // Like Gecko/Webkit
}

#[expect(non_snake_case)]
pub(crate) fn AppCodeName() -> DOMString {
    DOMString::from_static("Mozilla")
}

#[expect(non_snake_case)]
#[cfg(target_os = "windows")]
pub(crate) fn Platform() -> DOMString {
    DOMString::from_static("Win32")
}

#[expect(non_snake_case)]
#[cfg(any(target_os = "android", target_os = "linux", target_os = "freebsd"))]
pub(crate) fn Platform() -> DOMString {
    DOMString::from_static("Linux")
}

#[expect(non_snake_case)]
#[cfg(target_os = "macos")]
pub(crate) fn Platform() -> DOMString {
    DOMString::from_static("MacIntel")
}

#[expect(non_snake_case)]
#[cfg(target_os = "ios")]
pub(crate) fn Platform() -> DOMString {
    DOMString::from_static("iOS")
}

#[expect(non_snake_case)]
pub(crate) fn UserAgent(user_agent: &str) -> DOMString {
    DOMString::from(user_agent)
}

#[expect(non_snake_case)]
pub(crate) fn AppVersion(user_agent: &str) -> DOMString {
    if !user_agent.starts_with("Mozilla/5.0 (") {
        return DOMString::new();
    }
    let trail = &user_agent["Mozilla/".len()..];
    if trail.starts_with("5.0 (Windows") {
        return DOMString::from_static("5.0 (Windows)");
    }
    let prefix = trail.split(';').next().unwrap_or(trail);
    DOMString::from(format!("{prefix})"))
}

#[expect(non_snake_case)]
pub(crate) fn Oscpu(user_agent: &str) -> DOMString {
    let Some(comment) = user_agent
        .strip_prefix("Mozilla/5.0 (")
        .and_then(|rest| rest.split(')').next())
    else {
        return DOMString::new();
    };
    let tokens: Vec<&str> = comment
        .split("; ")
        .filter(|token| !token.starts_with("rv:") && !matches!(*token, "Macintosh" | "X11"))
        .collect();
    DOMString::from(tokens.join("; "))
}

#[expect(non_snake_case)]
pub(crate) fn Language() -> DOMString {
    DOMString::from(net_traits::get_current_locale().0.clone())
}
