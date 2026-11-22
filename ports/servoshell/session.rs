/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The open windows and tabs, saved so that they can be restored on the next start.

use std::path::Path;

use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub(crate) struct Session {
    pub windows: Vec<SessionWindow>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub(crate) struct SessionWindow {
    pub tabs: Vec<SessionTab>,
    /// The index of the selected tab in `tabs`.
    pub active: usize,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub(crate) struct SessionTab {
    pub url: String,
    pub title: Option<String>,
    /// The container (contextual identity) of the tab; 0 is none.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub container: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl SessionTab {
    pub(crate) fn new(url: &Url, title: Option<String>) -> Self {
        Self {
            url: url.to_string(),
            title,
            container: 0,
        }
    }

    pub(crate) fn in_container(mut self, container: u32) -> Self {
        self.container = container;
        self
    }

    pub(crate) fn url(&self) -> Option<Url> {
        Url::parse(&self.url).ok()
    }

    /// Whether this tab is worth restoring or reopening.
    pub(crate) fn has_content(&self) -> bool {
        !matches!(self.url.as_str(), "about:blank" | "servo:newtab")
    }
}

impl Session {
    /// Read a saved session, dropping tabs whose URL no longer parses and empty windows.
    pub(crate) fn load(path: &Path) -> Option<Session> {
        let mut session: Session = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
        for window in &mut session.windows {
            let active = window.tabs.get(window.active).cloned();
            window.tabs.retain(|tab| tab.url().is_some());
            window.active = active
                .and_then(|active| window.tabs.iter().position(|tab| *tab == active))
                .unwrap_or(0);
        }
        session.windows.retain(|window| !window.tabs.is_empty());
        (!session.windows.is_empty()).then_some(session)
    }

    /// Write the session atomically, so that a crash never leaves a truncated file behind.
    pub(crate) fn save(&self, path: &Path) -> std::io::Result<()> {
        let temporary = path.with_extension("json.tmp");
        std::fs::write(&temporary, serde_json::to_vec(self)?)?;
        std::fs::rename(temporary, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_sanitize() {
        let directory =
            std::env::temp_dir().join(format!("ferrate-session-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("session.json");
        let tab = |url: &str| SessionTab {
            url: url.into(),
            title: Some(format!("title of {url}")),
            container: 0,
        };

        let session = Session {
            windows: vec![SessionWindow {
                tabs: vec![
                    tab("https://a.test/"),
                    tab("https://b.test/"),
                    tab("servo:newtab"),
                ],
                active: 1,
            }],
        };
        session.save(&path).unwrap();
        assert_eq!(Session::load(&path), Some(session));

        let broken = Session {
            windows: vec![
                SessionWindow {
                    tabs: vec![tab("not a url"), tab("https://b.test/")],
                    active: 1,
                },
                SessionWindow::default(),
            ],
        };
        broken.save(&path).unwrap();
        let loaded = Session::load(&path).unwrap();
        assert_eq!(loaded.windows.len(), 1);
        assert_eq!(loaded.windows[0].tabs, vec![tab("https://b.test/")]);
        assert_eq!(loaded.windows[0].active, 0);

        std::fs::write(&path, b"{").unwrap();
        assert_eq!(Session::load(&path), None);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
