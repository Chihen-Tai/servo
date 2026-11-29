/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Contains files specific to the servoshell app for Desktop systems.

mod accelerated_gl_media;
pub(crate) mod app;
pub(crate) mod cli;
pub(crate) mod dialog;
#[cfg(target_os = "macos")]
mod display_link;
mod downloads;
pub(crate) mod event_loop;
mod exit_signals;
pub(crate) mod extensions_ui;
mod findbar;
#[cfg(feature = "gamepad")]
pub(crate) mod gamepad;
pub mod geometry;
mod chrome;
pub(crate) mod containers;
mod gui;
mod icons;
mod places_ui;
mod reader_ui;
pub(crate) mod headed_window;
mod headless_window;
mod keyutils;
mod menubar;
#[cfg(target_os = "macos")]
mod menubar_macos;
mod protocols;
pub(crate) mod tracing;
mod update;
mod webview_widget;
#[cfg(feature = "webxr")]
mod webxr;
