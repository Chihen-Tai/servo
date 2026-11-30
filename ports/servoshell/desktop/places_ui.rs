/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The history and bookmarks UI: the address bar's suggestion list with inline autofill, the
//! bookmark star, and the Bookmarks and History app menu entries. Looks follow Firefox's urlbar
//! view (`browser/themes/shared/urlbar/view-proton.css`, `urlbarview.tokens.css`, MPL-2.0).

use std::collections::HashMap;

use egui::text::{CCursor, CCursorRange};
use egui::text_edit::TextEditState;
use egui::{
    Align2, Button, Color32, FontId, Id, Key, Modifiers, Order, Rect, Sense, Shadow, TextureHandle,
    Ui, Vec2, pos2, vec2,
};
use url::Url;

use crate::desktop::chrome::Palette;
use crate::desktop::icons::Icons;
use crate::places::{self, Suggestion};
use crate::running_app_state::{RunningAppState, UserInterfaceCommand};
use crate::window::ServoShellWindow;

const ROW_HEIGHT: f32 = 32.0; // --urlbarview-row-min-height: var(--size-item-large)
const FONT_SIZE: f32 = 13.0;

/// The suggestion list's state, kept in egui's memory under the address bar's id.
#[derive(Clone, Default)]
struct View {
    open: bool,
    /// The highlighted row; row 0 is the search (or autofilled "Visit") row.
    selected: usize,
    /// The text as typed, without the autofilled completion.
    typed: String,
    /// Whether the last edit added text at the end, which is when Firefox autofills.
    may_autofill: bool,
    icons: HashMap<String, TextureHandle>,
}

fn load(ui: &Ui, id: Id) -> View {
    ui.data(|data| data.get_temp::<View>(id.with("view")))
        .unwrap_or_default()
}

fn store(ui: &Ui, id: Id, view: View) {
    ui.data_mut(|data| data.insert_temp(id.with("view"), view));
}

/// Take the keys the list handles before the address bar's text field sees them.
pub(crate) fn before_field(ui: &mut Ui, id: Id, location: &mut String) {
    let mut view = load(ui, id);
    if !view.open || !ui.memory(|memory| memory.has_focus(id)) {
        return;
    }
    let rows = 1 + places::get().map_or(0, |places| {
        places
            .snapshot()
            .suggestions
            .as_ref()
            .map_or(0, |found| found.rows.len())
    });
    let (down, up, escape) = ui.input_mut(|input| {
        (
            input.consume_key(Modifiers::NONE, Key::ArrowDown),
            input.consume_key(Modifiers::NONE, Key::ArrowUp),
            input.consume_key(Modifiers::NONE, Key::Escape),
        )
    });
    if escape {
        // Firefox: the first Escape closes the list and restores the typed text, the second
        // reverts to the page's address.
        view.open = false;
        *location = view.typed.clone();
    } else if down || up {
        view.selected = if down {
            (view.selected + 1) % rows
        } else {
            (view.selected + rows - 1) % rows
        };
        // Like Firefox, the field shows the highlighted row's address, so Enter opens it.
        *location = match view.selected {
            0 => view.typed.clone(),
            row => places::get()
                .and_then(|places| {
                    let snapshot = places.snapshot();
                    Some(
                        snapshot
                            .suggestions
                            .as_ref()?
                            .rows
                            .get(row - 1)?
                            .url
                            .clone(),
                    )
                })
                .unwrap_or_else(|| view.typed.clone()),
        };
        set_cursor(ui, id, location.chars().count(), location.chars().count());
    }
    store(ui, id, view);
}

fn set_cursor(ui: &Ui, id: Id, start: usize, end: usize) {
    if let Some(mut state) = TextEditState::load(ui.ctx(), id) {
        state.cursor.set_char_range(Some(CCursorRange::two(
            CCursor::new(start),
            CCursor::new(end),
        )));
        state.store(ui.ctx(), id);
    }
}

/// Send queries as the user types, autofill the typed host, and draw the list under `bar`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn after_field(
    ui: &mut Ui,
    field: &egui::Response,
    id: Id,
    bar: Rect,
    location: &mut String,
    palette: &Palette,
    icons: &Icons,
    window: &ServoShellWindow,
    state: &RunningAppState,
) {
    let Some(places) = places::get() else {
        return;
    };
    let mut view = load(ui, id);
    if field.changed() {
        view.may_autofill = location.len() > view.typed.len() && location.starts_with(&view.typed);
        view.typed = location.clone();
        view.selected = 0;
        view.open = !location.trim().is_empty();
        if view.open {
            places.query(location.clone());
        }
    }
    let focused = field.has_focus();
    if !focused && !field.lost_focus() {
        view.open = false;
    }

    let snapshot = places.snapshot();
    let found = snapshot
        .suggestions
        .as_ref()
        .filter(|found| found.query.trim() == view.typed.trim());

    // Inline autofill: "wik" becomes "wik|ipedia.org/" with the completion selected.
    let mut autofilled = None;
    if let Some(completion) = found.and_then(|found| found.autofill.as_deref()) &&
        view.open &&
        view.selected == 0 &&
        let Some(full) = inline_completion(&view.typed, completion)
    {
        if view.may_autofill && *location == view.typed && full != view.typed {
            *location = full.clone();
            set_cursor(ui, id, view.typed.chars().count(), full.chars().count());
            ui.ctx().request_repaint();
        }
        if *location == full {
            autofilled = Some(full);
        }
    }

    if view.open && (focused || field.lost_focus()) {
        let rows: Vec<&Suggestion> = found
            .map(|found| found.rows.iter().collect())
            .or_else(|| {
                snapshot
                    .suggestions
                    .as_ref()
                    .map(|found| found.rows.iter().collect())
            })
            .unwrap_or_default();
        let chosen = show_list(
            ui,
            id,
            bar,
            &view,
            &rows,
            autofilled.as_deref(),
            palette,
            icons,
            state,
        );
        if let Some(url) = chosen {
            *location = url.clone();
            window.queue_user_interface_command(UserInterfaceCommand::Go(url));
            ui.memory_mut(|memory| memory.surrender_focus(id));
            view.open = false;
        }
    }
    drop(snapshot);
    if field.lost_focus() {
        view.open = false;
    }
    store(ui, id, view);
}

/// The typed text followed by the rest of the completion, keeping the case the user typed:
/// `Wik` and `wikipedia.org/` give `Wikipedia.org/`.
fn inline_completion(typed: &str, completion: &str) -> Option<String> {
    let rest = completion.get(typed.len()..)?;
    let prefix = completion.get(..typed.len())?;
    prefix
        .eq_ignore_ascii_case(typed)
        .then(|| format!("{typed}{rest}"))
}

fn search_engine_name(searchpage: &str) -> String {
    let host = Url::parse(searchpage)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_default();
    if host.contains("duckduckgo") {
        "DuckDuckGo".into()
    } else if host.contains("google") {
        "Google".into()
    } else {
        host.strip_prefix("www.").unwrap_or(&host).to_owned()
    }
}

/// Draw the list and return the address of the row the user clicked.
#[allow(clippy::too_many_arguments)]
fn show_list(
    ui: &Ui,
    id: Id,
    bar: Rect,
    view: &View,
    rows: &[&Suggestion],
    autofilled: Option<&str>,
    palette: &Palette,
    icons: &Icons,
    state: &RunningAppState,
) -> Option<String> {
    let dark = palette.text.r() > 128;
    let rgb = |r, g, b| Color32::from_rgb(r, g, b);
    let selected_fill = if dark {
        rgb(43, 42, 51)
    } else {
        rgb(224, 224, 230)
    };
    let hover_fill = if dark {
        palette.text.gamma_multiply(0.11)
    } else {
        rgb(240, 240, 244)
    };
    let action_color = if dark {
        rgb(191, 191, 201)
    } else {
        rgb(91, 91, 102)
    };
    let secondary = palette.text.gamma_multiply(0.73);
    let font = FontId::proportional(FONT_SIZE);
    let mut icon_textures = view.icons.clone();
    let mut chosen = None;

    egui::Area::new(id.with("list"))
        .order(Order::Foreground)
        .pivot(Align2::LEFT_TOP)
        .fixed_pos(pos2(bar.left(), bar.bottom() + 4.0))
        .show(ui.ctx(), |ui| {
            egui::Frame::NONE
                .fill(palette.field_focus)
                .corner_radius(8)
                .stroke(egui::Stroke::new(
                    1.0_f32,
                    palette.separator.gamma_multiply(0.5),
                ))
                .shadow(Shadow {
                    offset: [0, 2],
                    blur: 14,
                    spread: 0,
                    color: Color32::from_black_alpha(40),
                })
                .inner_margin(egui::Margin::same(4))
                .show(ui, |ui| {
                    ui.set_width(bar.width() - 8.0);
                    ui.spacing_mut().item_spacing = Vec2::ZERO;
                    let typed = view.typed.trim();
                    let row = |ui: &mut Ui,
                               index: usize,
                               icon: Option<&TextureHandle>,
                               tint,
                               title: &str,
                               detail: &str,
                               detail_color,
                               star| {
                        let (rect, response) = ui.allocate_exact_size(
                            vec2(ui.available_width(), ROW_HEIGHT),
                            Sense::click(),
                        );
                        let fill = if view.selected == index {
                            selected_fill
                        } else if response.hovered() {
                            hover_fill
                        } else {
                            Color32::TRANSPARENT
                        };
                        ui.painter().rect_filled(rect, 6, fill);
                        let icon_rect = Rect::from_center_size(
                            pos2(rect.left() + 16.0, rect.center().y),
                            Vec2::splat(16.0),
                        );
                        match icon {
                            Some(texture) => egui::Image::from_texture(texture)
                                .tint(tint)
                                .paint_at(ui, icon_rect),
                            None => egui::Image::from_texture(&icons.globe)
                                .tint(palette.icon)
                                .paint_at(ui, icon_rect),
                        }
                        if star {
                            egui::Image::from_texture(&icons.bookmark)
                                .tint(palette.focus)
                                .paint_at(
                                    ui,
                                    Rect::from_center_size(
                                        icon_rect.right_bottom(),
                                        Vec2::splat(10.0),
                                    ),
                                );
                        }
                        let text_left = icon_rect.right() + 12.0;
                        let clip = Rect::from_min_max(
                            pos2(text_left, rect.top()),
                            pos2(rect.right() - 8.0, rect.bottom()),
                        );
                        let painter = ui.painter().with_clip_rect(clip);
                        let title =
                            painter.layout_no_wrap(title.to_owned(), font.clone(), palette.text);
                        let title_width = title.size().x.min(clip.width() * 0.7);
                        let y = rect.center().y - title.size().y / 2.0;
                        painter
                            .with_clip_rect(Rect::from_min_max(
                                clip.min,
                                pos2(text_left + title_width, clip.bottom()),
                            ))
                            .galley(pos2(text_left, y), title, palette.text);
                        if !detail.is_empty() {
                            let detail = painter.layout_no_wrap(
                                format!("  \u{2014}  {detail}"),
                                font.clone(),
                                detail_color,
                            );
                            painter.galley(pos2(text_left + title_width, y), detail, detail_color);
                        }
                        response
                    };

                    let first = match autofilled {
                        Some(completed) => row(
                            ui,
                            0,
                            None,
                            palette.icon,
                            completed,
                            "Visit",
                            action_color,
                            false,
                        ),
                        None => {
                            let engine =
                                search_engine_name(&state.servoshell_preferences.searchpage);
                            row(
                                ui,
                                0,
                                Some(&icons.search),
                                palette.icon,
                                typed,
                                &format!("Search with {engine}"),
                                action_color,
                                false,
                            )
                        },
                    };
                    if first.clicked() {
                        chosen = Some(match autofilled {
                            Some(completed) => completed.to_owned(),
                            None => state.servoshell_preferences.searchpage.replace(
                                "%s",
                                &url::form_urlencoded::byte_serialize(typed.as_bytes())
                                    .collect::<String>(),
                            ),
                        });
                    }
                    for (index, suggestion) in rows.iter().enumerate() {
                        let texture = suggestion.icon.as_ref().map(|icon| {
                            icon_textures
                                .entry(suggestion.host.clone())
                                .or_insert_with(|| {
                                    let image = egui::ColorImage::from_rgba_unmultiplied(
                                        [icon.width as usize, icon.height as usize],
                                        &icon.rgba,
                                    );
                                    ui.ctx().load_texture(
                                        format!("place-icon-{}", suggestion.host),
                                        image,
                                        egui::TextureOptions::LINEAR,
                                    )
                                })
                                .clone()
                        });
                        let title = if suggestion.title.is_empty() {
                            &suggestion.url
                        } else {
                            &suggestion.title
                        };
                        let response = row(
                            ui,
                            index + 1,
                            texture.as_ref(),
                            Color32::WHITE,
                            title,
                            &display_url(&suggestion.url),
                            secondary,
                            suggestion.bookmarked,
                        );
                        if response.clicked() {
                            chosen = Some(suggestion.url.clone());
                        }
                    }
                });
        });

    if icon_textures.len() != view.icons.len() {
        let mut updated = view.clone();
        updated.icons = icon_textures;
        store(ui, id, updated);
    }
    chosen
}

/// Addresses as Firefox shows them in the list: without `https://`, `www.` and a bare `/`.
fn display_url(url: &str) -> String {
    let url = url.strip_prefix("https://").unwrap_or(url);
    let url = url.strip_prefix("www.").unwrap_or(url);
    url.strip_suffix('/').unwrap_or(url).to_owned()
}

/// The bookmark star at the end of the address bar. Returns the width it takes.
pub(crate) fn star(
    ui: &mut Ui,
    bar: Rect,
    palette: &Palette,
    icons: &Icons,
    window: &ServoShellWindow,
    typing: bool,
) -> f32 {
    let Some(places) = places::get() else {
        return 0.0;
    };
    let Some(url) = window.active_webview().and_then(|webview| webview.url()) else {
        return 0.0;
    };
    if typing || !places::recordable(&url) {
        return 0.0;
    }
    let starred = places.is_bookmarked(url.as_str());
    let slot = Rect::from_min_max(
        pos2(bar.right() - 30.0, bar.top() + 2.0),
        pos2(bar.right() - 2.0, bar.bottom() - 2.0),
    );
    let response = ui.interact(slot, Id::new("bookmark_star"), Sense::click());
    if response.hovered() {
        ui.painter()
            .rect_filled(slot, 4, palette.text.gamma_multiply(0.11));
    }
    let (icon, tint) = if starred {
        (&icons.bookmark, palette.focus)
    } else {
        (&icons.bookmark_hollow, palette.icon)
    };
    egui::Image::from_texture(icon)
        .tint(tint)
        .paint_at(ui, Rect::from_center_size(slot.center(), Vec2::splat(16.0)));
    let shortcut = if cfg!(target_os = "macos") {
        "⌘D"
    } else {
        "Ctrl+D"
    };
    let label = if starred {
        format!("Remove bookmark ({shortcut})")
    } else {
        format!("Bookmark this page ({shortcut})")
    };
    if response.on_hover_text(label).clicked() {
        toggle_bookmark(window);
    }
    32.0
}

/// Bookmark the active page, or remove its bookmark (the star and ⌘D).
pub(crate) fn toggle_bookmark(window: &ServoShellWindow) {
    if let Some(places) = places::get() &&
        let Some(webview) = window.active_webview() &&
        let Some(url) = webview.url().filter(places::recordable)
    {
        places.toggle_bookmark(&url, webview.page_title());
    }
}

fn menu_item(ui: &mut Ui, label: &str, shortcut: &str) -> bool {
    let clicked = ui
        .add(
            Button::new(label)
                .shortcut_text(shortcut)
                .frame_when_inactive(false)
                .min_size(vec2(ui.available_width().max(260.0), 28.0)),
        )
        .clicked();
    if clicked {
        ui.close();
    }
    clicked
}

pub(crate) fn truncate(text: &str) -> String {
    match text.char_indices().nth(60) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

/// The app menu's Bookmarks and History submenus.
pub(crate) fn app_menu_items(ui: &mut Ui, window: &ServoShellWindow) {
    let Some(places) = places::get() else {
        return;
    };
    let (bookmarks, history) = {
        let snapshot = places.snapshot();
        (
            snapshot.recent_bookmarks.clone(),
            snapshot.recent_history.clone(),
        )
    };
    let open =
        |url: &str| window.queue_user_interface_command(UserInterfaceCommand::Go(url.to_owned()));
    let mac = cfg!(target_os = "macos");

    ui.menu_button("Bookmarks", |ui| {
        if menu_item(
            ui,
            "Bookmark current tab",
            if mac { "⌘D" } else { "Ctrl+D" },
        ) {
            toggle_bookmark(window);
        }
        if menu_item(ui, "Import browser data…", "") {
            let url = Url::parse("servo:import").expect("valid URL");
            window.queue_user_interface_command(UserInterfaceCommand::NewTabWithUrl(url));
        }
        ui.separator();
        ui.label(egui::RichText::new("Recent bookmarks").weak());
        if bookmarks.is_empty() {
            ui.label(egui::RichText::new("(Empty)").weak());
        }
        for entry in &bookmarks {
            if menu_item(ui, &truncate(&entry.title), "") {
                open(&entry.url);
            }
        }
    });
    ui.menu_button("History", |ui| {
        ui.menu_button("Clear recent history…", |ui| {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| duration.as_micros() as i64);
            if menu_item(ui, "Last hour", "") {
                window.queue_user_interface_command(UserInterfaceCommand::ClearRecentHistory(now - 3_600_000_000));
            }
            if menu_item(ui, "Today", "") {
                window.queue_user_interface_command(UserInterfaceCommand::ClearRecentHistory(local_midnight().unwrap_or(now - 86_400_000_000)));
            }
            if menu_item(ui, "Everything", "") {
                window.queue_user_interface_command(UserInterfaceCommand::ClearRecentHistory(0));
            }
        });
        ui.separator();
        ui.label(egui::RichText::new("Recent history").weak());
        if history.is_empty() {
            ui.label(egui::RichText::new("(Empty)").weak());
        }
        for entry in &history {
            if menu_item(ui, &truncate(&entry.title), "") {
                open(&entry.url);
            }
        }
    });
}

/// The start of today in local time, in microseconds since the epoch.
#[cfg(unix)]
pub(crate) fn local_midnight() -> Option<i64> {
    // SAFETY: `localtime_r` and `mktime` only read and write the `tm` passed to them.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm).as_ref()?;
        tm.tm_hour = 0;
        tm.tm_min = 0;
        tm.tm_sec = 0;
        Some(libc::mktime(&mut tm) as i64 * 1_000_000)
    }
}

/// The start of today in local time, in microseconds since the epoch (an hour off on the day
/// daylight saving time changes).
#[cfg(windows)]
pub(crate) fn local_midnight() -> Option<i64> {
    // SAFETY: `localtime_s` only reads `now` and writes the `tm` passed to it.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_s(&mut tm, &now) != 0 {
            return None;
        }
        let since_midnight = tm.tm_hour as i64 * 3600 + tm.tm_min as i64 * 60 + tm.tm_sec as i64;
        Some((now as i64 - since_midnight) * 1_000_000)
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn local_midnight() -> Option<i64> {
    None
}

#[cfg(test)]
mod tests {
    use super::{display_url, inline_completion, search_engine_name};

    #[test]
    fn labels() {
        assert_eq!(
            search_engine_name("https://duckduckgo.com/html/?q=%s"),
            "DuckDuckGo"
        );
        assert_eq!(
            search_engine_name("https://www.example.org/?q=%s"),
            "example.org"
        );
        assert_eq!(display_url("https://www.wikipedia.org/"), "wikipedia.org");
        assert_eq!(display_url("http://a.org/b"), "http://a.org/b");
        assert_eq!(
            inline_completion("Wik", "wikipedia.org/").as_deref(),
            Some("Wikipedia.org/")
        );
        assert_eq!(
            inline_completion("wikipedia.org/", "wikipedia.org/").as_deref(),
            Some("wikipedia.org/")
        );
        assert_eq!(inline_completion("wiki x", "wikipedia.org/"), None);
        assert_eq!(inline_completion("ü", "üb.de/").as_deref(), Some("üb.de/"));
    }
}
