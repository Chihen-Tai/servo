/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The downloads toolbar button and panel. Layout, the progress ring and the status lines follow
//! Firefox's `browser/themes/shared/downloads/` and `DownloadUtils` (MPL-2.0).

use std::f32::consts::TAU;
use std::time::Instant;

use egui::{
    Color32, FontId, Popup, PopupCloseBehavior, Rect, Sense, Shape, Stroke, StrokeKind,
    TextureHandle, Ui, Vec2, pos2, vec2,
};

use crate::desktop::chrome::{BUTTON_SLOT, Palette};
use crate::desktop::icons::Icons;
use crate::downloads::{Download, State};
use crate::running_app_state::RunningAppState;
use crate::window::ServoShellWindow;

const PANEL_WIDTH: f32 = 380.0;
const ROW_HEIGHT: f32 = 52.0;

/// Firefox shows the button once a download has started in this session.
pub(crate) fn button_visible(state: &RunningAppState) -> bool {
    state.downloads.started_this_session.get() || state.downloads.open_panel.get()
}

pub(crate) fn toolbar_button(
    ui: &mut Ui,
    state: &RunningAppState,
    window: &ServoShellWindow,
    palette: &Palette,
    icons: &Icons,
) {
    let downloads = &state.downloads;
    let height = ui.available_height().max(32.0);
    let (slot, response) = ui.allocate_exact_size(vec2(BUTTON_SLOT, height), Sense::click());
    let button = Rect::from_center_size(slot.center(), vec2(BUTTON_SLOT - 4.0, 32.0));
    let popup_id = Popup::default_response_id(&response);
    let open = Popup::is_id_open(ui.ctx(), popup_id);
    if open || response.hovered() {
        let amount = if open || response.is_pointer_button_down_on() {
            0.3
        } else {
            0.17
        };
        ui.painter()
            .rect_filled(button, 4, palette.text.gamma_multiply(amount));
    }

    let center = button.center();
    match progress(&downloads.list(), window.is_private()) {
        Some(fraction) => {
            // `progress-ring-20.svg` around a pie of `--icon-size-xsmall`.
            ui.painter()
                .circle_stroke(center, 8.25, Stroke::new(1.5_f32, palette.icon));
            pie(ui, center, 6.0, fraction, palette.focus);
        },
        None => {
            let tint = if downloads.attention.get() {
                palette.focus
            } else {
                palette.icon
            };
            egui::Image::from_texture(&icons.downloads)
                .tint(tint)
                .paint_at(ui, Rect::from_center_size(center, Vec2::splat(16.0)));
        },
    }
    let response = response.on_hover_text("Downloads");

    if downloads.open_panel.replace(false) {
        downloads.started_this_session.set(true);
        Popup::open_id(ui.ctx(), popup_id);
    }
    Popup::menu(&response)
        .width(PANEL_WIDTH)
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            downloads.attention.set(false);
            panel(ui, state, window, palette, icons);
        });
}

/// Overall progress of this window's active downloads, if any is running.
fn progress(list: &[Download], private: bool) -> Option<f32> {
    let (mut received, mut total, mut active) = (0, 0, false);
    for download in list.iter().filter(|download| download.private == private) {
        if let State::InProgress { received: done } = download.state {
            active = true;
            received += done;
            total += download.total.unwrap_or(0);
        }
    }
    active.then(|| {
        if total == 0 {
            0.25
        } else {
            (received as f32 / total as f32).clamp(0.0, 1.0)
        }
    })
}

fn pie(ui: &Ui, center: egui::Pos2, radius: f32, fraction: f32, color: Color32) {
    if fraction <= 0.0 {
        return;
    }
    let steps = (32.0 * fraction).ceil().max(2.0) as usize;
    let mut points = vec![center];
    for step in 0..=steps {
        // Clockwise from 12 o'clock, like the conic gradient.
        let angle = TAU * fraction * step as f32 / steps as f32 - TAU / 4.0;
        points.push(center + radius * vec2(angle.cos(), angle.sin()));
    }
    ui.painter()
        .add(Shape::convex_polygon(points, color, Stroke::NONE));
}

enum Action {
    Open(usize),
    Show(usize),
    Cancel(usize),
    Retry(usize),
    Remove(usize),
    Clear,
}

fn panel(
    ui: &mut Ui,
    state: &RunningAppState,
    window: &ServoShellWindow,
    palette: &Palette,
    icons: &Icons,
) {
    let private = window.is_private();
    let mut action = None;
    let list = state.downloads.list().clone();
    let shown: Vec<_> = list
        .iter()
        .enumerate()
        .filter(|(_, download)| download.private == private)
        .collect();
    if shown.is_empty() {
        ui.add_space(12.0);
        ui.label("No downloads for this session.");
        ui.add_space(12.0);
    }
    egui::ScrollArea::vertical()
        .max_height(ROW_HEIGHT * 8.0)
        .show(ui, |ui| {
            for (index, download) in shown {
                if let Some(chosen) = row(ui, index, download, palette, icons) {
                    action = Some(chosen);
                }
            }
        });
    ui.separator();
    if ui
        .add(
            egui::Button::new("Clear Downloads")
                .frame_when_inactive(false)
                .min_size(vec2(ui.available_width(), 28.0)),
        )
        .clicked()
    {
        action = Some(Action::Clear);
    }

    let downloads = &state.downloads;
    let path = |index: usize| list[index].path.clone();
    match action {
        Some(Action::Open(index)) => {
            crate::downloads::open(&path(index));
            ui.close();
        },
        Some(Action::Show(index)) => crate::downloads::show_in_folder(&path(index)),
        Some(Action::Cancel(index)) => downloads.cancel(index),
        Some(Action::Retry(index)) => {
            if let (Some(download), Some(webview), Ok(url)) = (
                downloads.remove(index),
                window.active_webview(),
                url::Url::parse(&list[index].url),
            ) {
                state
                    .servo()
                    .network_manager()
                    .download(webview.id(), url, download.private);
            }
        },
        Some(Action::Remove(index)) => {
            downloads.remove(index);
        },
        Some(Action::Clear) => downloads.clear(private),
        None => {},
    }
}

fn row(
    ui: &mut Ui,
    index: usize,
    download: &Download,
    palette: &Palette,
    icons: &Icons,
) -> Option<Action> {
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), ROW_HEIGHT), Sense::click());
    let finished = matches!(download.state, State::Finished { .. });
    let hovered = response.hovered();
    if hovered && finished {
        ui.painter()
            .rect_filled(rect, 4, palette.text.gamma_multiply(0.11));
    }
    let mut action = None;

    let icon_rect = Rect::from_min_size(
        pos2(rect.left() + 4.0, rect.center().y - 16.0),
        Vec2::splat(32.0),
    );
    egui::Image::from_texture(&icons.page)
        .tint(palette.icon)
        .paint_at(ui, icon_rect.shrink(4.0));

    // Action buttons, right to left.
    let mut right = rect.right() - 4.0;
    let mut button = |ui: &Ui, icon: &TextureHandle, label: &str, chosen: Action| {
        let button_rect = Rect::from_min_size(
            pos2(right - 32.0, rect.center().y - 16.0),
            Vec2::splat(32.0),
        );
        right -= 36.0;
        let response = ui
            .interact(button_rect, response.id.with(label), Sense::click())
            .on_hover_text(label);
        if response.hovered() {
            let amount = if response.is_pointer_button_down_on() {
                0.3
            } else {
                0.17
            };
            ui.painter()
                .rect_filled(button_rect, 4, palette.text.gamma_multiply(amount));
        }
        egui::Image::from_texture(icon).tint(palette.icon).paint_at(
            ui,
            Rect::from_center_size(button_rect.center(), Vec2::splat(16.0)),
        );
        if response.clicked() {
            action = Some(chosen);
        }
    };
    let show_icon = if cfg!(target_os = "macos") {
        &icons.search
    } else {
        &icons.folder
    };
    let show_label = if cfg!(target_os = "macos") {
        "Show in Finder"
    } else {
        "Show in Folder"
    };
    match download.state {
        State::InProgress { .. } => button(ui, &icons.close, "Cancel", Action::Cancel(index)),
        State::Finished { .. } => {
            button(ui, show_icon, show_label, Action::Show(index));
            button(
                ui,
                &icons.delete,
                "Remove From History",
                Action::Remove(index),
            );
        },
        State::Failed | State::Canceled => {
            button(ui, &icons.reload, "Retry", Action::Retry(index));
            button(
                ui,
                &icons.delete,
                "Remove From History",
                Action::Remove(index),
            );
        },
    }

    let text_left = icon_rect.right() + 8.0;
    let text_width = (right - text_left).max(0.0);
    let name_galley = ui.painter().layout(
        download.name(),
        FontId::proportional(13.0),
        palette.text,
        f32::INFINITY,
    );
    let text_rect = Rect::from_min_size(pos2(text_left, rect.top()), vec2(text_width, ROW_HEIGHT));
    let painter = ui.painter().with_clip_rect(text_rect);
    let top = rect.top() + 9.0;
    painter.galley(pos2(text_left, top), name_galley, palette.text);
    let mut details_top = top + 18.0;
    if let State::InProgress { received } = download.state {
        let bar = Rect::from_min_size(pos2(text_left, top + 19.0), vec2(text_width, 4.0));
        painter.rect_filled(bar, 2, palette.text.gamma_multiply(0.15));
        if let Some(total) = download.total.filter(|total| *total > 0) {
            let done = (received as f32 / total as f32).clamp(0.0, 1.0);
            painter.rect_filled(
                Rect::from_min_size(bar.min, vec2(bar.width() * done, 4.0)),
                2,
                palette.focus,
            );
        }
        details_top += 6.0;
    }
    let details = if hovered && finished && action.is_none() {
        "Open File".to_owned()
    } else {
        status(download, Instant::now())
    };
    painter.text(
        pos2(text_left, details_top),
        egui::Align2::LEFT_TOP,
        details,
        FontId::proportional(11.0),
        palette.dim_text,
    );

    let response = response.on_hover_text(download.path.to_string_lossy());
    if response.clicked() && finished && action.is_none() {
        action = Some(Action::Open(index));
    }
    if response.has_focus() {
        ui.painter().rect_stroke(
            rect,
            4,
            Stroke::new(2.0_f32, palette.focus),
            StrokeKind::Inside,
        );
    }
    action
}

/// The status line, as Firefox words it.
fn status(download: &Download, now: Instant) -> String {
    match download.state {
        State::InProgress { received } => {
            let Some(total) = download.total else {
                return size(received);
            };
            let transfer = transfer(received, total);
            let elapsed = download
                .started
                .map_or(0.0, |started| now.duration_since(started).as_secs_f64());
            if received == 0 || elapsed < 1.0 {
                return transfer;
            }
            let seconds_left = (total.saturating_sub(received)) as f64 * elapsed / received as f64;
            format!("{transfer} — {}", time_left(seconds_left))
        },
        State::Finished { size: bytes } => format!("Completed — {}", size(bytes)),
        State::Failed => "Failed".into(),
        State::Canceled => "Canceled".into(),
    }
}

const UNITS: [&str; 4] = ["bytes", "KB", "MB", "GB"];

/// `DownloadUtils.convertByteUnits`: one decimal below 100, none above, none for bytes.
fn convert(bytes: u64) -> (String, usize) {
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    (number(value, unit), unit)
}

fn number(value: f64, unit: usize) -> String {
    if unit == 0 || value >= 100.0 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}")
    }
}

fn size(bytes: u64) -> String {
    let (value, unit) = convert(bytes);
    format!("{value} {}", UNITS[unit])
}

/// "3.2 of 10.0 MB", or "512 KB of 10.0 MB" when the units differ.
fn transfer(received: u64, total: u64) -> String {
    let (total_value, total_unit) = convert(total);
    let (received_value, received_unit) = convert(received);
    if received_unit == total_unit {
        format!("{received_value} of {total_value} {}", UNITS[total_unit])
    } else {
        format!("{} of {total_value} {}", size(received), UNITS[total_unit])
    }
}

fn time_left(seconds: f64) -> String {
    let plural = |count: u64, unit: &str| {
        if count == 1 {
            format!("1 {unit} left")
        } else {
            format!("{count} {unit}s left")
        }
    };
    let seconds = seconds.ceil() as u64;
    if seconds < 60 {
        plural(seconds.max(1), "second")
    } else if seconds < 3600 {
        plural(seconds.div_ceil(60), "minute")
    } else {
        plural(seconds / 3600, "hour")
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use super::{size, status, time_left, transfer};
    use crate::downloads::{Download, State};

    #[test]
    fn status_lines() {
        assert_eq!(size(10 * 1024 * 1024), "10.0 MB");
        assert_eq!(size(500), "500 bytes");
        assert_eq!(size(150 * 1024), "150 KB");
        assert_eq!(transfer(3_355_443, 10_485_760), "3.2 of 10.0 MB");
        assert_eq!(transfer(512 * 1024, 10_485_760), "512 KB of 10.0 MB");
        assert_eq!(time_left(1.2), "2 seconds left");
        assert_eq!(time_left(0.4), "1 second left");
        assert_eq!(time_left(90.0), "2 minutes left");
        assert_eq!(time_left(7300.0), "2 hours left");

        let started = Instant::now();
        let mut download = Download {
            url: "https://example.com/a.zip".into(),
            path: PathBuf::from("/tmp/a.zip"),
            state: State::InProgress {
                received: 3_355_443,
            },
            total: Some(10_485_760),
            private: false,
            id: None,
            handle: None,
            started: Some(started),
        };
        let later = started + Duration::from_secs(1);
        assert_eq!(status(&download, later), "3.2 of 10.0 MB — 3 seconds left");
        download.state = State::Finished { size: 10_485_760 };
        assert_eq!(status(&download, later), "Completed — 10.0 MB");
        download.state = State::Failed;
        assert_eq!(status(&download, later), "Failed");
        download.state = State::Canceled;
        assert_eq!(status(&download, later), "Canceled");
    }
}
