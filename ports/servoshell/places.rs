/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! History and bookmarks ("places"). They are kept in `<config dir>/places.sqlite`, whose tables
//! are a subset of Firefox's `places.sqlite` (`moz_places`, `moz_historyvisits`, `moz_bookmarks`,
//! same columns and units), so a Firefox profile can be imported by copying rows. The database
//! is opened on its own thread the first time it is needed; the UI thread only sends jobs to it
//! and reads the [`Snapshot`] the thread keeps up to date. See ADR-0007.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use log::warn;
use rusqlite::{Connection, OptionalExtension, params};
use servo::{EventLoopWaker, Image, PixelFormat, WebViewId};
use url::Url;

type Job = Box<dyn FnOnce(&Connection) + Send>;

const MICROS_PER_DAY: i64 = 86_400_000_000;
const UNFILED_FOLDER: i64 = 5;
const MAX_SUGGESTIONS: usize = 8;
const RECENT: usize = 15;

static PLACES: OnceLock<Places> = OnceLock::new();

/// Set up the store for `path`. Nothing is opened until the first job.
pub(crate) fn init(path: PathBuf, waker: Box<dyn EventLoopWaker>) {
    let _ = PLACES.set(Places {
        path,
        waker,
        worker: Mutex::new(None),
        shut_down: AtomicBool::new(false),
        changed: AtomicBool::new(false),
        snapshot: Mutex::new(Snapshot::default()),
        private_webviews: Mutex::new(HashSet::new()),
        last_visit: Mutex::new(HashMap::new()),
    });
}

/// The store, unless the profile keeps no history (no config dir, or not a desktop build).
pub(crate) fn get() -> Option<&'static Places> {
    PLACES.get()
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Entry {
    pub url: String,
    pub title: String,
}

pub(crate) struct Icon {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub(crate) struct Suggestion {
    pub url: String,
    pub title: String,
    pub bookmarked: bool,
    /// The host the icon belongs to, which identifies it for texture caching.
    pub host: String,
    pub icon: Option<Arc<Icon>>,
}

pub(crate) struct Suggestions {
    pub query: String,
    /// The text the typed text completes to, such as `wikipedia.org/` for `wik`.
    pub autofill: Option<String>,
    pub rows: Vec<Suggestion>,
}

/// What the UI shows, written by the database thread.
#[derive(Default)]
pub(crate) struct Snapshot {
    pub bookmarked: HashSet<String>,
    pub recent_bookmarks: Vec<Entry>,
    pub recent_history: Vec<Entry>,
    pub suggestions: Option<Suggestions>,
}

pub(crate) struct TopSite {
    pub url: String,
    pub title: String,
    pub png: Option<Vec<u8>>,
}

pub(crate) struct Places {
    path: PathBuf,
    waker: Box<dyn EventLoopWaker>,
    worker: Mutex<Option<(Sender<Job>, JoinHandle<()>)>>,
    shut_down: AtomicBool,
    changed: AtomicBool,
    snapshot: Mutex<Snapshot>,
    /// Tabs of private windows, whose new tab page shows no top sites.
    private_webviews: Mutex<HashSet<WebViewId>>,
    /// The last URL recorded for each tab, so that history list updates without a navigation
    /// (pruning, title changes) do not count as visits.
    last_visit: Mutex<HashMap<WebViewId, String>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_micros() as i64)
}

/// Only web pages and files go into history, never browser pages (`servo:`, `about:`) or
/// `data:` URLs.
pub(crate) fn recordable(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https" | "file")
}

/// Firefox's `rev_host`: the host reversed, with a trailing dot (`gro.aidepikiw.`).
fn rev_host(url: &str) -> String {
    let host = Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default();
    host.chars().rev().chain(std::iter::once('.')).collect()
}

fn host(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default()
}

/// A simplified Firefox frecency: each of the last ten visits scores by its age (100 within
/// 4 days, 70 within 14, 50 within 31, 30 within 90, else 10), bookmarked pages score 75%
/// more, and the mean score is multiplied by the visit count. An unvisited bookmark scores
/// 140, like Firefox's `unvisitedBookmarkBonus`; anything else unvisited scores 0.
pub(crate) fn frecency(visit_count: i64, visit_ages_days: &[i64], bookmarked: bool) -> i64 {
    if visit_count <= 0 || visit_ages_days.is_empty() {
        return if bookmarked { 140 } else { 0 };
    }
    let bonus = if bookmarked { 175 } else { 100 };
    let points: i64 = visit_ages_days
        .iter()
        .map(|age| {
            let weight = match age {
                ..=4 => 100,
                5..=14 => 70,
                15..=31 => 50,
                32..=90 => 30,
                _ => 10,
            };
            weight * bonus / 100
        })
        .sum();
    (visit_count as f64 * points as f64 / visit_ages_days.len() as f64).ceil() as i64
}

/// Whether every word of the query appears in the URL or the title, ignoring case.
pub(crate) fn matches(words: &[String], url: &str, title: &str) -> bool {
    let (url, title) = (url.to_lowercase(), title.to_lowercase());
    words
        .iter()
        .all(|word| url.contains(word.as_str()) || title.contains(word.as_str()))
}

/// The inline completion of `typed` to the host of `url`, as Firefox autofills origins:
/// `wik` and `https://en.wikipedia.org/wiki/X` give `wikipedia.org/` only if the host starts
/// with the typed text (ignoring `www.`).
pub(crate) fn autofill(typed: &str, url: &str) -> Option<String> {
    let typed = typed.to_lowercase();
    if typed.is_empty() || typed.contains(|c: char| c.is_whitespace() || c == '/' || c == ':') {
        return None;
    }
    let host = host(url);
    let host = if typed.starts_with("www.") {
        host.as_str()
    } else {
        host.strip_prefix("www.").unwrap_or(&host)
    };
    host.starts_with(&typed).then(|| format!("{host}/"))
}

fn like_pattern(text: &str) -> String {
    let escaped = text
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    format!("%{escaped}%")
}

const SCHEMA: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
CREATE TABLE IF NOT EXISTS moz_places (
    id INTEGER PRIMARY KEY,
    url LONGVARCHAR NOT NULL UNIQUE,
    title LONGVARCHAR,
    rev_host LONGVARCHAR,
    visit_count INTEGER DEFAULT 0,
    hidden INTEGER DEFAULT 0 NOT NULL,
    typed INTEGER DEFAULT 0 NOT NULL,
    frecency INTEGER DEFAULT -1 NOT NULL,
    last_visit_date INTEGER,
    guid TEXT UNIQUE
);
CREATE INDEX IF NOT EXISTS moz_places_hostindex ON moz_places (rev_host);
CREATE INDEX IF NOT EXISTS moz_places_frecencyindex ON moz_places (frecency);
CREATE INDEX IF NOT EXISTS moz_places_lastvisitdateindex ON moz_places (last_visit_date);
CREATE TABLE IF NOT EXISTS moz_historyvisits (
    id INTEGER PRIMARY KEY,
    from_visit INTEGER,
    place_id INTEGER,
    visit_date INTEGER,
    visit_type INTEGER,
    session INTEGER
);
CREATE INDEX IF NOT EXISTS moz_historyvisits_placedateindex
    ON moz_historyvisits (place_id, visit_date);
CREATE INDEX IF NOT EXISTS moz_historyvisits_dateindex ON moz_historyvisits (visit_date);
CREATE TABLE IF NOT EXISTS moz_bookmarks (
    id INTEGER PRIMARY KEY,
    type INTEGER,
    fk INTEGER DEFAULT NULL,
    parent INTEGER,
    position INTEGER,
    title LONGVARCHAR,
    keyword_id INTEGER,
    folder_type TEXT,
    dateAdded INTEGER,
    lastModified INTEGER,
    guid TEXT UNIQUE
);
CREATE INDEX IF NOT EXISTS moz_bookmarks_itemindex ON moz_bookmarks (fk, type);
INSERT OR IGNORE INTO moz_bookmarks (id, type, parent, position, title, guid) VALUES
    (1, 2, 0, 0, '', 'root________'),
    (2, 2, 1, 0, 'menu', 'menu________'),
    (3, 2, 1, 1, 'toolbar', 'toolbar_____'),
    (4, 2, 1, 2, 'tags', 'tags________'),
    (5, 2, 1, 3, 'unfiled', 'unfiled_____'),
    (6, 2, 1, 4, 'mobile', 'mobile______');
CREATE TABLE IF NOT EXISTS ferrate_icons (rev_host TEXT PRIMARY KEY, data BLOB NOT NULL);
";

fn open(path: &Path) -> rusqlite::Result<Connection> {
    let connection = Connection::open(path)?;
    connection.execute_batch(SCHEMA)?;
    Ok(connection)
}

/// Insert the place if it is new and return its id.
pub(crate) fn ensure_place(conn: &Connection, url: &str, title: Option<&str>) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO moz_places (url, title, rev_host, frecency, guid)
         VALUES (?1, ?2, ?3, 0, lower(hex(randomblob(6)))) ON CONFLICT (url) DO NOTHING",
        params![url, title, rev_host(url)],
    )?;
    conn.query_row("SELECT id FROM moz_places WHERE url = ?1", [url], |row| {
        row.get(0)
    })
}

pub(crate) fn update_frecency(conn: &Connection, place_id: i64, now: i64) -> rusqlite::Result<()> {
    let ages = conn
        .prepare_cached(
            "SELECT visit_date FROM moz_historyvisits WHERE place_id = ?1
             ORDER BY visit_date DESC LIMIT 10",
        )?
        .query_map([place_id], |row| row.get::<_, i64>(0))?
        .map(|date| date.map(|date| (now - date).max(0) / MICROS_PER_DAY))
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let (visit_count, bookmarked): (i64, bool) = conn.query_row(
        "SELECT visit_count, EXISTS (SELECT 1 FROM moz_bookmarks WHERE fk = ?1)
         FROM moz_places WHERE id = ?1",
        [place_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    conn.execute(
        "UPDATE moz_places SET frecency = ?2 WHERE id = ?1",
        params![place_id, frecency(visit_count, &ages, bookmarked)],
    )?;
    Ok(())
}

fn entries(conn: &Connection, sql: &str) -> rusqlite::Result<Vec<Entry>> {
    conn.prepare_cached(sql)?
        .query_map([RECENT as i64], |row| {
            let url: String = row.get(0)?;
            let title: Option<String> = row.get(1)?;
            Ok(Entry {
                title: title
                    .filter(|title| !title.is_empty())
                    .unwrap_or_else(|| url.clone()),
                url,
            })
        })?
        .collect()
}

fn icon_png(conn: &Connection, url: &str) -> rusqlite::Result<Option<Vec<u8>>> {
    conn.prepare_cached("SELECT data FROM ferrate_icons WHERE rev_host = ?1")?
        .query_row([rev_host(url)], |row| row.get(0))
        .optional()
}

fn decode_icon(png: &[u8]) -> Option<Icon> {
    let image = image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .ok()?
        .to_rgba8();
    Some(Icon {
        width: image.width(),
        height: image.height(),
        rgba: image.into_raw(),
    })
}

fn suggest(conn: &Connection, query: &str) -> rusqlite::Result<Suggestions> {
    let words: Vec<String> = query
        .to_lowercase()
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    let mut suggestions = Suggestions {
        query: query.to_owned(),
        autofill: None,
        rows: Vec::new(),
    };
    let Some(first) = words.first() else {
        return Ok(suggestions);
    };
    let mut statement = conn.prepare_cached(
        "SELECT url, title, EXISTS (SELECT 1 FROM moz_bookmarks WHERE fk = moz_places.id)
         FROM moz_places
         WHERE frecency > 0 AND (url LIKE ?1 ESCAPE '\\' OR title LIKE ?1 ESCAPE '\\')
         ORDER BY frecency DESC LIMIT 200",
    )?;
    let candidates = statement.query_map([like_pattern(first)], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?.unwrap_or_default(),
            row.get::<_, bool>(2)?,
        ))
    })?;
    let mut icons: HashMap<String, Option<Arc<Icon>>> = HashMap::new();
    for candidate in candidates {
        let (url, title, bookmarked) = candidate?;
        if suggestions.autofill.is_none() {
            suggestions.autofill = autofill(query, &url);
        }
        if suggestions.rows.len() < MAX_SUGGESTIONS && matches(&words, &url, &title) {
            let host = host(&url);
            let icon = match icons.get(&host) {
                Some(icon) => icon.clone(),
                None => {
                    let icon = icon_png(conn, &url)?
                        .and_then(|png| decode_icon(&png))
                        .map(Arc::new);
                    icons.insert(host.clone(), icon.clone());
                    icon
                },
            };
            suggestions.rows.push(Suggestion {
                url,
                title,
                bookmarked,
                host,
                icon,
            });
        }
    }
    Ok(suggestions)
}

fn top_sites(conn: &Connection) -> rusqlite::Result<Vec<TopSite>> {
    let mut statement = conn.prepare_cached(
        "SELECT url, title FROM moz_places WHERE visit_count > 0 AND frecency > 0
         ORDER BY frecency DESC LIMIT 100",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    })?;
    let mut sites_seen = HashSet::new();
    let mut sites = Vec::new();
    for row in rows {
        let (url, title) = row?;
        if sites.len() == 8 {
            break;
        }
        // One tile per site: scheme, host without `www.`, and port.
        let host = host(&url);
        let site = Url::parse(&url).ok().map(|parsed| {
            let bare = host.strip_prefix("www.").unwrap_or(&host).to_owned();
            (
                parsed.scheme().to_owned(),
                bare,
                parsed.port_or_known_default(),
            )
        });
        if !sites_seen.insert(site) {
            continue;
        }
        sites.push(TopSite {
            png: icon_png(conn, &url)?,
            title: title
                .filter(|title| !title.is_empty())
                .unwrap_or_else(|| host.strip_prefix("www.").unwrap_or(&host).to_owned()),
            url,
        });
    }
    Ok(sites)
}

fn toggle_bookmark(
    conn: &Connection,
    url: &str,
    title: Option<String>,
    now: i64,
) -> rusqlite::Result<()> {
    let title = title.filter(|title| !title.is_empty());
    let place_id = ensure_place(conn, url, title.as_deref())?;
    let removed = conn.execute("DELETE FROM moz_bookmarks WHERE fk = ?1", [place_id])?;
    if removed == 0 {
        conn.execute(
            "INSERT INTO moz_bookmarks (type, fk, parent, position, title, dateAdded,
             lastModified, guid)
             VALUES (1, ?1, ?2, (SELECT COUNT(*) FROM moz_bookmarks WHERE parent = ?2),
             COALESCE(?3, (SELECT title FROM moz_places WHERE id = ?1)), ?4, ?4,
             lower(hex(randomblob(6))))",
            params![place_id, UNFILED_FOLDER, title, now],
        )?;
    }
    update_frecency(conn, place_id, now)
}

fn clear_history(conn: &Connection, since: i64, now: i64) -> rusqlite::Result<()> {
    let transaction = conn.unchecked_transaction()?;
    conn.execute(
        "DELETE FROM moz_historyvisits WHERE visit_date >= ?1",
        [since],
    )?;
    conn.execute_batch(
        "UPDATE moz_places SET
             visit_count = (SELECT COUNT(*) FROM moz_historyvisits v WHERE v.place_id = moz_places.id),
             last_visit_date = (SELECT MAX(visit_date) FROM moz_historyvisits v WHERE v.place_id = moz_places.id)
         WHERE last_visit_date >= 0;
         DELETE FROM moz_places WHERE visit_count = 0 AND
             id NOT IN (SELECT fk FROM moz_bookmarks WHERE fk IS NOT NULL);
         DELETE FROM ferrate_icons WHERE rev_host NOT IN (SELECT rev_host FROM moz_places);",
    )?;
    let ids = conn
        .prepare("SELECT id FROM moz_places")?
        .query_map([], |row| row.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in ids {
        update_frecency(conn, id, now)?;
    }
    transaction.commit()
}

fn encode_icon(width: u32, height: u32, rgba: Vec<u8>) -> Option<Vec<u8>> {
    let image = image::RgbaImage::from_raw(width, height, rgba)?;
    let image = if width > 32 || height > 32 {
        image::imageops::resize(&image, 32, 32, image::imageops::FilterType::Triangle)
    } else {
        image
    };
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image)
        .write_to(&mut png, image::ImageFormat::Png)
        .ok()?;
    Some(png.into_inner())
}

fn to_rgba(image: &Image) -> Vec<u8> {
    let data = image.data();
    match image.format {
        PixelFormat::K8 => data.iter().flat_map(|&k| [k, k, k, 255]).collect(),
        PixelFormat::KA8 => data
            .chunks_exact(2)
            .flat_map(|pixel| [pixel[0], pixel[0], pixel[0], pixel[1]])
            .collect(),
        PixelFormat::RGB8 => data
            .chunks_exact(3)
            .flat_map(|pixel| [pixel[0], pixel[1], pixel[2], 255])
            .collect(),
        PixelFormat::RGBA8 => data.to_vec(),
        PixelFormat::BGRA8 => data
            .chunks_exact(4)
            .flat_map(|pixel| [pixel[2], pixel[1], pixel[0], pixel[3]])
            .collect(),
    }
}

impl Places {
    /// Queue `job` on the database thread, starting the thread on first use.
    fn run(
        &'static self,
        job: impl FnOnce(&Places, &Connection) -> rusqlite::Result<()> + Send + 'static,
    ) {
        if self.shut_down.load(Ordering::Relaxed) {
            return;
        }
        let mut worker = lock(&self.worker);
        let sender = &worker
            .get_or_insert_with(|| {
                let (sender, receiver) = channel::<Job>();
                let path = self.path.clone();
                let thread = std::thread::Builder::new()
                    .name("Places".into())
                    .spawn(move || {
                        let connection = match open(&path) {
                            Ok(connection) => connection,
                            Err(error) => return warn!("Could not open {path:?}: {error}"),
                        };
                        if let Err(error) = self.refresh(&connection, true) {
                            warn!("Could not read {path:?}: {error}");
                        }
                        for job in receiver {
                            job(&connection);
                        }
                    })
                    .expect("Could not start the places thread");
                (sender, thread)
            })
            .0;
        let _ = sender.send(Box::new(move |connection| {
            if let Err(error) = job(self, connection) {
                warn!("places: {error}");
            }
        }));
    }

    /// Re-read the lists the UI shows and wake the UI thread to show them.
    fn refresh(&self, conn: &Connection, bookmarks: bool) -> rusqlite::Result<()> {
        let recent_history = entries(
            conn,
            "SELECT url, title FROM moz_places WHERE visit_count > 0
             ORDER BY last_visit_date DESC LIMIT ?1",
        )?;
        let mut snapshot = if bookmarks {
            let recent_bookmarks = entries(
                conn,
                "SELECT p.url, COALESCE(b.title, p.title) FROM moz_bookmarks b
                 JOIN moz_places p ON p.id = b.fk WHERE b.type = 1
                 ORDER BY b.dateAdded DESC LIMIT ?1",
            )?;
            let bookmarked = conn
                .prepare_cached(
                    "SELECT p.url FROM moz_bookmarks b JOIN moz_places p ON p.id = b.fk",
                )?
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<HashSet<String>>>()?;
            let mut snapshot = lock(&self.snapshot);
            snapshot.recent_bookmarks = recent_bookmarks;
            snapshot.bookmarked = bookmarked;
            snapshot
        } else {
            lock(&self.snapshot)
        };
        snapshot.recent_history = recent_history;
        drop(snapshot);
        self.notify();
        Ok(())
    }

    fn notify(&self) {
        self.changed.store(true, Ordering::Release);
        self.waker.wake();
    }

    /// Whether the snapshot changed since the last call, so the UI should be redrawn.
    pub(crate) fn take_changed(&self) -> bool {
        self.changed.swap(false, Ordering::Acquire)
    }

    pub(crate) fn snapshot(&self) -> MutexGuard<'_, Snapshot> {
        lock(&self.snapshot)
    }

    pub(crate) fn mark_private(&self, webview: WebViewId) {
        lock(&self.private_webviews).insert(webview);
    }

    pub(crate) fn is_private(&self, webview: WebViewId) -> bool {
        lock(&self.private_webviews).contains(&webview)
    }

    pub(crate) fn forget_webview(&self, webview: WebViewId) {
        lock(&self.private_webviews).remove(&webview);
        lock(&self.last_visit).remove(&webview);
    }

    /// Record that `webview` now shows `url`, unless it was already the last recorded URL.
    pub(crate) fn record_visit(&'static self, webview: WebViewId, url: &Url) {
        if !recordable(url) {
            lock(&self.last_visit).remove(&webview);
            return;
        }
        let url = url.to_string();
        if lock(&self.last_visit).insert(webview, url.clone()).as_ref() == Some(&url) {
            return;
        }
        self.run(move |places, conn| {
            let now = now();
            let place_id = ensure_place(conn, &url, None)?;
            conn.execute(
                "UPDATE moz_places SET visit_count = visit_count + 1, last_visit_date = ?2
                 WHERE id = ?1",
                params![place_id, now],
            )?;
            conn.execute(
                "INSERT INTO moz_historyvisits (place_id, visit_date, visit_type, from_visit, session)
                 VALUES (?1, ?2, 1, 0, 0)",
                params![place_id, now],
            )?;
            update_frecency(conn, place_id, now)?;
            places.refresh(conn, false)
        });
    }

    pub(crate) fn set_title(&'static self, url: &Url, title: String) {
        if !recordable(url) || title.is_empty() {
            return;
        }
        let url = url.to_string();
        self.run(move |places, conn| {
            let changed = conn.execute(
                "UPDATE moz_places SET title = ?2 WHERE url = ?1 AND title IS NOT ?2",
                params![url, title],
            )?;
            if changed > 0 {
                places.refresh(conn, false)?;
            }
            Ok(())
        });
    }

    pub(crate) fn set_favicon(&'static self, url: &Url, image: &Image) {
        if !recordable(url) || url.host_str().is_none() {
            return;
        }
        let (url, width, height, rgba) =
            (url.to_string(), image.width, image.height, to_rgba(image));
        self.run(move |_, conn| {
            if let Some(png) = encode_icon(width, height, rgba) {
                conn.execute(
                    "INSERT OR REPLACE INTO ferrate_icons (rev_host, data) VALUES (?1, ?2)",
                    params![rev_host(&url), png],
                )?;
            }
            Ok(())
        });
    }

    pub(crate) fn is_bookmarked(&self, url: &str) -> bool {
        lock(&self.snapshot).bookmarked.contains(url)
    }

    /// Bookmark the page into "Other Bookmarks", or remove its bookmarks if it has any.
    pub(crate) fn toggle_bookmark(&'static self, url: &Url, title: Option<String>) {
        let url = url.to_string();
        self.run(move |places, conn| {
            toggle_bookmark(conn, &url, title, now())?;
            places.refresh(conn, true)
        });
    }

    /// Look up suggestions for the address bar; they appear in the snapshot.
    pub(crate) fn query(&'static self, text: String) {
        self.run(move |places, conn| {
            let suggestions = suggest(conn, &text)?;
            lock(&places.snapshot).suggestions = Some(suggestions);
            places.notify();
            Ok(())
        });
    }

    /// Delete the visits since `since` (microseconds since the epoch; 0 for all history).
    /// Bookmarks are kept.
    pub(crate) fn clear_history(&'static self, since: i64) {
        lock(&self.last_visit).clear();
        self.run(move |places, conn| {
            clear_history(conn, since, now())?;
            lock(&places.snapshot).suggestions = None;
            places.refresh(conn, true)
        });
    }

    /// The most frecent sites, one per host, for the new tab page. Waits for the database
    /// thread, so only call this off the UI thread.
    pub(crate) async fn top_sites(&'static self) -> Vec<TopSite> {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        self.run(move |_, conn| {
            let _ = sender.send(top_sites(conn)?);
            Ok(())
        });
        receiver.await.unwrap_or_default()
    }

    /// Run `job` on the database thread (imports, sync), then refresh what the UI shows. Waits
    /// for the database thread, so only call this off the UI thread.
    pub(crate) async fn transaction<T: Send + 'static>(
        &'static self,
        job: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> Result<T, String> {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        self.run(move |places, conn| {
            let result = conn.unchecked_transaction().and_then(|transaction| {
                let result = job(conn)?;
                transaction.commit()?;
                Ok(result)
            });
            let _ = sender.send(result.map_err(|error| error.to_string()));
            places.refresh(conn, true)
        });
        receiver
            .await
            .unwrap_or_else(|_| Err("The history database is not available".into()))
    }

    /// Finish the queued writes and close the database.
    pub(crate) fn shutdown(&self) {
        self.shut_down.store(true, Ordering::Relaxed);
        if let Some((sender, thread)) = lock(&self.worker).take() {
            drop(sender);
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frecency_prefers_recent_and_frequent() {
        assert_eq!(frecency(0, &[], false), 0);
        assert_eq!(frecency(0, &[], true), 140);
        assert_eq!(frecency(1, &[0], false), 100);
        assert_eq!(frecency(3, &[0, 1, 2], false), 300);
        assert_eq!(frecency(1, &[0], true), 175);
        assert_eq!(frecency(1, &[10], false), 70);
        assert_eq!(frecency(1, &[200], false), 10);
        // Ten old visits rank below two recent ones.
        assert!(frecency(10, &[100; 10], false) < frecency(2, &[1, 1], false));
        assert!(frecency(2, &[1, 1], false) > frecency(1, &[1], false));
    }

    #[test]
    fn matching() {
        let words = |text: &str| -> Vec<String> {
            text.to_lowercase()
                .split_whitespace()
                .map(str::to_owned)
                .collect()
        };
        let url = "https://en.wikipedia.org/wiki/Rust";
        assert!(matches(&words("wiki"), url, "Rust - Wikipedia"));
        assert!(matches(&words("RUST wiki"), url, ""));
        assert!(matches(
            &words("programming"),
            url,
            "Rust (programming language)"
        ));
        assert!(!matches(&words("rust golang"), url, "Rust"));
        assert_eq!(like_pattern("50%_a\\"), "%50\\%\\_a\\\\%");
    }

    #[test]
    fn autofill_completes_hosts() {
        let url = "https://www.wikipedia.org/wiki/Main_Page";
        assert_eq!(autofill("wik", url).as_deref(), Some("wikipedia.org/"));
        assert_eq!(autofill("WIK", url).as_deref(), Some("wikipedia.org/"));
        assert_eq!(
            autofill("www.wik", url).as_deref(),
            Some("www.wikipedia.org/")
        );
        assert_eq!(autofill("pedia", url), None);
        assert_eq!(autofill("wik pedia", url), None);
        assert_eq!(autofill("wikipedia.org/wiki", url), None);
        assert_eq!(autofill("", url), None);
    }

    fn frecency_of(conn: &Connection, url: &str) -> i64 {
        conn.query_row(
            "SELECT frecency FROM moz_places WHERE url = ?1",
            [url],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn records_and_bookmarks() {
        let dir = std::env::temp_dir().join(format!("places-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("places.sqlite");
        let _ = std::fs::remove_file(&path);
        let conn = open(&path).unwrap();
        let now = now();
        for (url, visits) in [("https://a.example/", 3), ("https://b.example/x", 1)] {
            let id = ensure_place(&conn, url, Some("Title")).unwrap();
            for _ in 0..visits {
                conn.execute(
                    "UPDATE moz_places SET visit_count = visit_count + 1, last_visit_date = ?2 WHERE id = ?1",
                    params![id, now],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO moz_historyvisits (place_id, visit_date, visit_type) VALUES (?1, ?2, 1)",
                    params![id, now],
                )
                .unwrap();
            }
            update_frecency(&conn, id, now).unwrap();
        }
        let found = suggest(&conn, "example").unwrap();
        let urls: Vec<_> = found.rows.iter().map(|row| row.url.as_str()).collect();
        assert_eq!(urls, ["https://a.example/", "https://b.example/x"]);
        assert_eq!(
            suggest(&conn, "b.ex").unwrap().autofill.as_deref(),
            Some("b.example/")
        );
        assert_eq!(top_sites(&conn).unwrap().len(), 2);

        // Bookmarking ranks an unvisited page and marks it; toggling again removes it.
        toggle_bookmark(&conn, "https://c.example/", Some("C".into()), now).unwrap();
        let found = suggest(&conn, "c.example").unwrap();
        assert!(found.rows[0].bookmarked);
        assert_eq!(found.rows[0].title, "C");
        toggle_bookmark(&conn, "https://c.example/", None, now).unwrap();
        assert!(suggest(&conn, "c.example").unwrap().rows.is_empty());
        let before = frecency_of(&conn, "https://b.example/x");
        toggle_bookmark(&conn, "https://b.example/x", None, now).unwrap();
        assert!(frecency_of(&conn, "https://b.example/x") > before);

        // Clearing keeps bookmarked places (unvisited) and drops the rest.
        clear_history(&conn, 0, now).unwrap();
        let left: Vec<(String, i64)> = conn
            .prepare("SELECT url, visit_count FROM moz_places")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(left, [("https://b.example/x".to_owned(), 0)]);
        assert_eq!(frecency_of(&conn, "https://b.example/x"), 140);
        assert!(top_sites(&conn).unwrap().is_empty());
        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
