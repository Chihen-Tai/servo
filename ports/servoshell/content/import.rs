/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! "Import browser data…": bookmarks and history from a local Firefox or Chrome profile into
//! Ferrate's `places.sqlite` (ADR-0007), and Firefox's cookies. Profiles are only looked at when
//! the user opens the import page, and only read when they start an import. The databases are
//! copied first, since the other browser may be running and holding them locked.
//!
//! Passwords are not imported: Firefox's `logins.json` is encrypted with a key in `key4.db`
//! (NSS), and Chrome's passwords and cookies with a key in the macOS Keychain.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use cookie::Cookie;
use cookie::time::OffsetDateTime;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::{Value, json};
use servo::Servo;
use url::Url;

use super::lock;
use crate::places::{ensure_place, now, update_frecency};

/// Microseconds between 1601-01-01 (Chrome's epoch) and 1970-01-01.
const CHROME_EPOCH_OFFSET: i64 = 11_644_473_600_000_000;

static COOKIES: Mutex<Vec<(Url, Cookie<'static>)>> = Mutex::new(Vec::new());

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Browser {
    Firefox,
    Chrome,
}

pub(crate) struct Source {
    browser: Browser,
    name: String,
    path: PathBuf,
}

fn home() -> Option<PathBuf> {
    // Tests point this at a synthetic home with made-up profiles.
    std::env::var_os("FERRATE_IMPORT_HOME")
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
}

/// The profiles of the other browsers on this machine.
fn find_sources() -> Vec<Source> {
    let Some(home) = home() else {
        return vec![];
    };
    let support = home.join("Library/Application Support");
    let mut sources = vec![];
    for (browser, label, root, marker) in [
        (Browser::Firefox, "Firefox", support.join("Firefox/Profiles"), "places.sqlite"),
        (Browser::Firefox, "Firefox", home.join(".mozilla/firefox"), "places.sqlite"),
        (Browser::Chrome, "Chrome", support.join("Google/Chrome"), "History"),
        (Browser::Chrome, "Chromium", support.join("Chromium"), "History"),
        (Browser::Chrome, "Chrome", home.join(".config/google-chrome"), "History"),
        (Browser::Chrome, "Chromium", home.join(".config/chromium"), "History"),
        // Linux: Firefox as a snap (Ubuntu's default) or a flatpak.
        (Browser::Firefox, "Firefox", home.join("snap/firefox/common/.mozilla/firefox"), "places.sqlite"),
        (Browser::Firefox, "Firefox", home.join(".var/app/org.mozilla.firefox/.mozilla/firefox"), "places.sqlite"),
        // Windows: %APPDATA% and %LOCALAPPDATA%.
        (Browser::Firefox, "Firefox", home.join("AppData/Roaming/Mozilla/Firefox/Profiles"), "places.sqlite"),
        (Browser::Chrome, "Chrome", home.join("AppData/Local/Google/Chrome/User Data"), "History"),
        (Browser::Chrome, "Chromium", home.join("AppData/Local/Chromium/User Data"), "History"),
        (Browser::Chrome, "Edge", home.join("AppData/Local/Microsoft/Edge/User Data"), "History"),
    ] {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        let mut found: Vec<_> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.join(marker).is_file() || path.join("Bookmarks").is_file())
            .collect();
        found.sort();
        for path in found {
            let profile = path.file_name().unwrap_or_default().to_string_lossy();
            sources.push(Source {
                browser,
                name: format!("{label} — {profile}"),
                path,
            });
        }
    }
    sources
}

pub(crate) fn sources() -> Value {
    let sources: Vec<_> = find_sources()
        .iter()
        .map(|source| {
            json!({
                "browser": match source.browser { Browser::Firefox => "firefox", Browser::Chrome => "chrome" },
                "name": source.name,
                "path": source.path.to_string_lossy(),
            })
        })
        .collect();
    json!({ "sources": sources, "places": crate::places::get().is_some() })
}

pub(crate) struct Options {
    path: String,
    bookmarks: bool,
    history: bool,
    cookies: bool,
}

impl Options {
    pub(crate) fn from_url(url: &Url) -> Self {
        let flag = |name| super::query_param(url, name).as_deref() == Some("1");
        Self {
            path: super::query_param(url, "path").unwrap_or_default(),
            bookmarks: flag("bookmarks"),
            history: flag("history"),
            cookies: flag("cookies"),
        }
    }
}

/// Import from one of the profiles [`sources`] lists.
pub(crate) async fn run(options: Options) -> Value {
    let Some(source) = find_sources()
        .into_iter()
        .find(|source| source.path.to_string_lossy() == options.path)
    else {
        return json!({"error": "Unknown profile"});
    };
    let Some(places) = crate::places::get() else {
        return json!({"error": "This profile keeps no history (temporary storage)"});
    };
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = sender.send(read_source(&source, &options));
    });
    let data = match receiver.await {
        Ok(Ok(data)) => data,
        Ok(Err(error)) => return json!({"error": error}),
        Err(_) => return json!({"error": "The import failed"}),
    };
    let cookies = data.cookies.len();
    if cookies > 0 {
        lock(&COOKIES).extend(data.cookies);
        super::wake();
    }
    let (history, bookmarks) = (data.history, data.bookmarks);
    match places
        .transaction(move |conn| {
            let history = import_history(conn, &history)?;
            let mut added = 0;
            for (root, nodes) in &bookmarks {
                added += import_bookmarks(conn, *root, nodes)?;
            }
            Ok((history, added))
        })
        .await
    {
        Ok(((pages, visits), bookmarks)) => {
            json!({"history": pages, "visits": visits, "bookmarks": bookmarks, "cookies": cookies})
        },
        Err(error) => json!({"error": error}),
    }
}

/// Set the imported cookies; called on the UI thread, where the cookie store is reachable.
pub(crate) fn apply_cookies(servo: &Servo) {
    let cookies = std::mem::take(&mut *lock(&COOKIES));
    let manager = servo.site_data_manager();
    for (url, cookie) in cookies {
        manager.set_cookie_for_url(url, cookie, Some(Box::new(|| {})));
    }
}

struct Page {
    url: String,
    title: Option<String>,
    /// PRTime and Firefox visit type.
    visits: Vec<(i64, i64)>,
}

struct Node {
    url: Option<String>,
    title: String,
    folder: bool,
    added: i64,
    modified: i64,
    guid: String,
    children: Vec<Node>,
}

#[derive(Default)]
struct Data {
    history: Vec<Page>,
    /// Ferrate root folder id (2 menu, 3 toolbar, 5 unfiled, 6 mobile) and its contents.
    bookmarks: Vec<(i64, Vec<Node>)>,
    cookies: Vec<(Url, Cookie<'static>)>,
}

fn read_source(source: &Source, options: &Options) -> Result<Data, String> {
    let copies = std::env::temp_dir().join(format!("ferrate-import-{}", super::random_hex(8)));
    std::fs::create_dir_all(&copies).map_err(|error| error.to_string())?;
    let result = match source.browser {
        Browser::Firefox => read_firefox(&source.path, &copies, options),
        Browser::Chrome => read_chrome(&source.path, &copies, options),
    };
    let _ = std::fs::remove_dir_all(&copies);
    result.map_err(|error| error.to_string())
}

/// Copy a SQLite database and its journal, then open the copy read-only.
fn open_copy(path: &Path, copies: &Path) -> rusqlite::Result<Option<Connection>> {
    if !path.is_file() {
        return Ok(None);
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let copy = copies.join(name.as_ref());
    for suffix in ["", "-wal", "-journal"] {
        let from = PathBuf::from(format!("{}{suffix}", path.display()));
        if from.is_file() {
            std::fs::copy(&from, format!("{}{suffix}", copy.display()))
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(error.into()))?;
        }
    }
    // Read-write so SQLite can replay a copied write-ahead log; only the copy changes.
    Connection::open_with_flags(&copy, OpenFlags::SQLITE_OPEN_READ_WRITE).map(Some)
}

fn importable(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| crate::places::recordable(&url))
}

fn read_firefox(profile: &Path, copies: &Path, options: &Options) -> rusqlite::Result<Data> {
    let mut data = Data::default();
    if options.history || options.bookmarks {
        let Some(conn) = open_copy(&profile.join("places.sqlite"), copies)? else {
            return Ok(data);
        };
        if options.history {
            let mut visits: HashMap<i64, Vec<(i64, i64)>> = HashMap::new();
            let mut statement =
                conn.prepare("SELECT place_id, visit_date, visit_type FROM moz_historyvisits")?;
            for row in statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))? {
                let (place, date, kind): (i64, i64, i64) = row?;
                visits.entry(place).or_default().push((date, kind));
            }
            let mut statement = conn.prepare("SELECT id, url, title FROM moz_places")?;
            for row in statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))? {
                let (id, url, title): (i64, String, Option<String>) = row?;
                if let Some(visits) = visits.remove(&id).filter(|_| importable(&url)) {
                    data.history.push(Page { url, title, visits });
                }
            }
        }
        if options.bookmarks {
            data.bookmarks = firefox_bookmarks(&conn)?;
        }
    }
    if options.cookies &&
        let Some(conn) = open_copy(&profile.join("cookies.sqlite"), copies)?
    {
        data.cookies = firefox_cookies(&conn)?;
    }
    Ok(data)
}

fn firefox_bookmarks(conn: &Connection) -> rusqlite::Result<Vec<(i64, Vec<Node>)>> {
    struct Row {
        id: i64,
        parent: i64,
        kind: i64,
        node: Node,
    }
    let mut statement = conn.prepare(
        "SELECT b.id, b.parent, b.type, b.title, b.dateAdded, b.lastModified, b.guid, p.url
         FROM moz_bookmarks b LEFT JOIN moz_places p ON p.id = b.fk
         ORDER BY b.parent, b.position",
    )?;
    let rows = statement
        .query_map([], |row| {
            Ok(Row {
                id: row.get(0)?,
                parent: row.get(1)?,
                kind: row.get(2)?,
                node: Node {
                    title: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                    added: row.get::<_, Option<i64>>(4)?.unwrap_or(0),
                    modified: row.get::<_, Option<i64>>(5)?.unwrap_or(0),
                    guid: row.get(6)?,
                    url: row.get(7)?,
                    folder: row.get::<_, i64>(2)? == 2,
                    children: vec![],
                },
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut children: HashMap<i64, Vec<Row>> = HashMap::new();
    let mut roots = HashMap::new();
    for row in rows {
        if row.node.guid.ends_with('_') && row.kind == 2 {
            roots.insert(row.node.guid.clone(), row.id);
        }
        children.entry(row.parent).or_default().push(row);
    }
    fn build(id: i64, children: &mut HashMap<i64, Vec<Row>>) -> Vec<Node> {
        let rows = children.remove(&id).unwrap_or_default();
        rows.into_iter()
            .filter(|row| row.kind != 3 && (row.kind == 2 || row.node.url.as_deref().is_some_and(importable)))
            .map(|mut row| {
                if row.kind == 2 {
                    row.node.children = build(row.id, children);
                }
                row.node
            })
            .collect()
    }
    let mut result = vec![];
    for (guid, target) in [("menu________", 2), ("toolbar_____", 3), ("unfiled_____", 5), ("mobile______", 6)] {
        if let Some(&id) = roots.get(guid) {
            result.push((target, build(id, &mut children)));
        }
    }
    Ok(result)
}

fn firefox_cookies(conn: &Connection) -> rusqlite::Result<Vec<(Url, Cookie<'static>)>> {
    let now = OffsetDateTime::now_utc().unix_timestamp();
    let mut statement = conn.prepare(
        "SELECT name, value, host, path, expiry, isSecure, isHttpOnly, sameSite FROM moz_cookies",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, bool>(5)?,
            row.get::<_, bool>(6)?,
            row.get::<_, i64>(7)?,
        ))
    })?;
    let mut cookies = vec![];
    for row in rows {
        let (name, value, host, path, expiry, secure, http_only, same_site) = row?;
        // Newer Firefox versions store milliseconds.
        let expiry = if expiry > 100_000_000_000 { expiry / 1000 } else { expiry };
        let Ok(expires) = OffsetDateTime::from_unix_timestamp(expiry) else {
            continue;
        };
        let bare_host = host.trim_start_matches('.').to_owned();
        let scheme = if secure { "https" } else { "http" };
        if expiry <= now || bare_host.is_empty() {
            continue;
        }
        let Ok(url) = Url::parse(&format!("{scheme}://{bare_host}{path}")) else {
            continue;
        };
        let mut builder = Cookie::build((name, value))
            .path(path)
            .secure(secure)
            .http_only(http_only)
            .expires(expires)
            .same_site(match same_site {
                1 => cookie::SameSite::Lax,
                2 => cookie::SameSite::Strict,
                _ => cookie::SameSite::None,
            });
        if host.starts_with('.') {
            builder = builder.domain(bare_host);
        }
        cookies.push((url, builder.build()));
    }
    Ok(cookies)
}

fn chrome_time(webkit: i64) -> i64 {
    (webkit - CHROME_EPOCH_OFFSET).max(0)
}

/// Firefox bookmark GUIDs are 12 URL-safe base64 characters; Chrome's are UUIDs.
fn chrome_guid(guid: &str) -> String {
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, format!("chrome:{guid}").as_bytes());
    URL_SAFE_NO_PAD.encode(digest.as_ref())[..12].to_owned()
}

fn read_chrome(profile: &Path, copies: &Path, options: &Options) -> rusqlite::Result<Data> {
    let mut data = Data::default();
    if options.history &&
        let Some(conn) = open_copy(&profile.join("History"), copies)?
    {
        let mut visits: HashMap<i64, Vec<(i64, i64)>> = HashMap::new();
        let mut statement = conn.prepare("SELECT url, visit_time, transition FROM visits")?;
        for row in statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))? {
            let (url, time, transition): (i64, i64, i64) = row?;
            // Chrome's core transition types to Firefox's visit types.
            let kind = match transition & 0xff {
                1 => 2,
                2 => 3,
                8 => 9,
                _ => 1,
            };
            visits.entry(url).or_default().push((chrome_time(time), kind));
        }
        let mut statement = conn.prepare("SELECT id, url, title FROM urls")?;
        for row in statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))? {
            let (id, url, title): (i64, String, Option<String>) = row?;
            if let Some(visits) = visits.remove(&id).filter(|_| importable(&url)) {
                data.history.push(Page { url, title, visits });
            }
        }
    }
    if options.bookmarks &&
        let Ok(text) = std::fs::read_to_string(profile.join("Bookmarks"))
    {
        let json: Value = serde_json::from_str(&text)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(error.into()))?;
        fn build(node: &Value) -> Option<Node> {
            let time = |key: &str| {
                node[key].as_str().and_then(|time| time.parse().ok()).map_or(0, chrome_time)
            };
            let folder = node["type"] == "folder";
            let url = node["url"].as_str().map(str::to_owned);
            if !folder && !url.as_deref().is_some_and(importable) {
                return None;
            }
            Some(Node {
                url,
                title: node["name"].as_str().unwrap_or_default().to_owned(),
                folder,
                added: time("date_added"),
                modified: time("date_modified").max(time("date_added")),
                guid: chrome_guid(node["guid"].as_str().unwrap_or_default()),
                children: node["children"].as_array().into_iter().flatten().filter_map(build).collect(),
            })
        }
        for (root, target) in [("bookmark_bar", 3), ("other", 5), ("synced", 6)] {
            if let Some(root) = build(&json["roots"][root]) {
                data.bookmarks.push((target, root.children));
            }
        }
    }
    Ok(data)
}

/// Add the pages and their visits; visits already present (a second import) are skipped.
/// Returns the number of pages and of new visits.
fn import_history(conn: &Connection, pages: &[Page]) -> rusqlite::Result<(usize, usize)> {
    let now = now();
    let mut touched = HashSet::new();
    let mut new_visits = 0;
    for page in pages {
        let place = ensure_place(conn, &page.url, page.title.as_deref())?;
        conn.execute(
            "UPDATE moz_places SET title = ?2 WHERE id = ?1 AND title IS NULL",
            params![place, page.title],
        )?;
        let mut insert = conn.prepare_cached(
            "INSERT INTO moz_historyvisits (place_id, visit_date, visit_type, from_visit, session)
             SELECT ?1, ?2, ?3, 0, 0 WHERE NOT EXISTS
             (SELECT 1 FROM moz_historyvisits WHERE place_id = ?1 AND visit_date = ?2)",
        )?;
        for (date, kind) in &page.visits {
            new_visits += insert.execute(params![place, date, kind])?;
        }
        touched.insert(place);
    }
    for place in &touched {
        conn.execute(
            "UPDATE moz_places SET
                 visit_count = (SELECT COUNT(*) FROM moz_historyvisits WHERE place_id = ?1),
                 last_visit_date = (SELECT MAX(visit_date) FROM moz_historyvisits WHERE place_id = ?1)
             WHERE id = ?1",
            [place],
        )?;
        update_frecency(conn, *place, now)?;
    }
    Ok((touched.len(), new_visits))
}

/// Add bookmarks and folders under `parent`, keeping their GUIDs; items whose GUID is already
/// present (a second import) are skipped, and existing folders are filled in.
fn import_bookmarks(conn: &Connection, parent: i64, nodes: &[Node]) -> rusqlite::Result<usize> {
    let mut added = 0;
    for node in nodes {
        let existing: Option<i64> = conn
            .query_row("SELECT id FROM moz_bookmarks WHERE guid = ?1", [&node.guid], |row| row.get(0))
            .optional()?;
        let place = match (&node.url, node.folder) {
            (Some(url), false) => Some(ensure_place(conn, url, Some(&node.title))?),
            _ => None,
        };
        let id = match existing {
            Some(id) => id,
            None => {
                conn.execute(
                    "INSERT INTO moz_bookmarks (type, fk, parent, position, title, dateAdded,
                     lastModified, guid)
                     VALUES (?1, ?2, ?3, (SELECT COUNT(*) FROM moz_bookmarks WHERE parent = ?3),
                     ?4, ?5, ?6, ?7)",
                    params![
                        if node.folder { 2 } else { 1 },
                        place,
                        parent,
                        node.title,
                        node.added,
                        node.modified,
                        node.guid
                    ],
                )?;
                let id = conn.last_insert_rowid();
                if let Some(place) = place {
                    update_frecency(conn, place, now())?;
                }
                added += 1;
                id
            },
        };
        if node.folder {
            added += import_bookmarks(conn, id, &node.children)?;
        }
    }
    Ok(added)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chrome_values() {
        assert_eq!(chrome_time(13_300_000_000_000_000), 13_300_000_000_000_000 - CHROME_EPOCH_OFFSET);
        assert_eq!(chrome_guid("00000000-0000-4000-a000-000000000001").len(), 12);
        assert_ne!(chrome_guid("a"), chrome_guid("b"));
        assert!(importable("https://example.com/") && !importable("place:sort=8") && !importable("javascript:x"));
    }
}
