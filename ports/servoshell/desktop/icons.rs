/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Toolbar icons. The SVGs come from Firefox's MPL-2.0 theme sources (see THIRD_PARTY.md) and use
//! `context-fill`, which is rasterized as white so the icon can be tinted with the theme color.

use egui::{ColorImage, Context, TextureHandle, TextureOptions};
use resvg::{tiny_skia, usvg};

macro_rules! icons {
    ($($field:ident => $file:literal),* $(,)?) => {
        pub(crate) struct Icons { $(pub $field: TextureHandle,)* }

        impl Icons {
            pub(crate) fn load(ctx: &Context) -> Self {
                Self { $($field: rasterize(
                    ctx,
                    $file,
                    include_bytes!(concat!("../../../resources/ui-icons/", $file, ".svg")),
                ),)* }
            }
        }
    };
}

icons! {
    back => "back",
    forward => "forward",
    reload => "reload",
    close => "close",
    plus => "plus",
    menu => "menu",
    arrow_down => "arrow-down-12",
    search => "search-glass",
    lock => "security",
    lock_broken => "security-broken",
    shield => "tracking-protection",
    globe => "defaultFavicon",
    page => "page-portrait",
    private => "indicator-private-browsing",
    downloads => "downloads",
    folder => "folder",
    delete => "delete",
    bookmark => "bookmark",
    bookmark_hollow => "bookmark-hollow",
    find_previous => "arrow-up",
    find_next => "arrow-down",
    extensions => "extension",
    extension_generic => "extensionGeneric",
    reader => "reader-mode",
}

/// Pixels per CSS pixel the icons are rendered at; sharp on 2x displays, filtered down on 1x.
const RASTER_SCALE: f32 = 2.0;

pub(crate) fn rasterize(ctx: &Context, name: &str, svg: &[u8]) -> TextureHandle {
    let svg = String::from_utf8_lossy(svg)
        .replace("context-fill-opacity", "1")
        .replace("context-fill", "#fff")
        .replace("context-stroke", "#fff");
    let tree = usvg::Tree::from_str(&svg, &usvg::Options::default()).expect("bundled icon parses");
    let size = tree.size();
    let (width, height) = (
        (size.width() * RASTER_SCALE).ceil() as u32,
        (size.height() * RASTER_SCALE).ceil() as u32,
    );
    let mut pixmap = tiny_skia::Pixmap::new(width, height).expect("icon has a size");
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(RASTER_SCALE, RASTER_SCALE),
        &mut pixmap.as_mut(),
    );
    let image =
        ColorImage::from_rgba_premultiplied([width as usize, height as usize], pixmap.data());
    ctx.load_texture(name, image, TextureOptions::LINEAR)
}
