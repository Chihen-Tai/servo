/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The find bar, docked at the bottom of the content area. Layout and colors follow Firefox's
//! `toolkit/content/widgets/findbar.js` and `toolkit/themes/shared/findbar.css` (MPL-2.0).

use std::collections::HashMap;

use egui::text::{CCursor, CCursorRange};
use egui::text_edit::TextEditState;
use egui::{
    Align, Color32, Id, Key, Panel, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2, vec2,
};
use servo::{FindOptions, FindResult, WebView, WebViewId};

use crate::desktop::chrome::{FONT_SIZE, Palette, blend, paint_icon};
use crate::desktop::icons::Icons;

/// `--findbar-border-top-width` + `--findbar-container-height` (28px without Nova) +
/// 2 × `--findbar-padding-block`.
const FINDBAR_HEIGHT: f32 = 41.0;
const FIELD_WIDTH: f32 = 18.0 * FONT_SIZE;
const NOT_FOUND: Color32 = Color32::from_rgba_premultiplied(68, 12, 24, 77); // rgba(226, 40, 80, 0.3)
const OPEN_REQUEST: &str = "findbar-open-request";

#[derive(Default)]
struct TabFind {
    open: bool,
    query: String,
    /// The last reported result: `None` before any search, `Some(None)` when nothing matched.
    result: Option<Option<FindResult>>,
    focus: bool,
}

/// The per-tab find bars of a window. The Highlight All, Match Case and Whole Words toggles are
/// shared by all tabs.
#[derive(Default)]
pub(crate) struct FindBars {
    tabs: HashMap<WebViewId, TabFind>,
    options: FindOptions,
}

/// Ask the find bar of the active tab to open; for UI that only has an egui context.
pub(crate) fn request_open(ctx: &egui::Context) {
    ctx.data_mut(|data| data.insert_temp(Id::new(OPEN_REQUEST), true));
}

impl FindBars {
    /// Open the find bar and focus its field with the query selected (⌘F).
    pub(crate) fn open(&mut self, webview_id: WebViewId) {
        let tab = self.tabs.entry(webview_id).or_default();
        tab.open = true;
        tab.focus = true;
    }

    /// Go to the next or previous match of the current query (⌘G / ⇧⌘G, Enter / ⇧Enter).
    pub(crate) fn find_again(&mut self, webview: &WebView, backwards: bool) {
        let tab = self.tabs.entry(webview.id()).or_default();
        if !tab.open {
            tab.open = true;
            tab.focus = true;
        }
        if !tab.query.is_empty() {
            webview.find(
                &tab.query,
                FindOptions {
                    backwards,
                    ..self.options
                },
            );
        }
    }

    pub(crate) fn set_result(&mut self, webview_id: WebViewId, result: Option<FindResult>) {
        if let Some(tab) = self.tabs.get_mut(&webview_id) {
            tab.result = Some(result);
        }
    }

    /// Draw the find bar of `webview` if it is open. Returns `true` when it was closed, so that
    /// focus can return to the page.
    pub(crate) fn show(
        &mut self,
        ui: &mut Ui,
        webview: &WebView,
        live: impl Fn(WebViewId) -> bool,
        palette: &Palette,
        icons: &Icons,
    ) -> bool {
        self.tabs.retain(|id, _| live(*id));
        if ui
            .ctx()
            .data_mut(|data| data.remove_temp::<bool>(Id::new(OPEN_REQUEST)))
            .is_some()
        {
            self.open(webview.id());
        }
        if !self.tabs.get(&webview.id()).is_some_and(|tab| tab.open) {
            return false;
        }

        let mut closed = false;
        Panel::bottom("findbar")
            .frame(egui::Frame::NONE.fill(palette.toolbar))
            .exact_size(FINDBAR_HEIGHT)
            .show_separator_line(false)
            .show_inside(ui, |ui| {
                let rect = ui.max_rect();
                ui.painter().hline(
                    rect.x_range(),
                    rect.top() + 0.5,
                    Stroke::new(1.0_f32, palette.separator),
                );
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    if cfg!(target_os = "macos") {
                        closed |= close_button(ui, palette, icons);
                    }
                    ui.add_space(8.0);
                    closed |= self.contents(ui, webview, palette, icons);
                    if !cfg!(target_os = "macos") {
                        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                            closed |= close_button(ui, palette, icons);
                        });
                    }
                });
            });
        if closed {
            if let Some(tab) = self.tabs.get_mut(&webview.id()) {
                tab.open = false;
                tab.result = None;
            }
            webview.find_clear();
        }
        closed
    }

    fn contents(
        &mut self,
        ui: &mut Ui,
        webview: &WebView,
        palette: &Palette,
        icons: &Icons,
    ) -> bool {
        let tab = self.tabs.get_mut(&webview.id()).expect("checked by caller");
        let id = Id::new("findbar-textbox");
        let not_found = !tab.query.is_empty() && tab.result == Some(None);

        let (field_rect, _) = ui.allocate_exact_size(vec2(FIELD_WIDTH, 24.0), Sense::hover());
        let focused = ui.memory(|memory| memory.has_focus(id));
        let fill = if not_found {
            blend(palette.field_focus, NOT_FOUND)
        } else {
            palette.field_focus
        };
        let stroke = if focused {
            Stroke::new(2.0_f32, palette.focus)
        } else {
            Stroke::new(1.0_f32, palette.dim_text.gamma_multiply(0.6))
        };
        ui.painter()
            .rect(field_rect, 4, fill, stroke, StrokeKind::Inside);
        let field = ui.put(
            field_rect.shrink2(vec2(6.0, 2.0)),
            egui::TextEdit::singleline(&mut tab.query)
                .id(id)
                .frame(egui::Frame::NONE)
                .margin(Vec2::ZERO)
                .vertical_align(Align::Center)
                .desired_width(f32::INFINITY)
                .return_key(None)
                .hint_text("Find in page"),
        );
        if std::mem::take(&mut tab.focus) {
            field.request_focus();
            if let Some(mut state) = TextEditState::load(ui.ctx(), id) {
                state.cursor.set_char_range(Some(CCursorRange::two(
                    CCursor::new(0),
                    CCursor::new(tab.query.chars().count()),
                )));
                state.store(ui.ctx(), id);
            }
        }

        let mut backwards = None;
        if field.changed() {
            if tab.query.is_empty() {
                tab.result = None;
                webview.find_clear();
            } else {
                backwards = Some(false);
            }
        }
        let (enter, shift, escape, f3) = ui.input(|input| {
            (
                input.key_pressed(Key::Enter),
                input.modifiers.shift,
                input.key_pressed(Key::Escape),
                input.key_pressed(Key::F3),
            )
        });
        if field.has_focus() && (enter || f3) {
            backwards = Some(shift);
        }
        if (field.has_focus() || field.lost_focus()) && escape {
            return true;
        }

        ui.add_space(8.0);
        let enabled = !tab.query.is_empty();
        if arrow_button(
            ui,
            palette,
            &icons.find_previous,
            enabled,
            "Find the previous occurrence of the phrase",
        ) {
            backwards = Some(true);
        }
        if arrow_button(
            ui,
            palette,
            &icons.find_next,
            enabled,
            "Find the next occurrence of the phrase",
        ) {
            backwards = Some(false);
        }
        ui.add_space(8.0);

        let mut options = self.options;
        for (value, label) in [
            (&mut options.highlight_all, "Highlight All"),
            (&mut options.case_sensitive, "Match Case"),
            (&mut options.whole_word, "Whole Words"),
        ] {
            ui.add_space(8.0);
            ui.checkbox(value, label);
            ui.add_space(8.0);
        }
        if options != self.options {
            self.options = options;
            if enabled {
                backwards = Some(false);
            }
        }

        if let Some(backwards) = backwards {
            webview.find(
                &tab.query,
                FindOptions {
                    backwards,
                    ..self.options
                },
            );
        }

        ui.add_space(12.0);
        match tab.result {
            Some(Some(result)) if enabled => {
                let noun = if result.total == 1 {
                    "match"
                } else {
                    "matches"
                };
                ui.label(format!("{} of {} {noun}", result.current, result.total));
                if result.wrapped {
                    ui.add_space(12.0);
                    let wrapped = if result.current == 1 {
                        "Reached end of page, continued from top"
                    } else {
                        "Reached top of page, continued from bottom"
                    };
                    ui.label(RichText::new(wrapped).color(palette.dim_text));
                }
            },
            Some(None) if enabled => {
                ui.label(RichText::new("Phrase not found").strong());
            },
            _ => {},
        }
        false
    }
}

/// Firefox's `.findbar-find-previous` / `.findbar-find-next`: a 16px icon with 4px × 7px padding.
fn arrow_button(
    ui: &mut Ui,
    palette: &Palette,
    icon: &egui::TextureHandle,
    enabled: bool,
    label: &str,
) -> bool {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(vec2(30.0, 24.0), sense);
    hover_fill(ui, palette, rect, &response, enabled);
    let tint = if enabled {
        palette.icon
    } else {
        palette.icon.gamma_multiply(0.4)
    };
    paint_icon(
        ui,
        icon,
        Rect::from_center_size(rect.center(), Vec2::splat(16.0)),
        tint,
    );
    response.on_hover_text(label).clicked()
}

/// Firefox's `.findbar-closebutton`: 24px square with 2px × 8px margins.
fn close_button(ui: &mut Ui, palette: &Palette, icons: &Icons) -> bool {
    ui.add_space(8.0);
    let (rect, response) = ui.allocate_exact_size(vec2(24.0, 24.0), Sense::click());
    hover_fill(ui, palette, rect, &response, true);
    paint_icon(
        ui,
        &icons.close,
        Rect::from_center_size(rect.center(), Vec2::splat(16.0)),
        palette.icon,
    );
    ui.add_space(8.0);
    response.on_hover_text("Close find bar").clicked()
}

fn hover_fill(ui: &Ui, palette: &Palette, rect: Rect, response: &egui::Response, enabled: bool) {
    if enabled && (response.is_pointer_button_down_on() || response.hovered()) {
        let amount = if response.is_pointer_button_down_on() {
            0.4
        } else {
            0.2
        };
        ui.painter()
            .rect_filled(rect, 4, palette.current_color(amount));
    }
}
