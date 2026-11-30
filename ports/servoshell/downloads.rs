/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The downloads list. As in Firefox, downloads go straight to the download directory under a
//! unique name. The list of non-private downloads is kept in `downloads.json`; private ones are
//! listed only while a private window is open.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Instant;

use log::warn;
use serde::{Deserialize, Serialize};
use servo::{DownloadHandle, DownloadId, DownloadRequest, DownloadUpdate};

use crate::window::ServoShellWindow;

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub(crate) enum State {
    InProgress { received: u64 },
    Finished { size: u64 },
    Failed,
    Canceled,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Download {
    pub url: String,
    pub path: PathBuf,
    pub state: State,
    pub total: Option<u64>,
    #[serde(skip)]
    pub private: bool,
    #[serde(skip)]
    pub id: Option<DownloadId>,
    #[serde(skip)]
    pub handle: Option<DownloadHandle>,
    #[serde(skip)]
    pub started: Option<Instant>,
}

impl Download {
    pub(crate) fn name(&self) -> String {
        self.path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

pub(crate) struct Downloads {
    /// Newest first.
    list: RefCell<Vec<Download>>,
    directory: PathBuf,
    file: Option<PathBuf>,
    /// The list changed since the windows were last asked to redraw.
    changed: Cell<bool>,
    /// A download finished since the panel was last opened: the toolbar button is highlighted.
    pub attention: Cell<bool>,
    /// The panel should open in the focused window, from the keyboard shortcut.
    pub open_panel: Cell<bool>,
    /// Firefox shows the toolbar button once a download started in this session.
    pub started_this_session: Cell<bool>,
}

impl Downloads {
    pub(crate) fn new(directory: PathBuf, file: Option<PathBuf>) -> Rc<Self> {
        let mut list: Vec<Download> = file
            .as_ref()
            .and_then(|file| std::fs::read(file).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        for download in &mut list {
            if matches!(download.state, State::InProgress { .. }) {
                download.state = State::Failed;
            }
        }
        Rc::new(Self {
            list: RefCell::new(list),
            directory,
            file,
            changed: Cell::new(false),
            attention: Cell::new(false),
            open_panel: Cell::new(false),
            started_this_session: Cell::new(false),
        })
    }

    pub(crate) fn list(&self) -> std::cell::Ref<'_, Vec<Download>> {
        self.list.borrow()
    }

    /// Save to a unique name in the download directory, like `report(1).pdf`.
    pub(crate) fn accept(&self, request: DownloadRequest, private: bool) {
        if let Err(error) = std::fs::create_dir_all(&self.directory) {
            warn!("Cannot create {:?}: {error}", self.directory);
        }
        let path = {
            let list = self.list.borrow();
            unique_path(&self.directory, request.suggested_filename(), |path| {
                path.exists() ||
                    part_path(path).exists() ||
                    list.iter().any(|download| {
                        download.path == path && matches!(download.state, State::InProgress { .. })
                    })
            })
        };
        let url = request.url().to_string();
        let total = request.expected_size();
        let id = request.id();
        let handle = request.accept(path.clone());
        self.list.borrow_mut().insert(
            0,
            Download {
                url,
                path,
                state: State::InProgress { received: 0 },
                total,
                private,
                id: Some(id),
                handle: Some(handle),
                started: Some(Instant::now()),
            },
        );
        self.started_this_session.set(true);
        self.changed.set(true);
    }

    pub(crate) fn update(&self, id: DownloadId, update: DownloadUpdate) {
        let mut list = self.list.borrow_mut();
        let Some(download) = list.iter_mut().find(|download| download.id == Some(id)) else {
            return;
        };
        let finished = !matches!(update, DownloadUpdate::Progress { .. });
        download.state = match update {
            DownloadUpdate::Progress { received, total } => {
                download.total = total.or(download.total);
                State::InProgress { received }
            },
            DownloadUpdate::Finished { size } => {
                self.attention.set(true);
                State::Finished { size }
            },
            DownloadUpdate::Failed(error) => {
                warn!("Download of {} failed: {error}", download.url);
                State::Failed
            },
            DownloadUpdate::Canceled => State::Canceled,
        };
        if finished {
            download.handle = None;
        }
        drop(list);
        if finished {
            self.save();
        }
        self.changed.set(true);
    }

    pub(crate) fn cancel(&self, index: usize) {
        if let Some(handle) = self.list.borrow().get(index).and_then(|d| d.handle.clone()) {
            handle.cancel();
        }
    }

    /// Take a download off the list (the file stays), returning it so that it can be retried.
    pub(crate) fn remove(&self, index: usize) -> Option<Download> {
        let removed = {
            let mut list = self.list.borrow_mut();
            (index < list.len()).then(|| list.remove(index))
        };
        if removed.is_some() {
            self.save();
            self.changed.set(true);
        }
        removed
    }

    /// Remove finished, failed and canceled downloads of this kind of window.
    pub(crate) fn clear(&self, private: bool) {
        self.list.borrow_mut().retain(|download| {
            download.private != private || matches!(download.state, State::InProgress { .. })
        });
        self.save();
        self.changed.set(true);
    }

    fn save(&self) {
        let Some(file) = &self.file else {
            return;
        };
        let list: Vec<_> = self
            .list
            .borrow()
            .iter()
            .filter(|download| !download.private)
            .cloned()
            .collect();
        let temporary = file.with_extension("json.tmp");
        let result = serde_json::to_vec(&list)
            .map_err(std::io::Error::from)
            .and_then(|bytes| std::fs::write(&temporary, bytes))
            .and_then(|_| std::fs::rename(&temporary, file));
        if let Err(error) = result {
            warn!("Could not save the downloads list to {file:?}: {error}");
        }
    }

    /// Called after Servo delivered its messages: redraw windows if the list changed, and
    /// forget private downloads once no private window is open.
    pub(crate) fn after_spin(&self, windows: &[Rc<ServoShellWindow>]) {
        if !windows.iter().any(|window| window.is_private()) &&
            self.list.borrow().iter().any(|download| download.private)
        {
            self.list.borrow_mut().retain(|download| !download.private);
            self.changed.set(true);
        }
        if self.changed.replace(false) {
            for window in windows {
                window.set_needs_update();
            }
        }
    }
}

fn part_path(path: &Path) -> PathBuf {
    let mut part = path.as_os_str().to_owned();
    part.push(".part");
    PathBuf::from(part)
}

/// `directory/name`, or `name(1).ext`, `name(2).ext`... if `taken`.
fn unique_path(directory: &Path, name: &str, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let candidate = directory.join(name);
    if !taken(&candidate) {
        return candidate;
    }
    let (stem, extension) = match name.rfind('.') {
        Some(dot) if dot > 0 => name.split_at(dot),
        _ => (name, ""),
    };
    (1..)
        .map(|number| directory.join(format!("{stem}({number}){extension}")))
        .find(|candidate| !taken(candidate))
        .expect("some name is free")
}

/// Open a downloaded file with its default application.
pub(crate) fn open(path: &Path) {
    let command = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    spawn(command, &[path.as_os_str()]);
}

/// Show a downloaded file in Finder, or its folder in the file manager.
pub(crate) fn show_in_folder(path: &Path) {
    if cfg!(target_os = "macos") {
        spawn("open", &["-R".as_ref(), path.as_os_str()]);
    } else if cfg!(windows) {
        #[cfg(windows)]
        {
            // Explorer parses `/select,"path"` itself, so it must not be quoted as a whole.
            use std::os::windows::process::CommandExt;
            let mut command = std::process::Command::new("explorer");
            command.raw_arg(format!("/select,\"{}\"", path.display()));
            wait_in_background(command);
        }
    } else if let Some(folder) = path.parent() {
        spawn("xdg-open", &[folder.as_os_str()]);
    }
}

fn spawn(command: &str, arguments: &[&std::ffi::OsStr]) {
    let mut command = std::process::Command::new(command);
    command.args(arguments);
    wait_in_background(command);
}

fn wait_in_background(mut command: std::process::Command) {
    // Wait on a thread, so the child does not linger as a zombie.
    std::thread::spawn(move || {
        if let Err(error) = command.status() {
            warn!("Could not run {command:?}: {error}");
        }
    });
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::unique_path;

    #[test]
    fn unique_names() {
        let taken = ["/d/file.zip", "/d/file(1).zip", "/d/README", "/d/.bashrc"].map(PathBuf::from);
        let is_taken = |path: &Path| taken.iter().any(|taken| taken == path);
        let dir = Path::new("/d");
        assert_eq!(
            unique_path(dir, "new.zip", is_taken),
            Path::new("/d/new.zip")
        );
        assert_eq!(
            unique_path(dir, "file.zip", is_taken),
            Path::new("/d/file(2).zip")
        );
        assert_eq!(
            unique_path(dir, "README", is_taken),
            Path::new("/d/README(1)")
        );
        assert_eq!(
            unique_path(dir, ".bashrc", is_taken),
            Path::new("/d/.bashrc(1)")
        );
    }
}
