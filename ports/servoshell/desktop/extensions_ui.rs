/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Firefox-style extension UI: the extensions (puzzle) button with the unified extensions
//! panel, pinned action buttons with badges, and action popups: a small `WebView` with its own
//! offscreen rendering context, anchored under the button and sized to its content within
//! Firefox's 800×600 limit.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use dpi::PhysicalSize;
use egui::{
    Align2, Color32, ColorImage, CornerRadius, FontId, Id, Order, PaintCallback, Popup,
    PopupCloseBehavior, Pos2, Rect, Sense, Stroke, TextureHandle, TextureOptions, Ui, Vec2, vec2,
};
use egui_glow::CallbackFn;
use euclid::{Point2D, Size2D};
use servo::{
    InputEvent, JSValue, Key, KeyboardEvent, MouseButton as ServoMouseButton, MouseButtonAction,
    MouseButtonEvent, MouseMoveEvent, NamedKey, OffscreenRenderingContext, RenderingContext,
    WebView, WebViewBuilder, WebViewId, WheelDelta, WheelEvent, WheelMode,
    WindowRenderingContext,
};
use url::Url;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};

use crate::desktop::chrome::{BUTTON_SLOT, Palette};
use crate::desktop::icons::Icons;
use crate::extensions::host;
use crate::running_app_state::RunningAppState;
use crate::window::ServoShellWindow;

const POPUP_MIN: Vec2 = Vec2::new(25.0, 25.0);
const POPUP_MAX: Vec2 = Vec2::new(800.0, 600.0);

struct OpenPopup {
    ext: String,
    webview: WebView,
    context: Rc<OffscreenRenderingContext>,
    /// Right edge of the button it hangs from, in egui points.
    anchor_right: f32,
    size: Rc<Cell<Vec2>>,
    applied_size: Vec2,
    last_measure: Instant,
    rect: Option<Rect>,
    focused: bool,
}

thread_local! {
    static POPUP: RefCell<Option<OpenPopup>> = const { RefCell::new(None) };
    static REQUESTED_POPUP: RefCell<Option<(String, String, f32)>> = const { RefCell::new(None) };
    static NEEDS_REPAINT: Cell<bool> = const { Cell::new(false) };
    static TEXTURES: RefCell<HashMap<(String, String), Option<TextureHandle>>> = RefCell::default();
    static LAST_ANCHOR: Cell<f32> = const { Cell::new(0.0) };
}

/// The open popup's `WebView`, if `id` is it.
pub(crate) fn popup_webview(id: WebViewId) -> Option<WebView> {
    POPUP.with_borrow(|popup| popup.as_ref().filter(|p| p.webview.id() == id).map(|p| p.webview.clone()))
}

/// `action.openPopup()`: open the popup under the extensions button.
pub(crate) fn request_popup(ext: &str) {
    if let Some(url) = host::action_clicked(ext, None) {
        REQUESTED_POPUP.with_borrow_mut(|r| *r = Some((ext.to_owned(), url, LAST_ANCHOR.get())));
    }
    request_repaint();
}

pub(crate) fn request_repaint() {
    NEEDS_REPAINT.set(true);
}

pub(crate) fn take_needs_repaint() -> bool {
    NEEDS_REPAINT.replace(false) || POPUP.with_borrow(Option::is_some)
}

pub(crate) fn close_popup() {
    if let Some(popup) = POPUP.with_borrow_mut(Option::take) {
        host::popup_closed(popup.webview.id());
    }
}

/// How many toolbar slots the extension buttons take: none without enabled extensions.
pub(crate) fn toolbar_slots(active: Option<WebViewId>) -> usize {
    let actions = host::toolbar_actions(active);
    if actions.is_empty() {
        0
    } else {
        1 + actions.iter().filter(|(_, _, pinned, _)| *pinned).count()
    }
}

fn texture(ui: &Ui, ext: &str, icon: &str) -> Option<TextureHandle> {
    let key = (ext.to_owned(), icon.to_owned());
    if let Some(texture) = TEXTURES.with_borrow(|t| t.get(&key).cloned()) {
        return texture;
    }
    let bytes = if let Some(data) = icon.strip_prefix("data:") {
        data.split_once(";base64,")
            .and_then(|(_, b64)| base64::prelude::BASE64_STANDARD.decode(b64).ok())
    } else {
        crate::extensions::with(|e| e.get(ext).and_then(|x| x.read(icon))).flatten()
    };
    let texture = bytes
        .and_then(|bytes| image::load_from_memory(&bytes).ok())
        .map(|image| {
            let image = image.to_rgba8();
            let size = [image.width() as usize, image.height() as usize];
            ui.ctx().load_texture(
                format!("ext-icon-{ext}-{icon}"),
                ColorImage::from_rgba_unmultiplied(size, image.as_raw()),
                TextureOptions::LINEAR,
            )
        });
    TEXTURES.with_borrow_mut(|t| t.insert(key, texture.clone()));
    texture
}

fn paint_badge(ui: &Ui, button: Rect, view: &host::ActionView) {
    if view.badge_text.is_empty() {
        return;
    }
    let [r, g, b, a] = view.badge_background;
    let [tr, tg, tb, ta] = view.badge_text_color;
    let font = FontId::proportional(9.0);
    let galley = ui.painter().layout_no_wrap(
        view.badge_text.chars().take(4).collect(),
        font,
        Color32::from_rgba_unmultiplied(tr, tg, tb, ta),
    );
    let width = (galley.size().x + 4.0).max(12.0);
    let rect = Rect::from_min_size(
        Pos2::new(button.right() - width - 2.0, button.bottom() - 13.0),
        vec2(width, 11.0),
    );
    ui.painter().rect_filled(rect, 2, Color32::from_rgba_unmultiplied(r, g, b, a));
    ui.painter().galley(rect.center() - galley.size() / 2.0, galley, Color32::WHITE);
}

fn action_icon(ui: &Ui, rect: Rect, ext: &str, view: &host::ActionView, icons: &Icons, palette: &Palette) {
    match view.icon.as_deref().and_then(|icon| texture(ui, ext, icon)) {
        Some(texture) => {
            let tint = if view.enabled { Color32::WHITE } else { Color32::from_white_alpha(100) };
            egui::Image::from_texture(&texture).tint(tint).paint_at(ui, rect);
        },
        None => {
            egui::Image::from_texture(&icons.extension_generic).tint(palette.icon).paint_at(ui, rect);
        },
    }
}

/// The pinned action buttons and the extensions button, for the navigation bar.
pub(crate) fn toolbar(ui: &mut Ui, window: &ServoShellWindow, palette: &Palette, icons: &Icons) {
    let active = window.webview_collection().active_id();
    let actions = host::toolbar_actions(active);
    if actions.is_empty() {
        return;
    }
    let mut clicked = None;
    for (ext, name, _, view) in actions.iter().filter(|(_, _, pinned, _)| *pinned) {
        let height = ui.available_height().max(32.0);
        let (slot, response) = ui.allocate_exact_size(vec2(BUTTON_SLOT, height), Sense::click());
        let button = Rect::from_center_size(slot.center(), vec2(BUTTON_SLOT - 4.0, 32.0));
        if response.hovered() || response.is_pointer_button_down_on() {
            let amount = if response.is_pointer_button_down_on() { 0.3 } else { 0.17 };
            ui.painter().rect_filled(button, 4, palette.text.gamma_multiply(amount));
        }
        action_icon(ui, Rect::from_center_size(button.center(), Vec2::splat(16.0)), ext, view, icons, palette);
        paint_badge(ui, button, view);
        let label = if view.title.is_empty() { name.clone() } else { view.title.clone() };
        if response.on_hover_text(label).clicked() {
            clicked = Some((ext.clone(), button.right()));
        }
    }

    let height = ui.available_height().max(32.0);
    let (slot, response) = ui.allocate_exact_size(vec2(BUTTON_SLOT, height), Sense::click());
    let button = Rect::from_center_size(slot.center(), vec2(BUTTON_SLOT - 4.0, 32.0));
    LAST_ANCHOR.set(button.right());
    let popup_id = Popup::default_response_id(&response);
    if Popup::is_id_open(ui.ctx(), popup_id) || response.hovered() {
        ui.painter().rect_filled(button, 4, palette.text.gamma_multiply(0.17));
    }
    egui::Image::from_texture(&icons.extensions)
        .tint(palette.icon)
        .paint_at(ui, Rect::from_center_size(button.center(), Vec2::splat(16.0)));
    let response = response.on_hover_text("Extensions");
    let anchor = button.right();
    Popup::menu(&response)
        .width(320.0)
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            ui.label(egui::RichText::new("Extensions").strong().size(15.0));
            ui.separator();
            for (ext, name, pinned, view) in &actions {
                ui.horizontal(|ui| {
                    let (rect, _) = ui.allocate_exact_size(Vec2::splat(20.0), Sense::hover());
                    action_icon(ui, rect.shrink(2.0), ext, view, icons, palette);
                    if ui.add(egui::Button::new(name.as_str()).frame(false)).clicked() {
                        clicked = Some((ext.clone(), anchor));
                        ui.close();
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let label = if *pinned { "Unpin" } else { "Pin to Toolbar" };
                        if ui.small_button(label).clicked() {
                            crate::extensions::with(|e| e.set_pinned(ext, !pinned));
                        }
                    });
                });
            }
            ui.separator();
            if ui.button("Manage extensions").clicked() {
                if let Ok(url) = Url::parse("servo:addons") {
                    window.queue_user_interface_command(
                        crate::running_app_state::UserInterfaceCommand::NewTabWithUrl(url),
                    );
                }
                ui.close();
            }
        });

    if let Some((ext, anchor)) = clicked {
        let open_here = POPUP.with_borrow(|p| p.as_ref().is_some_and(|p| p.ext == ext));
        close_popup();
        if !open_here {
            if let Some(url) = host::action_clicked(&ext, active) {
                REQUESTED_POPUP.with_borrow_mut(|r| *r = Some((ext, url, anchor)));
            }
        }
    }
}

/// Create, size and draw the popup. Called from the GUI update with the content area rect.
pub(crate) fn paint_popup(
    ctx: &egui::Context,
    state: &RunningAppState,
    parent: &Rc<WindowRenderingContext>,
    content_rect: Rect,
) {
    let scale = ctx.pixels_per_point();
    if let Some((ext, url, anchor)) = REQUESTED_POPUP.with_borrow_mut(Option::take) {
        if let Ok(url) = Url::parse(&url) {
            let initial = vec2(200.0, 100.0);
            let context = Rc::new(parent.offscreen_context(physical(initial, scale)));
            let webview = WebViewBuilder::new(state.servo(), context.clone() as Rc<dyn RenderingContext>)
                .url(url)
                .hidpi_scale_factor(euclid::Scale::new(scale))
                .delegate(Rc::new(host::ExtensionWebViewDelegate))
                .build();
            webview.show();
            webview.set_focused(true);
            host::register_popup(&webview, &ext);
            POPUP.with_borrow_mut(|p| {
                *p = Some(OpenPopup {
                    ext,
                    webview,
                    context,
                    anchor_right: anchor,
                    size: Rc::new(Cell::new(initial)),
                    applied_size: initial,
                    last_measure: Instant::now() - Duration::from_secs(1),
                    rect: None,
                    focused: true,
                })
            });
        }
    }
    POPUP.with_borrow_mut(|popup| {
        let Some(popup) = popup.as_mut() else { return };
        // Size to content, re-measured while the popup is open (pages often grow after load).
        if popup.last_measure.elapsed() > Duration::from_millis(250) {
            popup.last_measure = Instant::now();
            let size = popup.size.clone();
            popup.webview.evaluate_javascript(
                "[Math.ceil(Math.max(document.documentElement.scrollWidth, document.body ? document.body.scrollWidth : 0)), Math.ceil(Math.max(document.documentElement.scrollHeight, document.body ? document.body.scrollHeight : 0))]",
                move |result| {
                    if let Ok(JSValue::Array(values)) = result {
                        if let [JSValue::Number(w), JSValue::Number(h)] = values.as_slice() {
                            size.set(vec2(*w as f32, *h as f32).clamp(POPUP_MIN, POPUP_MAX));
                        }
                    }
                },
            );
        }
        let wanted = popup.size.get();
        if wanted != popup.applied_size {
            popup.applied_size = wanted;
            popup.webview.resize(physical(wanted, scale));
        }
        let size = popup.applied_size;
        let left = (popup.anchor_right - size.x).max(content_rect.left() + 4.0);
        let rect = Rect::from_min_size(Pos2::new(left, content_rect.top() + 2.0), size);
        popup.rect = Some(rect);

        let _ = popup.context.make_current();
        popup.webview.paint();
        let Some(render) = popup.context.render_to_parent_callback() else { return };
        egui::Area::new(Id::new("extension-popup"))
            .order(Order::Foreground)
            .fixed_pos(rect.min)
            .show(ctx, |ui| {
                ui.painter().rect_filled(rect.expand(1.0), CornerRadius::same(4), Color32::from_gray(160));
                ui.painter().add(PaintCallback {
                    rect,
                    callback: Arc::new(CallbackFn::new(move |info, painter| {
                        let clip = info.viewport_in_pixels();
                        let target = euclid::Rect::new(
                            Point2D::new(clip.left_px, clip.from_bottom_px),
                            Size2D::new(clip.width_px, clip.height_px),
                        );
                        render(painter.gl(), target)
                    })),
                });
                ui.allocate_rect(rect, Sense::hover());
            });
        let _ = Stroke::NONE;
        let _ = Align2::LEFT_TOP;
    });
}

fn physical(size: Vec2, scale: f32) -> PhysicalSize<u32> {
    PhysicalSize::new((size.x * scale).max(1.0) as u32, (size.y * scale).max(1.0) as u32)
}

/// Route window input to the popup while it is open. Returns true when the event was the
/// popup's. A press outside closes it, as Firefox's panels do.
pub(crate) fn handle_window_event(
    event: &WindowEvent,
    mouse: Option<Point2D<f32, servo::DeviceIndependentPixel>>,
    scale: f32,
    modifiers: winit::keyboard::ModifiersState,
) -> bool {
    let target = POPUP.with_borrow(|p| p.as_ref().and_then(|p| Some((p.webview.clone(), p.rect?, p.focused))));
    let Some((webview, rect, focused)) = target else {
        return false;
    };
    let inside = mouse.is_some_and(|m| rect.contains(Pos2::new(m.x, m.y)));
    let point = |m: Point2D<f32, servo::DeviceIndependentPixel>| {
        servo::DevicePoint::new((m.x - rect.left()) * scale, (m.y - rect.top()) * scale)
    };
    match event {
        WindowEvent::CursorMoved { .. } if inside => {
            webview.notify_input_event(InputEvent::MouseMove(MouseMoveEvent::new(point(mouse.unwrap()).into())));
            true
        },
        WindowEvent::MouseInput { state, button, .. } => {
            if !inside {
                if *state == ElementState::Pressed {
                    close_popup();
                }
                return false;
            }
            POPUP.with_borrow_mut(|p| p.as_mut().map(|p| p.focused = true));
            let button = match button {
                MouseButton::Left => ServoMouseButton::Primary,
                MouseButton::Right => ServoMouseButton::Secondary,
                MouseButton::Middle => ServoMouseButton::Auxiliary,
                _ => return true,
            };
            let action = if *state == ElementState::Pressed { MouseButtonAction::Down } else { MouseButtonAction::Up };
            webview.notify_input_event(InputEvent::MouseButton(MouseButtonEvent::new(action, button, point(mouse.unwrap()).into())));
            true
        },
        WindowEvent::MouseWheel { delta, .. } if inside => {
            let (x, y) = match delta {
                MouseScrollDelta::LineDelta(x, y) => ((*x * 38.0) as f64, (*y * 38.0) as f64),
                MouseScrollDelta::PixelDelta(d) => (d.x, d.y),
            };
            let delta = WheelDelta { x, y, z: 0.0, mode: WheelMode::DeltaPixel };
            webview.notify_input_event(InputEvent::Wheel(WheelEvent::new(delta, point(mouse.unwrap()).into(), Default::default())));
            true
        },
        WindowEvent::KeyboardInput { event: key_event, .. } if focused => {
            let keyboard: KeyboardEvent = crate::desktop::keyutils::keyboard_event_from_winit(key_event, modifiers);
            if keyboard.event.key == Key::Named(NamedKey::Escape) {
                close_popup();
                return true;
            }
            webview.notify_input_event(InputEvent::Keyboard(keyboard));
            true
        },
        _ => false,
    }
}
