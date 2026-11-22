/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Reader View, as in Firefox: when a page finishes loading, Readability's cheap
//! `isProbablyReaderable` check decides whether the address bar shows the Reader View button.
//! Only a click runs the full Readability parse, on a clone of the live document; the article
//! is kept here and shown by `servo:reader?url=…` (`about:reader?url=…`).

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use serde_json::{Value, json};
use servo::{JSValue, LoadStatus, WebView, WebViewId};
use url::Url;

use super::{lock, notify};

const ARTICLES_KEPT: usize = 8;

enum Article {
    Parsed(Value),
    Failed,
}

static READERABLE: Mutex<Option<HashMap<WebViewId, bool>>> = Mutex::new(None);
static ARTICLES: Mutex<VecDeque<(String, Article)>> = Mutex::new(VecDeque::new());
/// Pages to parse as soon as they load: `about:reader?url=X` was opened without an article for X.
static PENDING: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn script(file: &str) -> Option<&'static str> {
    static SCRIPTS: OnceLock<Mutex<HashMap<String, &'static str>>> = OnceLock::new();
    let mut scripts = lock(SCRIPTS.get_or_init(Default::default));
    if let Some(source) = scripts.get(file) {
        return Some(source);
    }
    let path = crate::resources::resource_protocol_dir_path()
        .join("reader")
        .join(file);
    let source: &'static str = std::fs::read_to_string(path).ok()?.leak();
    scripts.insert(file.to_owned(), source);
    Some(source)
}

/// `about:reader?url=X` → X.
pub(crate) fn original_url(url: &Url) -> Option<Url> {
    if url.scheme() != "servo" || url.path() != "reader" {
        return None;
    }
    super::query_param(url, "url").and_then(|url| Url::parse(&url).ok())
}

pub(crate) fn reader_url(page: &Url) -> Url {
    let mut url = Url::parse("servo:reader").expect("valid URL");
    url.query_pairs_mut().append_pair("url", page.as_str());
    url
}

fn eligible(url: &Url) -> bool {
    // Like Firefox's `Readerable.shouldCheckUri`: never a site's home page.
    matches!(url.scheme(), "http" | "https" | "file") && !(url.path() == "/" && url.query().is_none())
}

/// Whether the address bar shows the Reader View button for this tab, and whether it is in
/// Reader View.
pub(crate) fn button_state(webview: &WebView) -> Option<bool> {
    let url = webview.url()?;
    if original_url(&url).is_some() {
        return Some(true);
    }
    let known = lock(&READERABLE)
        .as_ref()
        .and_then(|map| map.get(&webview.id()).copied());
    match known {
        Some(readerable) => readerable.then_some(false),
        None => {
            // Only the selected tab's address bar asks, so background tabs never pay for the
            // check (about 3 MB of script per page).
            if webview.load_status() == LoadStatus::Complete && eligible(&url) {
                check_readerable(webview);
            }
            None
        },
    }
}

/// A top-level load started (the button goes away) or finished: then run the cheap check,
/// or parse at once if Reader View is waiting for this page.
pub(crate) fn load_status_changed(webview: &WebView, status: LoadStatus) {
    if !matches!(status, LoadStatus::Started | LoadStatus::Complete) {
        return;
    }
    let id = webview.id();
    let had_button = lock(&READERABLE)
        .get_or_insert_with(HashMap::new)
        .remove(&id)
        .unwrap_or(false);
    if had_button {
        notify();
    }
    if status != LoadStatus::Complete {
        return;
    }
    let Some(url) = webview.url().filter(eligible) else {
        return;
    };
    let pending = {
        let mut pending = lock(&PENDING);
        let before = pending.len();
        pending.retain(|waiting| waiting != url.as_str());
        pending.len() != before
    };
    if pending {
        return enter(webview);
    }
    // The cheap check runs when the address bar first shows this page (see `button_state`).
    notify();
}

fn check_readerable(webview: &WebView) {
    let id = webview.id();
    // Mark it as checked first, so the check runs once per load.
    lock(&READERABLE)
        .get_or_insert_with(HashMap::new)
        .insert(id, false);
    let Some(readerable) = script("Readability-readerable.js") else {
        return;
    };
    let check = format!(
        "(function () {{ var module; {readerable}\n return isProbablyReaderable(document); }})()"
    );
    webview.evaluate_javascript(check, move |result| {
        if let Ok(JSValue::Boolean(true)) = result {
            lock(&READERABLE)
                .get_or_insert_with(HashMap::new)
                .insert(id, true);
            notify();
        }
    });
}

pub(crate) fn forget(webview: WebViewId) {
    if let Some(map) = lock(&READERABLE).as_mut() {
        map.remove(&webview);
    }
}

/// The Reader View button: parse the page and show the article, or leave Reader View.
pub(crate) fn toggle(webview: &WebView) {
    let Some(url) = webview.url() else {
        return;
    };
    match original_url(&url) {
        Some(original) => webview.load(original),
        None => enter(webview),
    }
}

fn enter(webview: &WebView) {
    let Some(url) = webview.url() else {
        return;
    };
    let Some(readability) = script("Readability.js") else {
        return;
    };
    // Firefox's ReaderMode options: keep the classes its stylesheet uses.
    let parse = format!(
        "(function () {{ var module; {readability}
        var article = new Readability(document.cloneNode(true), {{ classesToPreserve: [
            'caption', 'emoji', 'hidden', 'invisible', 'sr-only', 'visually-hidden',
            'visuallyhidden', 'wp-caption', 'wp-caption-text', 'wp-smiley'] }}).parse();
        return article && JSON.stringify({{ title: article.title, byline: article.byline,
            siteName: article.siteName, content: article.content, length: article.length,
            excerpt: article.excerpt, dir: article.dir, lang: article.lang }});
        }})()"
    );
    let target = webview.clone();
    webview.evaluate_javascript(parse, move |result| {
        let article = match result {
            Ok(JSValue::String(json)) => serde_json::from_str::<Value>(&json)
                .ok()
                .filter(|article| article["content"].is_string())
                .map_or(Article::Failed, Article::Parsed),
            _ => Article::Failed,
        };
        store(url.as_str(), article);
        target.load(reader_url(&url));
    });
}

fn store(url: &str, article: Article) {
    let mut articles = lock(&ARTICLES);
    articles.retain(|(kept, _)| kept != url);
    if articles.len() == ARTICLES_KEPT {
        articles.pop_front();
    }
    articles.push_back((url.to_owned(), article));
}

/// The data `reader.html` renders for `servo:reader?url=…`. Only navigations get the article
/// (web pages can fetch `servo:` URLs). Without one, the page is loaded first and parsed when
/// it finishes loading.
pub(crate) fn page_data(reader: &Url, navigation: bool) -> Value {
    let Some(url) = original_url(reader) else {
        return json!({"error": true});
    };
    if !navigation {
        return json!({"url": url.as_str()});
    }
    let articles = lock(&ARTICLES);
    match articles.iter().find(|(kept, _)| kept == url.as_str()) {
        Some((_, Article::Parsed(article))) => {
            let mut data = article.clone();
            data["url"] = url.as_str().into();
            data
        },
        Some((_, Article::Failed)) => json!({"url": url.as_str(), "error": true}),
        None if eligible(&url) => {
            lock(&PENDING).push(url.to_string());
            json!({"url": url.as_str(), "load": true})
        },
        None => json!({"url": url.as_str(), "error": true}),
    }
}

/// Reader settings (`reader.font_size` and friends in Firefox), kept in `<profile>/reader.json`
/// and set by the page through `servo:reader-settings?…`. Any page could call that, so only
/// the known settings with valid values are stored; they only change how Reader View looks.
pub(crate) fn settings() -> Value {
    let stored = super::profile()
        .and_then(|profile| std::fs::read_to_string(profile.join("reader.json")).ok())
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .unwrap_or_default();
    let mut settings = json!({"font_size": 5, "content_width": 3, "line_height": 4,
        "color_scheme": "auto", "font_type": "sans-serif"});
    for (key, value) in stored.as_object().into_iter().flatten() {
        if valid(key, &value.to_string().trim_matches('"').to_owned()) {
            settings[key] = value.clone();
        }
    }
    settings
}

fn valid(key: &str, value: &str) -> bool {
    match key {
        "font_size" => value.parse::<u8>().is_ok_and(|size| (1..=15).contains(&size)),
        "content_width" | "line_height" => value.parse::<u8>().is_ok_and(|v| (1..=9).contains(&v)),
        "color_scheme" => matches!(value, "auto" | "light" | "dark" | "sepia"),
        "font_type" => matches!(value, "sans-serif" | "serif"),
        _ => false,
    }
}

pub(crate) fn save_settings(url: &Url) {
    // Requests arrive on several network threads at once.
    static SAVING: Mutex<()> = Mutex::new(());
    let _saving = lock(&SAVING);
    let Some(profile) = super::profile() else {
        return;
    };
    let mut settings = settings();
    for (key, value) in url.query_pairs() {
        if valid(&key, &value) {
            settings[key.as_ref()] = match value.parse::<u8>() {
                Ok(number) => number.into(),
                Err(_) => value.as_ref().into(),
            };
        }
    }
    let temporary = profile.join("reader.json.tmp");
    if std::fs::write(&temporary, settings.to_string()).is_ok() {
        let _ = std::fs::rename(temporary, profile.join("reader.json"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_urls() {
        let page = Url::parse("https://example.com/a?b=c&d").unwrap();
        let reader = reader_url(&page);
        assert_eq!(reader.as_str(), "servo:reader?url=https%3A%2F%2Fexample.com%2Fa%3Fb%3Dc%26d");
        assert_eq!(original_url(&reader), Some(page));
        assert!(!eligible(&Url::parse("https://example.com/").unwrap()));
        assert!(eligible(&Url::parse("https://example.com/story").unwrap()));
        assert!(!eligible(&Url::parse("data:text/html,x").unwrap()));
        assert!(valid("font_size", "15") && !valid("font_size", "16") && !valid("x", "1"));
        assert!(!valid("color_scheme", "<script>"));
    }
}
