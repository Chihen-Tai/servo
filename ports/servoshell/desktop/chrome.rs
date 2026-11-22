/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The browser chrome: tab strip, navigation bar, address bar and application menu. Layout,
//! metrics and colors follow Firefox's Proton theme (`browser/themes/shared/tabbrowser/`,
//! `urlbar/` and `toolkit/themes/shared/design-system/`, MPL-2.0).

use std::collections::HashMap;

use egui::text::{CCursor, CCursorRange, LayoutJob, TextFormat};
use egui::text_edit::TextEditState;
use egui::{
    Align, Button, Color32, CornerRadius, FontId, Id, Key, Mesh, Popup, PopupCloseBehavior, Rect,
    Sense, Shadow, Stroke, StrokeKind, TextureHandle, Ui, Vec2, WidgetInfo, WidgetType, pos2, vec2,
};
use servo::{LoadStatus, WebViewId};
use url::Url;

use crate::desktop::icons::Icons;
use crate::desktop::places_ui;
use crate::running_app_state::{RunningAppState, Tab, UserInterfaceCommand};
use crate::window::{ServoShellWindow, TopLevelWebViewCreationRequest};

pub(crate) const TAB_STRIP_HEIGHT: f32 = 44.0; // --tab-min-height 36px + 2 * --tab-margin-block
pub(crate) const NAV_BAR_HEIGHT: f32 = 40.0;
const TAB_MIN_WIDTH: f32 = 76.0;
const TAB_MAX_WIDTH: f32 = 225.0;
pub(crate) const BUTTON_SLOT: f32 = 36.0; // 16px icon + 2 * 8px inner + 2 * 2px outer padding
pub(crate) const FONT_SIZE: f32 = 13.0;

#[derive(Clone, Copy)]
pub(crate) struct Palette {
    pub toolbox: Color32,
    pub toolbar: Color32,
    pub text: Color32,
    pub dim_text: Color32,
    pub tab_selected: Color32,
    pub field: Color32,
    pub field_focus: Color32,
    pub focus: Color32,
    pub icon: Color32,
    pub separator: Color32,
    pub panel: Color32,
}

impl Palette {
    pub(crate) fn new(dark: bool, private: bool) -> Self {
        let hex = |rgb: u32| Color32::from_rgb((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8);
        let mut palette = if dark || private {
            Self {
                toolbox: hex(0x1c1b22),
                toolbar: hex(0x2b2a33),
                text: hex(0xfbfbfe),
                dim_text: hex(0xcfcfd8),
                tab_selected: hex(0x42414d),
                field: hex(0x1c1b22),
                field_focus: hex(0x42414d),
                focus: hex(0x00ddff),
                icon: hex(0xfbfbfe),
                separator: hex(0x0c0c0d),
                panel: hex(0x42414d),
            }
        } else {
            let text = hex(0x15141a);
            Self {
                toolbox: hex(0xeaeaed),
                toolbar: hex(0xf9f9fb),
                text,
                dim_text: hex(0x5b5b66),
                tab_selected: Color32::WHITE,
                field: hex(0xededef),
                field_focus: Color32::WHITE,
                focus: hex(0x0061e0),
                icon: text.gamma_multiply(0.69),
                separator: hex(0xcccccc),
                panel: Color32::WHITE,
            }
        };
        if private {
            palette.toolbox = hex(0x25003e);
        }
        palette
    }

    /// `color-mix(in srgb, currentColor <amount>, transparent)`, used for hover and press states.
    pub(crate) fn current_color(&self, amount: f32) -> Color32 {
        self.text.gamma_multiply(amount)
    }
}

pub(crate) fn apply_visuals(ctx: &egui::Context, palette: &Palette) {
    ctx.global_style_mut(|style| {
        for (text_style, font) in style.text_styles.iter_mut() {
            if matches!(text_style, egui::TextStyle::Body | egui::TextStyle::Button) {
                font.size = FONT_SIZE;
            }
        }
        let visuals = &mut style.visuals;
        visuals.override_text_color = Some(palette.text);
        visuals.window_fill = palette.panel;
        visuals.panel_fill = palette.toolbar;
        visuals.extreme_bg_color = palette.field;
        visuals.window_corner_radius = CornerRadius::same(8);
        visuals.menu_corner_radius = CornerRadius::same(8);
        visuals.window_stroke = Stroke::new(1.0_f32, palette.separator);
        visuals.selection.bg_fill = palette.focus.gamma_multiply(0.35);
        visuals.selection.stroke = Stroke::new(1.0_f32, palette.focus);
        visuals.hyperlink_color = palette.focus;
        for widget in [
            &mut visuals.widgets.inactive,
            &mut visuals.widgets.hovered,
            &mut visuals.widgets.active,
        ] {
            widget.corner_radius = CornerRadius::same(4);
            widget.bg_stroke = Stroke::NONE;
            widget.expansion = 0.0;
        }
        visuals.widgets.hovered.weak_bg_fill = palette.current_color(0.11);
        visuals.widgets.active.weak_bg_fill = palette.current_color(0.2);
        style.spacing.button_padding = vec2(8.0, 4.0);
        style.spacing.menu_margin = egui::Margin::same(8);
    });
}

fn info(response: &egui::Response, label: &str) {
    response.widget_info(|| {
        let mut info = WidgetInfo::new(WidgetType::Button);
        info.label = Some(label.into());
        info
    });
}

pub(crate) fn paint_icon(ui: &Ui, texture: &TextureHandle, rect: Rect, tint: Color32) {
    egui::Image::from_texture(texture).tint(tint).paint_at(ui, rect);
}

/// A 32x32 frameless toolbar button with a 16px icon, as `toolbarbutton-1` in Firefox.
fn toolbar_button(
    ui: &mut Ui,
    palette: &Palette,
    icon: &TextureHandle,
    enabled: bool,
    label: &str,
) -> egui::Response {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let height = ui.available_height().max(32.0);
    let (slot, response) = ui.allocate_exact_size(vec2(BUTTON_SLOT, height), sense);
    let button = Rect::from_center_size(slot.center(), vec2(BUTTON_SLOT - 4.0, 32.0));
    if enabled && (response.is_pointer_button_down_on() || response.hovered()) {
        let amount = if response.is_pointer_button_down_on() { 0.3 } else { 0.17 };
        ui.painter()
            .rect_filled(button, 4, palette.current_color(amount));
    }
    let tint = if enabled {
        palette.icon
    } else {
        palette.icon.gamma_multiply(0.4)
    };
    paint_icon(
        ui,
        icon,
        Rect::from_center_size(button.center(), Vec2::splat(16.0)),
        tint,
    );
    info(&response, label);
    response.on_hover_text(label)
}

/// Fade the end of a label into `background`, like Firefox's `--tab-label-mask-size`.
fn fade_out(ui: &Ui, rect: Rect, background: Color32) {
    let mut mesh = Mesh::default();
    let clear = Color32::TRANSPARENT;
    mesh.colored_vertex(rect.left_top(), clear);
    mesh.colored_vertex(rect.right_top(), background);
    mesh.colored_vertex(rect.right_bottom(), background);
    mesh.colored_vertex(rect.left_bottom(), clear);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    ui.painter().add(mesh);
}

fn tab_label(window: &ServoShellWindow, tab: &Tab) -> String {
    let (title, url) = match tab {
        Tab::Live(id) => match window.webview_by_id(*id) {
            Some(webview) => (
                window
                    .webview_collection()
                    .unloaded_title(*id)
                    .flatten()
                    .or_else(|| webview.page_title()),
                webview.url().map(|url| url.to_string()),
            ),
            None => (None, None),
        },
        Tab::Restored(saved) => (saved.title.clone(), Some(saved.url.clone())),
    };
    match (title, url) {
        (Some(title), _) if !title.trim().is_empty() => title,
        (_, Some(url)) if !is_new_tab_url(&url) => url,
        _ => "New Tab".into(),
    }
}

fn is_new_tab_url(url: &str) -> bool {
    matches!(url, "about:blank" | "servo:newtab")
}

pub(crate) struct TabStrip<'a> {
    pub window: &'a ServoShellWindow,
    pub palette: &'a Palette,
    pub icons: &'a Icons,
    pub favicons: &'a HashMap<WebViewId, (TextureHandle, egui::load::SizedTexture)>,
    /// Space kept free at the start for the macOS window buttons.
    pub leading_space: f32,
    pub scroll_to_active: bool,
    /// Empty parts of the strip, which move the window when dragged.
    pub drag_rects: &'a mut Vec<Rect>,
}

impl TabStrip<'_> {
    pub(crate) fn show(self, ui: &mut Ui) {
        let window = self.window;
        let palette = self.palette;
        let tabs = window.webview_collection().tabs().to_vec();
        let active_id = window.webview_collection().active_id();
        let strip = ui.max_rect();
        self.drag_rects.clear();

        let trailing = BUTTON_SLOT * if window.is_private() { 2.0 } else { 1.0 };
        let tabs_space = (strip.width() - self.leading_space - BUTTON_SLOT - trailing - 24.0).max(0.0);
        let tab_width = (tabs_space / tabs.len().max(1) as f32).clamp(TAB_MIN_WIDTH, TAB_MAX_WIDTH);
        let show_all_close_buttons = tab_width >= 140.0;

        ui.spacing_mut().item_spacing = Vec2::ZERO;
        ui.with_layout(egui::Layout::left_to_right(Align::Min), |ui| {
            let (leading, _) = ui.allocate_exact_size(vec2(self.leading_space, TAB_STRIP_HEIGHT), Sense::hover());
            self.drag_rects.push(leading);

            egui::ScrollArea::horizontal()
                .max_width(tabs_space)
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                .show(ui, |ui| {
                    ui.with_layout(egui::Layout::left_to_right(Align::Min), |ui| {
                        let mut dragged = None;
                        let mut centers = Vec::with_capacity(tabs.len());
                        for (index, tab) in tabs.iter().enumerate() {
                            let id = match tab {
                                Tab::Live(id) => Some(*id),
                                Tab::Restored(_) => None,
                            };
                            let active = id.is_some() && id == active_id;
                            let response = self.tab(ui, index, tab, active, tab_width, show_all_close_buttons);
                            if active && self.scroll_to_active {
                                response.scroll_to_me(None);
                            }
                            centers.push(response.rect.center().x);
                            if response.dragged() &&
                                let (Some(id), Some(pointer)) = (id, response.interact_pointer_pos())
                            {
                                dragged = Some((index, id, pointer.x));
                            }
                        }
                        // Reorder live while dragging, as Firefox does.
                        if let Some((from, id, x)) = dragged {
                            let to = reorder_target(&centers, from, x);
                            if to != from {
                                window.webview_collection_mut().move_tab(id, to, false);
                                window.set_needs_update();
                            }
                        }
                    });
                });

            let new_tab = toolbar_button(ui, palette, &self.icons.plus, true, "Open a new tab");
            let long_pressed = super::containers::new_tab_button_menu(&new_tab, window);
            if new_tab.clicked() && !long_pressed {
                window.queue_user_interface_command(UserInterfaceCommand::NewWebView);
            }

            let free = (ui.available_width() - trailing).max(0.0);
            let (gap, _) = ui.allocate_exact_size(vec2(free, TAB_STRIP_HEIGHT), Sense::hover());
            self.drag_rects.push(gap);

            let list = toolbar_button(ui, palette, &self.icons.arrow_down, true, "List all tabs");
            Popup::menu(&list).width(300.0).show(|ui| {
                for (index, tab) in tabs.iter().enumerate() {
                    let label = truncate(&tab_label(window, tab), 48);
                    let active = matches!(tab, Tab::Live(id) if Some(*id) == active_id);
                    if ui.add(Button::selectable(active, label)).clicked() {
                        window.queue_user_interface_command(UserInterfaceCommand::ActivateTab(index));
                    }
                }
            });

            if window.is_private() {
                let (slot, response) =
                    ui.allocate_exact_size(vec2(BUTTON_SLOT, TAB_STRIP_HEIGHT), Sense::hover());
                paint_icon(
                    ui,
                    &self.icons.private,
                    Rect::from_center_size(slot.center(), Vec2::splat(20.0)),
                    Color32::WHITE,
                );
                response.on_hover_text(
                    "Private window: history, cookies and site data are not kept",
                );
            }
        });
    }

    fn tab(
        &self,
        ui: &mut Ui,
        index: usize,
        tab: &Tab,
        active: bool,
        width: f32,
        show_all_close_buttons: bool,
    ) -> egui::Response {
        let window = self.window;
        let palette = self.palette;
        let (slot, response) =
            ui.allocate_exact_size(vec2(width, TAB_STRIP_HEIGHT), Sense::click_and_drag());
        let background = slot.shrink2(vec2(2.0, 4.0));
        let hovered = response.hovered();

        let fill = if active {
            ui.painter().add(
                Shadow {
                    offset: [0, 1],
                    blur: 4,
                    spread: 0,
                    color: Color32::from_black_alpha(46),
                }
                .as_shape(background, 4),
            );
            palette.tab_selected
        } else if hovered {
            palette.current_color(0.11)
        } else {
            Color32::TRANSPARENT
        };
        ui.painter().rect_filled(background, 4, fill);
        // The colour behind the label, so its fade-out matches.
        let behind_label = if fill == Color32::TRANSPARENT {
            palette.toolbox
        } else if active {
            fill
        } else {
            blend(palette.toolbox, fill)
        };

        let content = background.shrink2(vec2(8.0, 0.0));
        let icon_rect = Rect::from_min_size(
            pos2(content.left(), content.center().y - 8.0),
            Vec2::splat(16.0),
        );
        let webview = match tab {
            Tab::Live(id) => window.webview_by_id(*id),
            Tab::Restored(_) => None,
        };
        super::containers::paint_tab_line(ui, background, webview.as_ref());
        let loading = webview.as_ref().is_some_and(|webview| {
            matches!(webview.load_status(), LoadStatus::Started | LoadStatus::HeadParsed)
        });
        let favicon = match tab {
            Tab::Live(id) => self.favicons.get(id).map(|(_, texture)| *texture),
            Tab::Restored(_) => None,
        };
        if loading {
            egui::Spinner::new()
                .size(14.0)
                .color(palette.focus)
                .paint_at(ui, icon_rect);
        } else if let Some(favicon) = favicon {
            egui::Image::from_texture(favicon).paint_at(ui, icon_rect);
        } else {
            paint_icon(ui, &self.icons.globe, icon_rect, palette.icon);
        }

        let show_close = active || show_all_close_buttons || hovered;
        let close_rect = Rect::from_center_size(
            pos2(content.right() - 10.0, content.center().y),
            Vec2::splat(24.0),
        );
        let label_right = if show_close {
            close_rect.left()
        } else {
            content.right()
        };
        let label_rect = Rect::from_min_max(
            pos2(icon_rect.right() + 5.5, background.top()),
            pos2(label_right, background.bottom()),
        );
        let label = tab_label(window, tab);
        let galley = ui.painter().layout_no_wrap(
            label.clone(),
            FontId::proportional(FONT_SIZE),
            palette.text,
        );
        let text_pos = pos2(label_rect.left(), label_rect.center().y - galley.size().y / 2.0);
        let overflows = galley.size().x > label_rect.width();
        ui.painter()
            .with_clip_rect(label_rect)
            .galley(text_pos, galley, palette.text);
        if overflows {
            let fade_width = (2.0 * FONT_SIZE).min(label_rect.width());
            fade_out(
                ui,
                Rect::from_min_max(
                    pos2(label_rect.right() - fade_width, label_rect.top()),
                    label_rect.right_bottom(),
                ),
                behind_label,
            );
        }

        let mut close_clicked = false;
        if show_close {
            let close = ui.interact(close_rect, response.id.with("close"), Sense::click());
            if close.hovered() {
                ui.painter()
                    .rect_filled(close_rect, 4, palette.current_color(0.11));
            }
            paint_icon(
                ui,
                &self.icons.close,
                Rect::from_center_size(close_rect.center(), Vec2::splat(12.0)),
                palette.icon,
            );
            info(&close, "Close Tab");
            close_clicked = close.clicked();
        }

        info(&response, &label);
        let response = response.on_hover_text(&label);
        if close_clicked || response.middle_clicked() {
            window.queue_user_interface_command(UserInterfaceCommand::CloseTab(index));
        } else if response.clicked() && !active {
            window.queue_user_interface_command(UserInterfaceCommand::ActivateTab(index));
        }

        response.context_menu(|ui| {
            ui.set_min_width(220.0);
            if ui.button("Reload Tab").clicked() {
                match &webview {
                    Some(webview) => webview.reload(),
                    None => window
                        .queue_user_interface_command(UserInterfaceCommand::ActivateTab(index)),
                }
            }
            let url = match tab {
                Tab::Live(_) => webview.as_ref().and_then(|webview| webview.url()),
                Tab::Restored(saved) => Url::parse(&saved.url).ok(),
            };
            let container = match tab {
                Tab::Live(_) => webview.as_ref().map_or(0, |webview| webview.user_context_id()),
                Tab::Restored(saved) => saved.container,
            };
            if ui
                .add_enabled(url.is_some(), Button::new("Duplicate Tab"))
                .clicked() &&
                let Some(url) = url.clone()
            {
                window.queue_user_interface_command(UserInterfaceCommand::NewContainerTab(
                    container,
                    Some(url),
                ));
            }
            super::containers::reopen_in_container_menu(ui, window, url.as_ref());
            ui.separator();
            super::containers::new_container_tab_menu(ui, window);
            ui.separator();
            let count = window.webview_collection().tabs().len();
            if ui.button("Close Tab").clicked() {
                window.queue_user_interface_command(UserInterfaceCommand::CloseTab(index));
            }
            if ui
                .add_enabled(index + 1 < count, Button::new("Close Tabs to the Right"))
                .clicked()
            {
                for other in (index + 1..count).rev() {
                    window.queue_user_interface_command(UserInterfaceCommand::CloseTab(other));
                }
            }
            if ui
                .add_enabled(count > 1, Button::new("Close Other Tabs"))
                .clicked()
            {
                for other in (0..count).rev().filter(|other| *other != index) {
                    window.queue_user_interface_command(UserInterfaceCommand::CloseTab(other));
                }
            }
            ui.separator();
            if ui.button("Reopen Closed Tab").clicked() {
                window.queue_user_interface_command(UserInterfaceCommand::ReopenClosedTab);
            }
        });
        response
    }
}

/// The index a tab dragged from `from` should move to when the pointer is at `x`: past a
/// neighbour once the pointer crosses that neighbour's centre.
fn reorder_target(centers: &[f32], from: usize, x: f32) -> usize {
    let before = centers
        .iter()
        .enumerate()
        .filter(|(index, center)| *index != from && **center < x)
        .count();
    before.min(centers.len().saturating_sub(1))
}

/// Composite a translucent premultiplied colour over an opaque one.
pub(crate) fn blend(under: Color32, over: Color32) -> Color32 {
    let alpha = over.a() as f32 / 255.0;
    let mix = |u: u8, o: u8| (u as f32 * (1.0 - alpha) + o as f32).round().min(255.0) as u8;
    Color32::from_rgb(
        mix(under.r(), over.r()),
        mix(under.g(), over.g()),
        mix(under.b(), over.b()),
    )
}

fn truncate(input: &str, max_chars: usize) -> String {
    if input.chars().count() > max_chars {
        let mut truncated: String = input.chars().take(max_chars - 1).collect();
        truncated.push('…');
        truncated
    } else {
        input.to_owned()
    }
}

pub(crate) struct NavBar<'a> {
    pub state: &'a RunningAppState,
    pub window: &'a ServoShellWindow,
    pub palette: &'a Palette,
    pub icons: &'a Icons,
    pub location: &'a mut String,
    pub location_dirty: &'a mut bool,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub load_status: LoadStatus,
    /// Focus the address bar, as Firefox does when a new tab opens.
    pub focus_location: bool,
}

impl NavBar<'_> {
    pub(crate) fn show(self, ui: &mut Ui) {
        let palette = self.palette;
        let icons = self.icons;
        let window = self.window;
        ui.spacing_mut().item_spacing = Vec2::ZERO;
        ui.with_layout(egui::Layout::left_to_right(Align::Min), |ui| {
            ui.add_space(2.0);
            if toolbar_button(ui, palette, &icons.back, self.can_go_back, "Go back one page").clicked() {
                *self.location_dirty = false;
                window.queue_user_interface_command(UserInterfaceCommand::Back);
            }
            if toolbar_button(ui, palette, &icons.forward, self.can_go_forward, "Go forward one page")
                .clicked()
            {
                *self.location_dirty = false;
                window.queue_user_interface_command(UserInterfaceCommand::Forward);
            }
            match self.load_status {
                LoadStatus::Started | LoadStatus::HeadParsed => {
                    // Servo cannot stop a load yet; the button is shown so the state is visible.
                    toolbar_button(ui, palette, &icons.close, false, "Stop loading this page");
                },
                LoadStatus::Complete | LoadStatus::Stopped => {
                    if toolbar_button(ui, palette, &icons.reload, true, "Reload current page").clicked() {
                        *self.location_dirty = false;
                        window.queue_user_interface_command(UserInterfaceCommand::Reload);
                    }
                },
            }

            let downloads_button = crate::desktop::downloads::button_visible(self.state);
            let extension_slots = crate::desktop::extensions_ui::toolbar_slots(
                window.webview_collection().active_id(),
            ) as f32;
            let menu_space =
                BUTTON_SLOT * (if downloads_button { 2.0 } else { 1.0 } + extension_slots) + 4.0;
            let available = (ui.available_width() - menu_space).max(0.0);
            // `toolbarspring`: flex 1, 28px to 112px on each side of the address bar.
            let spring = (available * 0.08).clamp(28.0, 112.0);
            ui.add_space(spring);
            Self::url_bar(
                ui,
                self.state,
                palette,
                icons,
                window,
                self.location,
                self.location_dirty,
                (available - 2.0 * spring).max(120.0),
                self.focus_location,
            );
            ui.add_space(spring);
            crate::desktop::extensions_ui::toolbar(ui, window, palette, icons);
            if downloads_button {
                crate::desktop::downloads::toolbar_button(ui, self.state, window, palette, icons);
            }

            let menu = toolbar_button(ui, palette, &icons.menu, true, "Open application menu");
            Popup::menu(&menu)
                .width(300.0)
                .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
                .show(|ui| app_menu(ui, self.state, window));
        });
    }

    fn url_bar(
        ui: &mut Ui,
        state: &RunningAppState,
        palette: &Palette,
        icons: &Icons,
        window: &ServoShellWindow,
        location: &mut String,
        location_dirty: &mut bool,
        width: f32,
        focus: bool,
    ) {
        let id = Id::new("location_input");
        let (row, _) = ui.allocate_exact_size(vec2(width, ui.available_height()), Sense::hover());
        let rect = Rect::from_center_size(row.center(), vec2(width, 32.0));
        let focused = ui.memory(|memory| memory.has_focus(id));

        if focused {
            ui.painter().rect(
                rect,
                4,
                palette.field_focus,
                Stroke::new(2.0_f32, palette.focus),
                StrokeKind::Middle,
            );
        } else {
            ui.painter().rect_filled(rect, 4, palette.field);
        }

        let url = Url::parse(location).ok();
        let editing = focused || *location_dirty;
        let blank = !editing && is_new_tab_url(location);
        let mut x = rect.left() + 4.0;
        let mut identity_icon = |icon: &TextureHandle, tooltip: &str| {
            let icon_rect = Rect::from_min_size(pos2(x, rect.top()), vec2(28.0, 32.0));
            paint_icon(
                ui,
                icon,
                Rect::from_center_size(icon_rect.center(), Vec2::splat(16.0)),
                palette.icon,
            );
            ui.interact(icon_rect, id.with(tooltip), Sense::hover())
                .on_hover_text(tooltip);
            x += 28.0;
        };
        match url.as_ref().map(Url::scheme) {
            _ if editing || blank => identity_icon(&icons.search, "Search or enter address"),
            Some("https") => {
                if pref_content_blocking() {
                    identity_icon(&icons.shield, "Enhanced Tracking Protection is on for this site");
                }
                identity_icon(&icons.lock, "Connection secure");
            },
            Some("http") => {
                if pref_content_blocking() {
                    identity_icon(&icons.shield, "Enhanced Tracking Protection is on for this site");
                }
                identity_icon(&icons.lock_broken, "Connection is not secure");
            },
            _ => identity_icon(&icons.page, "This is a browser page"),
        }

        let star_width = places_ui::star(ui, rect, palette, icons, window, *location_dirty);
        let star_width = star_width +
            super::reader_ui::button(
                ui,
                rect,
                rect.right() - star_width,
                palette,
                icons,
                window,
                *location_dirty,
            );
        let text_rect = Rect::from_min_max(
            pos2(x + 2.0, rect.top()),
            pos2(rect.right() - 8.0 - star_width, rect.bottom()),
        );
        let mut display = if blank {
            String::new()
        } else if editing {
            String::new()
        } else {
            trim_url(location)
        };
        let buffer = if editing { &mut *location } else { &mut display };

        let text_color = palette.text;
        let dim_color = palette.dim_text;
        let mut layouter = |ui: &Ui, text: &dyn egui::TextBuffer, _wrap: f32| {
            let text = text.as_str();
            let font = FontId::proportional(FONT_SIZE);
            let mut job = LayoutJob::default();
            let host_end = if editing { text.len() } else { host_span(text) };
            let format = |color| TextFormat::simple(font.clone(), color);
            job.append(&text[..host_end], 0.0, format(text_color));
            job.append(&text[host_end..], 0.0, format(dim_color));
            ui.fonts_mut(|fonts| fonts.layout_job(job))
        };
        places_ui::before_field(ui, id, buffer);
        let field = ui.put(
            text_rect,
            egui::TextEdit::singleline(buffer)
                .id(id)
                .frame(egui::Frame::NONE)
                .margin(Vec2::ZERO)
                .vertical_align(Align::Center)
                .desired_width(f32::INFINITY)
                .hint_text("Search or enter address")
                .layouter(&mut layouter),
        );

        if field.changed() {
            *location_dirty = true;
        }
        if editing {
            places_ui::after_field(
                ui, &field, id, rect, location, palette, icons, window, state,
            );
        }
        if focus {
            field.request_focus();
        }
        if ui.input(|input| {
            let mut input = input.clone();
            input.consume_key(egui::Modifiers::COMMAND, Key::L) ||
                (cfg!(not(target_os = "macos")) && input.consume_key(egui::Modifiers::ALT, Key::D))
        }) {
            field.request_focus();
        }
        if field.gained_focus() {
            if is_new_tab_url(location) && !*location_dirty {
                location.clear();
            }
            if let Some(mut state) = TextEditState::load(ui.ctx(), id) {
                state.cursor.set_char_range(Some(CCursorRange::two(
                    CCursor::new(0),
                    CCursor::new(location.chars().count()),
                )));
                state.store(ui.ctx(), id);
            }
        }
        if field.lost_focus() {
            if ui.input(|input| input.key_pressed(Key::Enter)) {
                window.queue_user_interface_command(UserInterfaceCommand::Go(location.clone()));
            } else if ui.input(|input| input.key_pressed(Key::Escape)) {
                *location_dirty = false;
                if let Some(url) = window.active_webview().and_then(|webview| webview.url()) {
                    *location = url.to_string();
                }
            }
        }
    }
}

fn pref_content_blocking() -> bool {
    servo::pref!(network_content_blocking_enabled)
}

/// The address as Firefox shows it when not editing: without `https://` and a bare `/` path.
fn trim_url(location: &str) -> String {
    let trimmed = location.strip_prefix("https://").unwrap_or(location);
    match trimmed.find('/') {
        Some(slash) if slash + 1 == trimmed.len() => trimmed[..slash].to_owned(),
        _ => trimmed.to_owned(),
    }
}

/// End of the scheme and host of a trimmed address, which Firefox shows at full contrast.
fn host_span(text: &str) -> usize {
    let start = text.find("://").map_or(0, |index| index + 3);
    text[start..]
        .find(['/', '?', '#'])
        .map_or(text.len(), |index| start + index)
}

fn app_menu(ui: &mut Ui, state: &RunningAppState, window: &ServoShellWindow) {
    let shortcut = |mac: &str, other: &str| -> String {
        if cfg!(target_os = "macos") {
            mac.to_owned()
        } else {
            other.to_owned()
        }
    };
    let item = |ui: &mut Ui, label: &str, shortcut: String| -> bool {
        let clicked = ui
            .add(
                Button::new(label)
                    .shortcut_text(shortcut)
                    .frame_when_inactive(false)
                    .min_size(vec2(ui.available_width(), 28.0)),
            )
            .clicked();
        if clicked {
            ui.close();
        }
        clicked
    };
    let new_tab = crate::prefs::homepage_url;

    if item(ui, "New tab", shortcut("⌘T", "Ctrl+T")) {
        window.queue_user_interface_command(UserInterfaceCommand::NewWebView);
    }
    super::containers::new_container_tab_menu(ui, window);
    if item(ui, "New window", shortcut("⌘N", "Ctrl+N")) {
        window.queue_user_interface_command(UserInterfaceCommand::NewWindow(
            TopLevelWebViewCreationRequest::WithUrl(new_tab()),
        ));
    }
    if item(ui, "New private window", shortcut("⇧⌘P", "Ctrl+Shift+P")) {
        window.queue_user_interface_command(UserInterfaceCommand::NewPrivateWindow);
    }
    ui.separator();
    if item(ui, "Reopen closed tab", shortcut("⇧⌘T", "Ctrl+Shift+T")) {
        window.queue_user_interface_command(UserInterfaceCommand::ReopenClosedTab);
    }
    ui.separator();
    if crate::places::get().is_some() {
        places_ui::app_menu_items(ui, window);
    }
    if item(ui, "Downloads", shortcut("⇧⌘J", "Ctrl+Shift+Y")) {
        state.downloads.open_panel.set(true);
    }
    ui.separator();
    if item(ui, "Find in page…", shortcut("⌘F", "Ctrl+F")) {
        crate::desktop::findbar::request_open(ui.ctx());
    }
    ui.separator();

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.add_space(8.0);
        ui.label("Zoom");
        let webview = window.active_webview();
        let zoom = webview.as_ref().map_or(1.0, |webview| webview.page_zoom());
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            if let Some(webview) = webview {
                if ui.button("+").on_hover_text("Zoom in").clicked() {
                    webview.set_page_zoom(zoom + 0.1);
                }
                if ui
                    .button(format!("{:.0}%", zoom * 100.0))
                    .on_hover_text("Reset zoom")
                    .clicked()
                {
                    webview.set_page_zoom(crate::prefs::default_zoom());
                }
                if ui.button("−").on_hover_text("Zoom out").clicked() {
                    webview.set_page_zoom(zoom - 0.1);
                }
            }
        });
    });
    ui.separator();

    if item(ui, "Settings", String::new()) {
        let url = Url::parse("servo:preferences").expect("valid URL");
        window.queue_user_interface_command(UserInterfaceCommand::NewTabWithUrl(url));
    }
    if item(ui, "Memory use (about:memory)", String::new()) {
        let url = Url::parse("about:memory").expect("valid URL");
        window.queue_user_interface_command(UserInterfaceCommand::NewTabWithUrl(url));
    }
    let mut experimental = state.experimental_preferences_enabled();
    if ui
        .checkbox(&mut experimental, "Experimental web platform features")
        .clicked()
    {
        state.set_experimental_preferences_enabled(experimental);
        window.queue_user_interface_command(UserInterfaceCommand::ReloadAll);
    }
    ui.separator();
    if item(ui, if cfg!(target_os = "macos") { "Quit" } else { "Exit" }, shortcut("⌘Q", "Ctrl+Q")) {
        state.schedule_exit();
    }
}

#[cfg(test)]
mod tests {
    use super::{host_span, reorder_target, trim_url};

    #[test]
    fn tab_reorder() {
        let centers = [50.0, 150.0, 250.0];
        assert_eq!(reorder_target(&centers, 0, 60.0), 0);
        assert_eq!(reorder_target(&centers, 0, 160.0), 1);
        assert_eq!(reorder_target(&centers, 0, 400.0), 2);
        assert_eq!(reorder_target(&centers, 2, 10.0), 0);
        assert_eq!(reorder_target(&centers, 2, 240.0), 2);
    }

    #[test]
    fn url_display() {
        assert_eq!(trim_url("https://example.com/"), "example.com");
        assert_eq!(trim_url("https://example.com/a/b"), "example.com/a/b");
        assert_eq!(trim_url("http://example.com/"), "http://example.com/");
        let shown = trim_url("https://example.com/a?b");
        assert_eq!(&shown[..host_span(&shown)], "example.com");
        assert_eq!(host_span("http://a.org/x"), "http://a.org".len());
        assert_eq!(host_span("example.com"), "example.com".len());
    }
}
