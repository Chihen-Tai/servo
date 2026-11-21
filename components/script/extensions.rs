/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! WebExtensions in script: the bridge between extension contexts and the embedder's
//! extension host, and content scripts running in per-extension sandboxes ("isolated
//! worlds", see `script_bindings::sandbox`).
//!
//! The embedder supplies the API shim (JS) and the content-script registry through
//! `embedder_traits::extensions`. With no extension enabled every hook here returns after one
//! registry check.

#![allow(unsafe_code)]

use std::ptr::NonNull;

use embedder_traits::EmbedderMsg;
use embedder_traits::extensions::{
    self, ADDONS_PAGE_ID, ADDONS_PAGE_URL, ExtensionCommand, ExtensionContent, ExtensionRuntime,
    ExtensionSender, RunAt,
};
use js::context::JSContext;
use js::conversions::{ToJSValConvertible, jsstr_to_string};
use js::jsapi::{
    CallArgs, GetFunctionNativeReserved, HandleValueArray, Heap, JS_GetFunctionObject, JSContext as RawJSContext,
    JSObject, SetFunctionNativeReserved,
};
use js::jsval::{BooleanValue, JSVal, ObjectValue, UndefinedValue};
use js::panic::maybe_resume_unwind;
use js::realm::AutoRealm;
use js::rust::wrappers2::{Call, Compile1, JS_ExecuteScript, NewFunctionWithReserved};
use js::rust::{
    HandleObject, HandleValue, MutableHandleValue, ToString,
    transform_str_to_source_text,
};
use script_bindings::reflector::DomObject;
use script_bindings::sandbox::create_sandbox_global;
use script_bindings::settings_stack::run_a_script;
use servo_arc::Arc as ServoArc;
use style::media_queries::MediaList;
use style::shared_lock::SharedRwLock;
use style::stylesheets::{AllowImportRules, Origin, Stylesheet, UrlExtraData};

use crate::DomTypeHolder;
use crate::dom::bindings::codegen::Bindings::DocumentBinding::{
    DocumentReadyState,
};
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::error::take_and_report_pending_exception_for_api;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::document::Document;
use crate::dom::globalscope::GlobalScope;
use crate::dom::window::Window;
use crate::scripting::script_execution::{ScriptOptions, fill_compile_options};

#[derive(Default, JSTraceable, MallocSizeOf)]
pub(crate) struct ExtensionState {
    worlds: Vec<Box<ExtensionWorld>>,
    #[no_trace]
    #[ignore_malloc_size_of = "shared with layout"]
    stylesheets: Vec<(String, String, ServoArc<Stylesheet>)>,
    /// Content scripts up to this stage have run: 0 none, 1 start, 2 end, 3 idle.
    stage: u8,
    /// The document `stage` is about (its address, for identity only): a frame's initial
    /// about:blank and the document that replaces it share one Window.
    stage_document: usize,
}

#[derive(JSTraceable, MallocSizeOf)]
pub(crate) struct ExtensionWorld {
    ext_id: String,
    /// The main world of an extension page (or the add-ons page), not a content script.
    page: bool,
    #[ignore_malloc_size_of = "JS object"]
    global: Heap<*mut JSObject>,
    #[ignore_malloc_size_of = "JS value"]
    receive: Heap<JSVal>,
}

const SLOT_EXT_ID: usize = 0;
const SLOT_PAGE: usize = 1;

/// Called once a document object is initialized, before parsing starts: installs the API in
/// extension pages and the add-ons page.
pub(crate) fn document_start(cx: &mut JSContext, document: &Document) {
    let Some(runtime) = extensions::extension_runtime() else {
        return;
    };
    let window = document.window();
    let url = document.url();
    if extensions::is_extension_scheme(url.scheme()) {
        if let Some(extension) = runtime
            .extensions
            .iter()
            .find(|extension| Some(extension.host.as_str()) == url.host_str())
        {
            rooted!(&in(cx) let global = window.reflector().get_jsobject().get());
            install_world(
                cx,
                window,
                global.handle(),
                &runtime,
                &extension.id,
                &extension.init,
                "page",
            );
        }
    } else if url.as_str() == ADDONS_PAGE_URL {
        rooted!(&in(cx) let global = window.reflector().get_jsobject().get());
        install_world(cx, window, global.handle(), &runtime, ADDONS_PAGE_ID, "{}", "addons");
    }
}

/// The document element was inserted: `document_start` content scripts run now, as in
/// Chromium, so they can rely on `document.documentElement`.
pub(crate) fn document_element_inserted(cx: &mut JSContext, document: &Document) {
    if !document.has_browsing_context() {
        return;
    }
    if let Some(runtime) = extensions::extension_runtime() {
        run_content_scripts(cx, document, &runtime, 1);
    }
}

/// Called when the document's readiness changes: content scripts with `run_at`
/// `document_end` run at "interactive", `document_idle` at "complete".
pub(crate) fn document_readiness_changed(
    cx: &mut JSContext,
    document: &Document,
    state: DocumentReadyState,
) {
    let Some(runtime) = extensions::extension_runtime() else {
        return;
    };
    let stage = match state {
        DocumentReadyState::Interactive => 2,
        DocumentReadyState::Complete => 3,
        DocumentReadyState::Loading => return,
    };
    run_content_scripts(cx, document, &runtime, stage);
}

/// Run the content scripts of every stage up to `stage` that has not run yet, in order.
fn run_content_scripts(
    cx: &mut JSContext,
    document: &Document,
    runtime: &ExtensionRuntime,
    stage: u8,
) {
    loop {
        let next = {
            let mut state = document.window().extension_state().borrow_mut();
            let this_document = document as *const Document as usize;
            if state.stage_document != this_document {
                state.stage_document = this_document;
                state.stage = 0;
            }
            if state.stage >= stage {
                return;
            }
            state.stage += 1;
            state.stage
        };
        run_stage(cx, document, runtime, next);
    }
}

fn run_stage(cx: &mut JSContext, document: &Document, runtime: &ExtensionRuntime, stage: u8) {
    let window = document.window();
    let run_at = match stage {
        1 => RunAt::DocumentStart,
        2 => RunAt::DocumentEnd,
        _ => RunAt::DocumentIdle,
    };
    let url = document.url();
    let match_url = if matches!(url.as_str(), "about:blank" | "about:srcdoc") {
        match parent_url(window) {
            Some(url) => url,
            None => return,
        }
    } else {
        url.clone()
    };
    let top_level = window.is_top_level();
    for extension in &runtime.extensions {
        for script in &extension.content_scripts {
            if (!top_level && !script.all_frames) ||
                (match_url != url && !script.match_about_blank) ||
                !script.filter.matches(match_url.as_url())
            {
                continue;
            }
            // Stylesheets go in before any content is parsed, whatever `run_at` says.
            if stage == 1 {
                for css in &script.css {
                    insert_css(cx, window, &extension.id, css);
                }
            }
            if script.run_at != run_at || script.js.is_empty() {
                continue;
            }
            rooted!(&in(cx) let mut global = std::ptr::null_mut::<JSObject>());
            if script.main_world {
                global.set(window.reflector().get_jsobject().get());
            } else {
                match content_world(cx, window, runtime, extension) {
                    Some(sandbox) => global.set(sandbox),
                    None => continue,
                }
            }
            for (name, source) in &script.js {
                rooted!(&in(cx) let mut rval = UndefinedValue());
                let _ = evaluate(cx, window, global.handle(), source, name, rval.handle_mut());
            }
        }
    }
}

fn parent_url(window: &Window) -> Option<servo_url::ServoUrl> {
    let proxy = window.window_proxy();
    let parent = proxy.parent()?;
    Some(parent.document()?.url())
}

/// The content-script sandbox of `extension` in `window`, created on first use.
fn content_world(
    cx: &mut JSContext,
    window: &Window,
    runtime: &ExtensionRuntime,
    extension: &ExtensionContent,
) -> Option<*mut JSObject> {
    if let Some(global) = world(window, &extension.id, false).map(|(global, _)| global) {
        return Some(global);
    }
    rooted!(&in(cx) let window_global = window.reflector().get_jsobject().get());
    rooted!(&in(cx) let mut sandbox = std::ptr::null_mut::<JSObject>());
    let origin = window.Document().origin().clone();
    unsafe {
        create_sandbox_global::<DomTypeHolder>(
            cx,
            window_global.handle(),
            &origin,
            sandbox.handle_mut(),
        )
    };
    install_world(
        cx,
        window,
        sandbox.handle(),
        runtime,
        &extension.id,
        &extension.init,
        "content",
    );
    world(window, &extension.id, false).map(|(global, _)| global)
}

/// The global object and receive function of an existing world.
fn world(window: &Window, ext_id: &str, page: bool) -> Option<(*mut JSObject, JSVal)> {
    window
        .extension_state()
        .borrow()
        .worlds
        .iter()
        .find(|world| world.ext_id == ext_id && world.page == page)
        .map(|world| (world.global.get(), world.receive.get()))
}

/// Run the API shim in `global` and remember the function it returns.
fn install_world(
    cx: &mut JSContext,
    window: &Window,
    global: HandleObject,
    runtime: &ExtensionRuntime,
    ext_id: &str,
    init: &str,
    kind: &str,
) {
    let page = kind != "content";
    rooted!(&in(cx) let mut shim = UndefinedValue());
    if evaluate(cx, window, global, &runtime.shim, "ferrate-extension-api.js", shim.handle_mut())
        .is_err()
    {
        return;
    }
    rooted!(&in(cx) let mut receive = UndefinedValue());
    let ok = run_a_script::<DomTypeHolder, _, _>(cx, window.as_global_scope(), |cx| {
        let mut realm = AutoRealm::new_from_handle(cx, global);
        let cx = &mut *realm;
        unsafe {
            let send = NewFunctionWithReserved(cx, Some(send_to_host), 1, 0, c"send".as_ptr());
            assert!(!send.is_null());
            rooted!(&in(cx) let send = JS_GetFunctionObject(send));
            rooted!(&in(cx) let mut id = UndefinedValue());
            ext_id.to_jsval(cx, id.handle_mut());
            SetFunctionNativeReserved(send.get(), SLOT_EXT_ID, &id.get());
            SetFunctionNativeReserved(send.get(), SLOT_PAGE, &BooleanValue(page));

            rooted_vec!(let mut args);
            args.push(ObjectValue(send.get()));
            rooted!(&in(cx) let mut value = UndefinedValue());
            init.to_jsval(cx, value.handle_mut());
            args.push(value.get());
            kind.to_jsval(cx, value.handle_mut());
            args.push(value.get());
            if page {
                // Extension pages also get `importScript(source, url)` for the service-worker
                // `importScripts` shim: an inserted inline script would be refused by the
                // extension's CSP.
                let run = NewFunctionWithReserved(cx, Some(import_script), 2, 0, c"importScript".as_ptr());
                assert!(!run.is_null());
                args.push(ObjectValue(JS_GetFunctionObject(run)));
            }
            let args = HandleValueArray::from(&args);
            rooted!(&in(cx) let this = UndefinedValue());
            let ok = Call(cx, this.handle(), shim.handle(), &args, receive.handle_mut());
            if !ok {
                let mut realm = js::realm::CurrentRealm::assert(cx);
                take_and_report_pending_exception_for_api(&mut realm);
            }
            maybe_resume_unwind();
            ok
        }
    });
    if !ok {
        return;
    }
    let world = Box::new(ExtensionWorld {
        ext_id: ext_id.to_owned(),
        page,
        global: Heap::default(),
        receive: Heap::default(),
    });
    world.global.set(global.get());
    world.receive.set(receive.get());
    window.extension_state().borrow_mut().worlds.push(world);
}

/// Evaluate `code` as a classic script in `global`'s realm, with `window` as the settings
/// object.
fn evaluate(
    cx: &mut JSContext,
    window: &Window,
    global: HandleObject,
    code: &str,
    filename: &str,
    rval: MutableHandleValue,
) -> Result<(), String> {
    run_a_script::<DomTypeHolder, _, _>(cx, window.as_global_scope(), |cx| {
        let mut realm = AutoRealm::new_from_handle(cx, global);
        let cx = &mut realm.current_realm();
        let options = fill_compile_options(cx, filename, ScriptOptions::ReturnsAValue, None, 1);
        let mut source = transform_str_to_source_text(code);
        rooted!(&in(cx) let script = unsafe { Compile1(cx, options.ptr, &mut source) });
        if script.is_null() {
            let error = take_and_report_pending_exception_for_api(cx);
            return Err(error.map(|error| error.message).unwrap_or_default());
        }
        if unsafe { !JS_ExecuteScript(cx, script.handle(), rval) } {
            let error = take_and_report_pending_exception_for_api(cx);
            return Err(error.map(|error| error.message).unwrap_or_default());
        }
        maybe_resume_unwind();
        Ok(())
    })
}

/// `importScript(source, url)`: run `source` as a classic script of this extension page's
/// global. Only same-origin URLs, as `importScripts` in a service worker allows; the shim
/// fetches the source itself and never lets page code pass one in.
unsafe extern "C" fn import_script(cx: *mut RawJSContext, argc: u32, vp: *mut JSVal) -> bool {
    let mut cx = unsafe { JSContext::from_ptr(NonNull::new(cx).unwrap()) };
    let cx = &mut cx;
    let args = unsafe { CallArgs::from_vp(vp, argc) };
    let callee = args.callee();
    let (source, url) = unsafe {
        let mut strings = [String::new(), String::new()];
        for (i, string) in strings.iter_mut().enumerate() {
            let value = HandleValue::from_raw(args.get(i as u32));
            let Some(js) = NonNull::new(ToString(cx, value)) else {
                return false;
            };
            *string = jsstr_to_string(cx, js);
        }
        let [source, url] = strings;
        (source, url)
    };
    args.rval().set(UndefinedValue());
    let global = unsafe { GlobalScope::from_object(callee) };
    let Some(window) = global.downcast::<Window>() else {
        return true;
    };
    let same_origin = servo_url::ServoUrl::parse(&url)
        .is_ok_and(|url| url.scheme() == window.get_url().scheme() && url.host_str() == window.get_url().host_str());
    if !same_origin {
        return true;
    }
    rooted!(&in(cx) let global_object = window.reflector().get_jsobject().get());
    rooted!(&in(cx) let mut rval = UndefinedValue());
    let _ = evaluate(cx, window, global_object.handle(), &source, &url, rval.handle_mut());
    true
}

/// `send(payload)`, given to the shim of each world: forwards `payload` to the embedder with
/// the sender identity script knows, never one the caller supplies.
unsafe extern "C" fn send_to_host(cx: *mut RawJSContext, argc: u32, vp: *mut JSVal) -> bool {
    let mut cx = unsafe { JSContext::from_ptr(NonNull::new(cx).unwrap()) };
    let cx = &mut cx;
    let args = unsafe { CallArgs::from_vp(vp, argc) };
    let callee = args.callee();
    let (ext_id, page, payload) = unsafe {
        let id = *GetFunctionNativeReserved(callee, SLOT_EXT_ID);
        let page = (*GetFunctionNativeReserved(callee, SLOT_PAGE)).to_boolean();
        let Some(id) = NonNull::new(id.to_string()) else {
            return false;
        };
        let ext_id = jsstr_to_string(cx, id);
        let value = HandleValue::from_raw(args.get(0));
        let Some(payload) = NonNull::new(ToString(cx, value)) else {
            return false;
        };
        (ext_id, page, jsstr_to_string(cx, payload))
    };
    let global = unsafe { GlobalScope::from_object(callee) };
    if let Some(window) = global.downcast::<Window>() {
        send_as_world(window, ext_id, page, payload);
    }
    args.rval().set(UndefinedValue());
    true
}

fn send_as_world(window: &Window, ext_id: String, page: bool, payload: String) {
    let sender = ExtensionSender {
        ext_id,
        page,
        frame: window.window_proxy().browsing_context_id(),
        top_level: window.is_top_level(),
        url: window.get_url(),
    };
    window.send_to_embedder(EmbedderMsg::ExtensionMessage(
        window.webview_id(),
        sender,
        payload,
    ));
}

/// Handle a command from the embedder for this window's document.
pub(crate) fn handle_command(cx: &mut JSContext, window: &Window, command: ExtensionCommand) {
    let Some(runtime) = extensions::extension_runtime() else {
        return;
    };
    match command {
        ExtensionCommand::Deliver {
            ext_id,
            page,
            payload,
            if_absent,
        } => {
            if world(window, &ext_id, page).is_none() {
                if let Some(reply) = if_absent {
                    send_as_world(window, ext_id, page, reply);
                }
                return;
            }
            rooted!(&in(cx) let extra = UndefinedValue());
            deliver(cx, window, &ext_id, page, &payload, extra.handle());
        },
        ExtensionCommand::Execute {
            ext_id,
            main_world,
            code,
            request_id,
        } => {
            let Some(extension) = runtime.extensions.iter().find(|e| e.id == ext_id) else {
                return;
            };
            let Some(sandbox) = content_world(cx, window, &runtime, extension) else {
                return;
            };
            rooted!(&in(cx) let mut global = sandbox);
            if main_world {
                global.set(window.reflector().get_jsobject().get());
            }
            rooted!(&in(cx) let mut rval = UndefinedValue());
            let error = evaluate(
                cx,
                window,
                global.handle(),
                &code,
                "extension-script",
                rval.handle_mut(),
            )
            .err();
            let payload = serde_json::json!({
                "type": "executed",
                "requestId": request_id,
                "error": error,
                "frameUrl": window.get_url().as_str(),
            });
            deliver(cx, window, &ext_id, false, &payload.to_string(), rval.handle());
        },
        ExtensionCommand::InsertCss { ext_id, css, .. } => insert_css(cx, window, &ext_id, &css),
        ExtensionCommand::RemoveCss { ext_id, css } => {
            let document = window.Document();
            let removed: Vec<_> = {
                let mut state = window.extension_state().borrow_mut();
                let (removed, kept) = std::mem::take(&mut state.stylesheets)
                    .into_iter()
                    .partition(|(id, source, _)| *id == ext_id && *source == css);
                state.stylesheets = kept;
                removed
            };
            for (_, _, sheet) in removed {
                document.remove_stylesheet_from_stylist(&sheet);
            }
            document.invalidate_stylesheets(cx.no_gc());
        },
    }
}

/// Call the receive function of a world with `(payload, extra)`.
fn deliver(
    cx: &mut JSContext,
    window: &Window,
    ext_id: &str,
    page: bool,
    payload: &str,
    extra: HandleValue,
) {
    let Some((global, receive)) = world(window, ext_id, page) else {
        return;
    };
    rooted!(&in(cx) let global = global);
    rooted!(&in(cx) let receive = receive);
    run_a_script::<DomTypeHolder, _, _>(cx, window.as_global_scope(), |cx| {
        let mut realm = AutoRealm::new_from_handle(cx, global.handle());
        let cx = &mut *realm;
        rooted_vec!(let mut args);
        rooted!(&in(cx) let mut value = UndefinedValue());
        payload.to_jsval(cx, value.handle_mut());
        args.push(value.get());
        args.push(extra.get());
        let args = HandleValueArray::from(&args);
        rooted!(&in(cx) let this = UndefinedValue());
        rooted!(&in(cx) let mut rval = UndefinedValue());
        if unsafe { !Call(cx, this.handle(), receive.handle(), &args, rval.handle_mut()) } {
            let mut realm = js::realm::CurrentRealm::assert(cx);
            take_and_report_pending_exception_for_api(&mut realm);
        }
        maybe_resume_unwind();
    });
}

// ponytail: injected CSS is author-origin (Chrome's `cssOrigin: "author"` default) for both
// origins; user-origin sheets need the script thread's UA/user lock threaded through here.
fn insert_css(cx: &mut JSContext, window: &Window, ext_id: &str, css: &str) {
    let document = window.Document();
    let lock: SharedRwLock = document.style_shared_author_lock().clone();
    let sheet = ServoArc::new(Stylesheet::from_str(
        css,
        UrlExtraData(document.url().get_arc()),
        Origin::Author,
        ServoArc::new(lock.wrap(MediaList::empty())),
        lock,
        None,
        None,
        document.quirks_mode(),
        AllowImportRules::Yes,
    ));
    document.add_stylesheet_to_stylist(sheet.clone(), None);
    document.invalidate_stylesheets(cx.no_gc());
    window.extension_state().borrow_mut().stylesheets.push((
        ext_id.to_owned(),
        css.to_owned(),
        sheet,
    ));
}
