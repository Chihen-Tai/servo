/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The Reader View button at the end of the address bar, left of the bookmark star, shown when
//! the page is probably readerable (Firefox's `reader-mode.svg`, accent-tinted in Reader View).

use egui::{Id, Rect, Sense, Ui, Vec2, pos2};

use crate::desktop::chrome::Palette;
use crate::desktop::icons::Icons;
use crate::window::ServoShellWindow;

/// Draws the button ending at `right`; returns the width it takes.
pub(crate) fn button(
    ui: &mut Ui,
    bar: Rect,
    right: f32,
    palette: &Palette,
    icons: &Icons,
    window: &ServoShellWindow,
    typing: bool,
) -> f32 {
    let Some(webview) = window.active_webview() else {
        return 0.0;
    };
    let Some(active) = crate::content::reader::button_state(&webview).filter(|_| !typing) else {
        return 0.0;
    };
    let slot = Rect::from_min_max(
        pos2(right - 30.0, bar.top() + 2.0),
        pos2(right - 2.0, bar.bottom() - 2.0),
    );
    let response = ui.interact(slot, Id::new("reader_mode_button"), Sense::click());
    if response.hovered() {
        ui.painter()
            .rect_filled(slot, 4, palette.text.gamma_multiply(0.11));
    }
    let tint = if active { palette.focus } else { palette.icon };
    egui::Image::from_texture(&icons.reader)
        .tint(tint)
        .paint_at(ui, Rect::from_center_size(slot.center(), Vec2::splat(16.0)));
    let label = if active {
        "Close Reader View"
    } else {
        "Toggle Reader View"
    };
    if response.on_hover_text(label).clicked() {
        crate::content::reader::toggle(&webview);
    }
    32.0
}
