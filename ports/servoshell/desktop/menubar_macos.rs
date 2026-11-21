/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The menu bar model of `menubar.rs` as the macOS system menu bar.
//!
//! Menus that depend on state are rebuilt in `menuNeedsUpdate:` when they open. AppKit does
//! not call it before matching key equivalents, and a disabled item still takes its key, so
//! items with a shortcut are enabled again whenever their menu is closed. A key equivalent
//! that AppKit matches is sent on to the window as the key event it was, so the window's own
//! key handling (egui, the page, `handle_intercepted_key_bindings`) stays the one place that
//! handles keys, with or without the menu.

use std::cell::{OnceCell, RefCell};
use std::rc::Weak;

use keyboard_types::{Modifiers, NamedKey};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{ClassType, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSEvent, NSEventModifierFlags, NSEventType, NSMenu, NSMenuDelegate, NSMenuItem,
    NSWindowStyleMask,
};
use objc2_foundation::{MainThreadMarker, NSPoint, NSString};

use super::menubar::{self, Action, Command, Entry, MenuState, Shortcut, ShortcutKey};
use crate::running_app_state::RunningAppState;

define_class!(
    // SAFETY: NSObject has no subclassing requirements and MenuTarget does not implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "FerrateMenuTarget"]
    struct MenuTarget;

    impl MenuTarget {
        #[unsafe(method(menuAction:))]
        fn menu_action(&self, sender: &NSMenuItem) {
            on_action(sender);
        }

        #[unsafe(method(setMainMenu:))]
        fn set_main_menu(&self, menu: &NSMenu) {
            let start = std::time::Instant::now();
            NSApplication::sharedApplication(MainThreadMarker::from(self)).setMainMenu(Some(menu));
            if std::env::var_os("FERRATE_DUMP_MENUBAR").is_some() {
                eprintln!("menubar: set in {:?}", start.elapsed());
                dump(menu, 0);
            }
        }

        #[unsafe(method(postSelfTestKeys:))]
        fn post_self_test_keys(&self, _sender: Option<&AnyObject>) {
            post_keys(MainThreadMarker::from(self));
        }
    }

    unsafe impl NSObjectProtocol for MenuTarget {}

    unsafe impl NSMenuDelegate for MenuTarget {
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, menu: &NSMenu) {
            refresh(menu);
        }

        #[unsafe(method(menuDidClose:))]
        fn menu_did_close(&self, menu: &NSMenu) {
            enable_shortcuts(menu);
        }
    }
);

struct Installed {
    target: Retained<MenuTarget>,
    state: Weak<RunningAppState>,
    /// The submenu of each model menu, in model order.
    menus: Vec<Retained<NSMenu>>,
    /// The action of each item, by menu and then by the low bits of the item's tag.
    actions: RefCell<Vec<Vec<Action>>>,
}

thread_local! {
    static INSTALLED: OnceCell<Installed> = const { OnceCell::new() };
}

/// Menus with nothing that depends on state are built once, so AppKit's own additions (the
/// window list in the Window menu) stay.
fn is_static(title: &str) -> bool {
    matches!(title, "Ferrate" | "Window" | "Help")
}

pub(crate) fn install(state: Weak<RunningAppState>) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let start = std::time::Instant::now();
    let app = NSApplication::sharedApplication(mtm);
    let target: Retained<MenuTarget> =
        unsafe { msg_send![super(MenuTarget::alloc(mtm).set_ivars(())), init] };
    let bar = NSMenu::new(mtm);
    let mut menus = Vec::new();
    for model in menubar::menus() {
        let title = NSString::from_str(model.title);
        let menu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &title);
        if is_static(model.title) {
            match model.title {
                "Window" => app.setWindowsMenu(Some(&menu)),
                "Help" => app.setHelpMenu(Some(&menu)),
                _ => {},
            }
        } else {
            menu.setAutoenablesItems(false);
            menu.setDelegate(Some(ProtocolObject::from_ref(&*target)));
        }
        let item = NSMenuItem::new(mtm);
        item.setTitle(&title);
        item.setSubmenu(Some(&menu));
        bar.addItem(&item);
        menus.push(menu);
    }
    let installed = Installed {
        target,
        state,
        actions: RefCell::new(vec![Vec::new(); menus.len()]),
        menus,
    };
    // Fill every menu now, so key equivalents work before a menu was ever opened.
    for index in 0..installed.menus.len() {
        rebuild(&installed, index, &MenuState::default());
        enable_shortcuts(&installed.menus[index]);
    }
    // AppKit spends several milliseconds adding its own Edit menu items when the menu bar is
    // set, so do it on the next run loop turn, after the first window and page are on their way.
    let _: () = unsafe {
        msg_send![&installed.target, performSelector: sel!(setMainMenu:),
            withObject: &*bar, afterDelay: 0.0f64]
    };
    INSTALLED.with(|cell| {
        let _ = cell.set(installed);
    });
    if std::env::var_os("FERRATE_DUMP_MENUBAR").is_some() {
        eprintln!("menubar: built in {:?}", start.elapsed());
    }
    if let Ok(test) = std::env::var("FERRATE_MENUBAR_SELFTEST") {
        let delay: f64 = test
            .split(':')
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or(5.0);
        INSTALLED.with(|cell| {
            if let Some(installed) = cell.get() {
                let _: () = unsafe {
                    msg_send![&installed.target, performSelector: sel!(postSelfTestKeys:),
                        withObject: std::ptr::null::<AnyObject>(), afterDelay: delay]
                };
            }
        });
    }
}

/// `FERRATE_MENUBAR_SELFTEST=<seconds>:cmd+c,cmd+shift+h,…` posts these key presses to the
/// application's own event queue, the first after the delay and then one per second, so they
/// take the same route as typed keys: `sendEvent:`, the menu's key equivalents, then the key
/// window. For tests without OS key injection.
fn post_keys(mtm: MainThreadMarker) {
    thread_local! {
        static NEXT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }
    let app = NSApplication::sharedApplication(mtm);
    let test = std::env::var("FERRATE_MENUBAR_SELFTEST").unwrap_or_default();
    let chords = test
        .split_once(':')
        .map_or(test.as_str(), |(_, chords)| chords);
    let chords: Vec<&str> = chords
        .split(',')
        .filter(|chord| !chord.is_empty())
        .collect();
    let index = NEXT.replace(NEXT.get() + 1);
    if index + 1 < chords.len() {
        INSTALLED.with(|cell| {
            if let Some(installed) = cell.get() {
                let _: () = unsafe {
                    msg_send![&installed.target, performSelector: sel!(postSelfTestKeys:),
                        withObject: std::ptr::null::<AnyObject>(), afterDelay: 1.0f64]
                };
            }
        });
    }
    let Some(window) = app.keyWindow() else {
        eprintln!("menubar self-test: no key window");
        return;
    };
    if let Some(chord) = chords.get(index).copied() {
        let mut flags = NSEventModifierFlags::empty();
        let mut key = "";
        for part in chord.split('+') {
            match part {
                "cmd" => flags |= NSEventModifierFlags::Command,
                "shift" => flags |= NSEventModifierFlags::Shift,
                "alt" => flags |= NSEventModifierFlags::Option,
                "ctrl" => flags |= NSEventModifierFlags::Control,
                other => key = other,
            }
        }
        // ANSI virtual key codes, for winit's physical key.
        let code: u16 = match key {
            "a" => 0,
            "s" => 1,
            "d" => 2,
            "f" => 3,
            "h" => 4,
            "g" => 5,
            "z" => 6,
            "x" => 7,
            "c" => 8,
            "v" => 9,
            "w" => 13,
            "r" => 15,
            "t" => 17,
            "o" => 31,
            "l" => 37,
            "n" => 45,
            "m" => 46,
            "[" => 33,
            "]" => 30,
            "," => 43,
            _ => {
                eprintln!("menubar self-test: unknown key {key}");
                return;
            },
        };
        let text = NSString::from_str(&if flags.contains(NSEventModifierFlags::Shift) {
            key.to_uppercase()
        } else {
            key.to_owned()
        });
        for kind in [NSEventType::KeyDown, NSEventType::KeyUp] {
            let event: Option<Retained<NSEvent>> = unsafe {
                msg_send![NSEvent::class(), keyEventWithType: kind, location: NSPoint::ZERO,
                    modifierFlags: flags, timestamp: 0.0f64, windowNumber: window.windowNumber(),
                    context: std::ptr::null::<AnyObject>(), characters: &*text,
                    charactersIgnoringModifiers: &*text, isARepeat: false, keyCode: code]
            };
            if let Some(event) = event {
                app.postEvent_atStart(&event, false);
            }
        }
        eprintln!("menubar self-test: posted {chord}");
    }
}

fn dump(menu: &NSMenu, depth: usize) {
    for item in menu.itemArray().iter() {
        if item.isSeparatorItem() {
            eprintln!("{:indent$}---", "", indent = depth * 2);
            continue;
        }
        let key = item.keyEquivalent().to_string();
        let flags = item.keyEquivalentModifierMask();
        let shortcut = if key.is_empty() {
            String::new()
        } else {
            let mut text = String::from("  [");
            for (flag, symbol) in [
                (NSEventModifierFlags::Control, "⌃"),
                (NSEventModifierFlags::Option, "⌥"),
                (NSEventModifierFlags::Shift, "⇧"),
                (NSEventModifierFlags::Command, "⌘"),
            ] {
                if flags.contains(flag) {
                    text.push_str(symbol);
                }
            }
            text.push_str(&key.to_uppercase());
            text.push(']');
            text
        };
        let enabled = if item.isEnabled() { "" } else { "  (disabled)" };
        eprintln!(
            "{:indent$}{}{shortcut}{enabled}",
            "",
            item.title(),
            indent = depth * 2
        );
        if let Some(submenu) = item.submenu() {
            dump(&submenu, depth + 1);
        }
    }
}

fn refresh(menu: &NSMenu) {
    INSTALLED.with(|cell| {
        let Some(installed) = cell.get() else {
            return;
        };
        let Some(index) = installed
            .menus
            .iter()
            .position(|candidate| std::ptr::eq(&**candidate, menu))
        else {
            return;
        };
        let Some(state) = installed.state.upgrade() else {
            return;
        };
        let window = state
            .focused_window()
            .or_else(|| state.windows().first().cloned());
        rebuild(installed, index, &MenuState::capture(window.as_deref()));
    });
}

fn enable_shortcuts(menu: &NSMenu) {
    for item in menu.itemArray().iter() {
        if !item.keyEquivalent().is_empty() {
            item.setEnabled(true);
        }
        if let Some(submenu) = item.submenu() {
            enable_shortcuts(&submenu);
        }
    }
}

fn rebuild(installed: &Installed, index: usize, state: &MenuState) {
    let menu = &installed.menus[index];
    menu.removeAllItems();
    let mut actions = Vec::new();
    add_entries(
        installed,
        menu,
        &menubar::menus()[index].entries,
        index,
        state,
        &mut actions,
    );
    installed.actions.borrow_mut()[index] = actions;
}

fn add_entries(
    installed: &Installed,
    menu: &NSMenu,
    entries: &[Entry],
    index: usize,
    state: &MenuState,
    actions: &mut Vec<Action>,
) {
    let mtm = MainThreadMarker::from(menu);
    let target_item = |title: &str, action: Action, actions: &mut Vec<Action>| {
        let item = NSMenuItem::new(mtm);
        item.setTitle(&NSString::from_str(title));
        unsafe {
            item.setTarget(Some(&installed.target));
            item.setAction(Some(sel!(menuAction:)));
        }
        item.setTag(((index << 16) | actions.len()) as isize);
        actions.push(action);
        item
    };
    for entry in entries {
        match entry {
            Entry::Item {
                label,
                command,
                shortcut,
            } => {
                let item = match native_action(*command) {
                    Some(selector) => {
                        let item = NSMenuItem::new(mtm);
                        item.setTitle(&NSString::from_str(label));
                        unsafe { item.setAction(Some(selector)) };
                        item
                    },
                    None => target_item(
                        state.label(label, *command),
                        Action::Command(*command),
                        actions,
                    ),
                };
                if *command == Command::FullScreen && key_window_is_full_screen(mtm) {
                    item.setTitle(&NSString::from_str("Exit Full Screen"));
                }
                item.setEnabled(command.enabled(state));
                if let Some(shortcut) = shortcut {
                    set_key_equivalent(&item, shortcut);
                }
                menu.addItem(&item);
            },
            Entry::Separator => menu.addItem(&NSMenuItem::separatorItem(mtm)),
            Entry::Submenu(title, entries) => {
                let title = NSString::from_str(title);
                let submenu = NSMenu::initWithTitle(NSMenu::alloc(mtm), &title);
                submenu.setAutoenablesItems(false);
                add_entries(installed, &submenu, entries, index, state, actions);
                let item = NSMenuItem::new(mtm);
                item.setTitle(&title);
                item.setSubmenu(Some(&submenu));
                menu.addItem(&item);
            },
            Entry::History | Entry::Bookmarks => {
                let list = if matches!(entry, Entry::History) {
                    &state.history
                } else {
                    &state.bookmarks
                };
                if !list.is_empty() {
                    menu.addItem(&NSMenuItem::separatorItem(mtm));
                }
                for place in list {
                    let item = target_item(
                        &super::places_ui::truncate(&place.title),
                        Action::Open(place.url.clone()),
                        actions,
                    );
                    item.setToolTip(Some(&NSString::from_str(&place.url)));
                    menu.addItem(&item);
                }
            },
            Entry::Services => {
                let title = NSString::from_str("Services");
                let services = NSMenu::initWithTitle(NSMenu::alloc(mtm), &title);
                NSApplication::sharedApplication(mtm).setServicesMenu(Some(&services));
                let item = NSMenuItem::new(mtm);
                item.setTitle(&title);
                item.setSubmenu(Some(&services));
                menu.addItem(&item);
            },
        }
    }
}

/// Items AppKit implements: they go to the first responder or the application.
fn native_action(command: Command) -> Option<Sel> {
    Some(match command {
        Command::About => sel!(orderFrontStandardAboutPanel:),
        Command::Hide => sel!(hide:),
        Command::HideOthers => sel!(hideOtherApplications:),
        Command::ShowAll => sel!(unhideAllApplications:),
        Command::Minimize => sel!(performMiniaturize:),
        Command::WindowZoom => sel!(performZoom:),
        Command::BringAllToFront => sel!(arrangeInFront:),
        // Also stops AppKit from adding its own Enter Full Screen item.
        Command::FullScreen => sel!(toggleFullScreen:),
        _ => return None,
    })
}

/// The standard editing actions, for text fields in AppKit panels such as the file dialog.
fn editing_action(command: Command) -> Option<Sel> {
    Some(match command {
        Command::Undo => sel!(undo:),
        Command::Redo => sel!(redo:),
        Command::Cut => sel!(cut:),
        Command::Copy => sel!(copy:),
        Command::Paste => sel!(paste:),
        Command::SelectAll => sel!(selectAll:),
        _ => return None,
    })
}

fn key_window_is_full_screen(mtm: MainThreadMarker) -> bool {
    NSApplication::sharedApplication(mtm)
        .keyWindow()
        .is_some_and(|window| window.styleMask().contains(NSWindowStyleMask::FullScreen))
}

fn set_key_equivalent(item: &NSMenuItem, shortcut: &Shortcut) {
    let key = match shortcut.key {
        ShortcutKey::Char(key) => key.to_ascii_lowercase(),
        ShortcutKey::Named(NamedKey::ArrowLeft) => '\u{F702}',
        ShortcutKey::Named(NamedKey::ArrowRight) => '\u{F703}',
        ShortcutKey::Named(NamedKey::Home) => '\u{F729}',
        ShortcutKey::Named(NamedKey::F11) => '\u{F70E}',
        ShortcutKey::Named(_) => return,
    };
    let mut flags = NSEventModifierFlags::empty();
    for (modifier, flag) in [
        (Modifiers::META, NSEventModifierFlags::Command),
        (Modifiers::SHIFT, NSEventModifierFlags::Shift),
        (Modifiers::ALT, NSEventModifierFlags::Option),
        (Modifiers::CONTROL, NSEventModifierFlags::Control),
    ] {
        if shortcut.modifiers.contains(modifier) {
            flags |= flag;
        }
    }
    item.setKeyEquivalent(&NSString::from_str(&key.to_string()));
    item.setKeyEquivalentModifierMask(flags);
}

fn on_action(sender: &NSMenuItem) {
    let tag = sender.tag() as usize;
    let Some(action) = INSTALLED.with(|cell| {
        let actions = cell.get()?.actions.borrow();
        actions.get(tag >> 16)?.get(tag & 0xFFFF).cloned()
    }) else {
        return;
    };
    let app = NSApplication::sharedApplication(MainThreadMarker::from(sender));

    // A text field of an AppKit panel has focus.
    if let Action::Command(command) = &action
        && let Some(selector) = editing_action(*command)
        && unsafe { app.targetForAction(selector) }.is_some()
    {
        unsafe { app.sendAction_to_from(selector, None, Some(sender.as_ref())) };
        return;
    }

    // AppKit matched a key equivalent before the key reached the window: let the window
    // handle the key as if there were no menu, so egui and the page see it as before.
    if let Some(event) = app.currentEvent()
        && event.r#type() == NSEventType::KeyDown
        && event
            .modifierFlags()
            .contains(NSEventModifierFlags::Command)
        && let Some(key_window) = app.keyWindow()
        && app
            .mainWindow()
            .is_some_and(|main_window| std::ptr::eq(&*main_window, &*key_window))
    {
        key_window.sendEvent(&event);
        return;
    }

    menubar::send(action);
}
