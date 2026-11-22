/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Container tabs (contextual identities), as in Firefox: each container has its own cookies,
//! storage and HTTP cache (the engine keys them by `WebView::user_context_id`). A container
//! tab carries a coloured line; "New Container Tab" menus open one. The colours are Firefox's
//! `usercontext.css` values and the icons its MPL-2.0 container SVGs (see THIRD_PARTY.md).

use egui::{Button, Color32, Id, Image, Rect, TextureHandle, Ui, pos2, vec2};
use servo::WebView;
use url::Url;

use crate::desktop::icons::rasterize;
use crate::running_app_state::UserInterfaceCommand;
use crate::window::ServoShellWindow;

pub(crate) struct Container {
    pub id: u32,
    pub name: &'static str,
    pub color: Color32,
    /// Firefox's names for the colour and icon, as `contextualIdentities` reports them.
    pub color_name: &'static str,
    pub icon_name: &'static str,
    icon: usize,
}

/// Firefox's default containers, with its ids, colours and icons.
pub(crate) const CONTAINERS: [Container; 4] = [
    Container {
        id: 1,
        name: "Personal",
        color_name: "blue",
        icon_name: "fingerprint",
        color: Color32::from_rgb(0x37, 0xad, 0xff),
        icon: 0,
    },
    Container {
        id: 2,
        name: "Work",
        color_name: "orange",
        icon_name: "briefcase",
        color: Color32::from_rgb(0xff, 0x9f, 0x00),
        icon: 1,
    },
    Container {
        id: 3,
        name: "Banking",
        color_name: "green",
        icon_name: "dollar",
        color: Color32::from_rgb(0x51, 0xcd, 0x00),
        icon: 2,
    },
    Container {
        id: 4,
        name: "Shopping",
        color_name: "pink",
        icon_name: "cart",
        color: Color32::from_rgb(0xff, 0x4b, 0xda),
        icon: 3,
    },
];

pub(crate) fn container(id: u32) -> Option<&'static Container> {
    CONTAINERS.iter().find(|container| container.id == id)
}

fn enabled() -> bool {
    servo::pref!(shell_containers_enabled)
}

/// The icons, rasterized once per egui context.
fn icons(ui: &Ui) -> Vec<TextureHandle> {
    let ctx = ui.ctx().clone();
    ctx.data_mut(|data| {
        data.get_temp_mut_or_insert_with(Id::new("container-icons"), || {
            vec![
                rasterize(
                    &ctx,
                    "container-fingerprint",
                    include_bytes!("../../../resources/ui-icons/container-fingerprint.svg"),
                ),
                rasterize(
                    &ctx,
                    "container-briefcase",
                    include_bytes!("../../../resources/ui-icons/container-briefcase.svg"),
                ),
                rasterize(
                    &ctx,
                    "container-dollar",
                    include_bytes!("../../../resources/ui-icons/container-dollar.svg"),
                ),
                rasterize(
                    &ctx,
                    "container-cart",
                    include_bytes!("../../../resources/ui-icons/container-cart.svg"),
                ),
            ]
        })
        .clone()
    })
}

/// The coloured line along the bottom of a container tab (Firefox's `.tab-context-line`).
pub(crate) fn paint_tab_line(ui: &Ui, tab: Rect, webview: Option<&WebView>) {
    let Some(container) = webview.and_then(|webview| container(webview.user_context_id())) else {
        return;
    };
    let line = Rect::from_min_max(
        pos2(tab.left() + 10.0, tab.bottom() - 3.0),
        pos2(tab.right() - 10.0, tab.bottom() - 1.0),
    );
    ui.painter().rect_filled(line, 1.0, container.color);
}

/// One menu entry per container (and "No Container"); picking one opens `url`, or the new tab
/// page, in a tab of that container.
pub(crate) fn container_items(ui: &mut Ui, window: &ServoShellWindow, url: Option<&Url>) {
    let icons = icons(ui);
    let entry = |ui: &mut Ui, id: u32, label: &str, icon: Option<(&TextureHandle, Color32)>| {
        let button = match icon {
            Some((texture, tint)) => Button::image_and_text(
                Image::new(texture)
                    .fit_to_exact_size(vec2(16.0, 16.0))
                    .tint(tint),
                label,
            ),
            None => Button::new(label),
        };
        if ui
            .add(
                button
                    .frame_when_inactive(false)
                    .min_size(vec2(ui.available_width(), 28.0)),
            )
            .clicked()
        {
            window.queue_user_interface_command(UserInterfaceCommand::NewContainerTab(
                id,
                url.cloned(),
            ));
            ui.close();
        }
    };
    entry(ui, 0, "No Container", None);
    ui.separator();
    for container in &CONTAINERS {
        entry(
            ui,
            container.id,
            container.name,
            Some((&icons[container.icon], container.color)),
        );
    }
}

/// "New Container Tab ▸" for the ☰ menu and the tab context menu.
pub(crate) fn new_container_tab_menu(ui: &mut Ui, window: &ServoShellWindow) {
    if !enabled() || window.is_private() {
        return;
    }
    ui.menu_button("New Container Tab", |ui| {
        ui.set_min_width(200.0);
        container_items(ui, window, None);
    });
}

/// "Reopen in Container ▸" for the tab context menu.
pub(crate) fn reopen_in_container_menu(ui: &mut Ui, window: &ServoShellWindow, url: Option<&Url>) {
    if !enabled() || window.is_private() || url.is_none() {
        return;
    }
    ui.menu_button("Reopen in Container", |ui| {
        ui.set_min_width(200.0);
        container_items(ui, window, url);
    });
}

/// The container menu of the new tab button: on right click, or after holding it for half a
/// second, as in Firefox. Returns whether the press was a long press, so it opens no tab.
pub(crate) fn new_tab_button_menu(response: &egui::Response, window: &ServoShellWindow) -> bool {
    if !enabled() || window.is_private() {
        return false;
    }
    let ctx = &response.ctx;
    let long_press_id = response.id.with("long-press");
    let held = response.is_pointer_button_down_on()
        && ctx.input(|input| {
            input
                .pointer
                .press_start_time()
                .is_some_and(|start| input.time - start > 0.5)
        });
    let long_pressed = held || ctx.data(|data| data.get_temp(long_press_id).unwrap_or(false));
    if response.is_pointer_button_down_on() {
        ctx.data_mut(|data| data.insert_temp(long_press_id, long_pressed));
        if !long_pressed {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
    } else {
        ctx.data_mut(|data| data.remove::<bool>(long_press_id));
    }
    let open = response.secondary_clicked() || held;
    egui::Popup::menu(response)
        .open_memory(open.then_some(egui::SetOpenCommand::Bool(true)))
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .width(200.0)
        .show(|ui| container_items(ui, window, None));
    long_pressed
}
