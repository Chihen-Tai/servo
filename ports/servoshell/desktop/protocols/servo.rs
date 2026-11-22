/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Loads resources using a mapping from well-known shortcuts to resource: urls.
//! Recognized shortcuts:
//! - servo:default-user-agent
//! - servo:experimental-preferences
//! - servo:config
//! - servo:newtab (with the top sites from history)
//! - servo:preferences

use std::future::Future;
use std::pin::Pin;

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use headers::{ContentType, HeaderMapExt};
use servo::UserAgentPlatform;
use servo::protocol_handler::{
    DoneChannel, FetchContext, NetworkError, ProtocolHandler, Request, ResourceFetchTiming,
    Response, ResponseBody,
};

use crate::desktop::protocols::resource::ResourceProtocolHandler;
use crate::places::TopSite;
use crate::prefs::EXPERIMENTAL_PREFS;

#[derive(Default)]
pub struct ServoProtocolHandler {}

impl ProtocolHandler for ServoProtocolHandler {
    fn privileged_paths(&self) -> &'static [&'static str] {
        &["config", "newtab", "preferences"]
    }

    fn is_fetchable(&self) -> bool {
        true
    }

    fn load(
        &self,
        request: &mut Request,
        done_chan: &mut DoneChannel,
        context: &FetchContext,
    ) -> Pin<Box<dyn Future<Output = Response> + Send>> {
        let url = request.current_url();

        if let Some(response) = crate::content::load(request, url.path()) {
            return response;
        }
        match url.path() {
            "config" => ResourceProtocolHandler::response_for_path(
                request,
                done_chan,
                context,
                "/config.html",
            ),
            "newtab" => {
                // Top sites only go into a page the user navigates to in a normal window:
                // web pages can `fetch()` servo: URLs, so the history must not be in a response
                // they can read.
                let places = crate::places::get().filter(|places| {
                    request.is_navigation_request() &&
                        request
                            .target_webview_id
                            .is_some_and(|webview| !places.is_private(webview))
                });
                let page = crate::resources::resource_protocol_dir_path().join("newtab.html");
                match (places, std::fs::read_to_string(page)) {
                    (Some(places), Ok(page)) => {
                        let (url, timing) = (request.current_url(), request.timing_type());
                        Box::pin(async move {
                            let sites = top_sites_html(&places.top_sites().await);
                            let mut response = Response::new(url, ResourceFetchTiming::new(timing));
                            response.headers.typed_insert(ContentType::html());
                            *response.body.lock() = ResponseBody::Done(
                                page.replace("<!-- top sites -->", &sites).into_bytes(),
                            );
                            response
                        })
                    },
                    _ => ResourceProtocolHandler::response_for_path(
                        request,
                        done_chan,
                        context,
                        "/newtab.html",
                    ),
                }
            },

            "preferences" => ResourceProtocolHandler::response_for_path(
                request,
                done_chan,
                context,
                "/preferences.html",
            ),

            // The add-ons manager. Script gives only this page (in its main world) the
            // add-ons bridge; see `embedder_traits::extensions::ADDONS_PAGE_URL`.
            "addons" if request.is_navigation_request() => {
                ResourceProtocolHandler::response_for_path(
                    request,
                    done_chan,
                    context,
                    "/addons.html",
                )
            },

            "license" => ResourceProtocolHandler::response_for_path(
                request,
                done_chan,
                context,
                "/license.html",
            ),

            "experimental-preferences" => {
                let pref_list = EXPERIMENTAL_PREFS
                    .iter()
                    .map(|pref| format!("\"{pref}\""))
                    .collect::<Vec<String>>()
                    .join(",");
                json_response(request, format!("[{pref_list}]"))
            },

            "default-user-agent" => {
                let user_agent = UserAgentPlatform::default().to_user_agent_string();
                json_response(request, format!("\"{user_agent}\""))
            },

            _ => Box::pin(std::future::ready(Response::network_error(
                NetworkError::ResourceLoadError("Invalid shortcut".to_owned()),
            ))),
        }
    }
}

fn json_response(
    request: &Request,
    body: String,
) -> Pin<Box<dyn Future<Output = Response> + Send>> {
    let mut response = Response::new(
        request.current_url(),
        ResourceFetchTiming::new(request.timing_type()),
    );
    response.headers.typed_insert(ContentType::json());
    *response.body.lock() = ResponseBody::Done(body.into_bytes());
    Box::pin(std::future::ready(response))
}

/// Firefox's shortcuts row: a tile with the site's icon, or its first letter, and its title.
fn top_sites_html(sites: &[TopSite]) -> String {
    let escape = |text: &str| {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&#39;")
    };
    let tiles: String = sites
        .iter()
        .map(|site| {
            let icon = match &site.png {
                Some(png) => format!(r#"<img src="data:image/png;base64,{}" alt="">"#, BASE64_STANDARD.encode(png)),
                None => {
                    let host = url::Url::parse(&site.url)
                        .ok()
                        .and_then(|url| url.host_str().map(str::to_owned))
                        .unwrap_or_default();
                    let host = host.strip_prefix("www.").unwrap_or(&host);
                    escape(&host.chars().next().unwrap_or('?').to_uppercase().to_string())
                },
            };
            format!(
                r#"<li><a href="{url}" title="{title}"><span class="tile">{icon}</span><span class="title">{title}</span></a></li>"#,
                url = escape(&site.url),
                title = escape(&site.title),
            )
        })
        .collect();
    if tiles.is_empty() {
        tiles
    } else {
        format!(r#"<ul class="top-sites">{tiles}</ul>"#)
    }
}
