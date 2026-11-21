/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Globals for extension content scripts ("isolated worlds").
//!
//! A sandbox is a second global object in its own realm, in the same compartment as the
//! page's Window. It has its own standard library (Object, Array, JSON, Promise, ...) and its
//! own global variables, so the page cannot see or tamper with them. Its prototype is the
//! page's Window, so DOM names (`document`, `HTMLElement`, `setTimeout`, ...) resolve to the
//! page's objects. Servo sees the sandbox as that Window: its DOM-object slot points at the
//! same Rust `Window`, so promise jobs, callbacks and DOM methods called with the sandbox as
//! `this` all work. The DOM itself is shared (no Xray-style wrappers).
//!
//! Hardening (ADR-0015 section 6): the sandbox gets its own copies of the Window's IDL members
//! and of EventTarget's methods (defined lazily, on first lookup, by the resolve hook), so a
//! page that replaces `window.fetch` or
//! `EventTarget.prototype.addEventListener` does not reach content scripts; and the page's
//! WindowProxy, whenever DOM code hands it to a sandbox (`window`, `self`, `top`,
//! `event.source`, ...), is replaced by the sandbox itself, so `window.foo = 1` stays private
//! while `window.top === window` and `event.source === window` keep their meaning.

use std::collections::HashMap;
use std::ffi::CStr;
use std::ptr;
use std::ptr::NonNull;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use js::glue::{GetProxyPrivate, JS_GetReservedSlot};
use js::jsapi::{
    GCContext, Handle as RawHandle, IsWindowProxy, JS_DefineFunctions, JS_DefineProperties,
    JS_GlobalObjectTraceHook, JSFunctionSpec, JSPropertySpec,
    JS_ResolveStandardClass, JS_SetReservedSlot, JSCLASS_RESERVED_SLOTS_SHIFT, JSClass,
    JSClassOps, JSContext as RawJSContext, JSObject, JSTracer, OnNewGlobalHookOption,
    PropertyKey,
};
use js::jsval::{ObjectValue, PrivateValue, UndefinedValue};
use js::realm::AutoRealm;
use js::rust::wrappers2::{
    GetScriptedCallerGlobal, JS_FireOnNewGlobalObject, JS_NewGlobalObject, JS_SetPrototype,
};
use js::rust::{HandleObject, MutableHandleObject, RealmOptions, get_object_class};
use js::{JSCLASS_GLOBAL_SLOT_COUNT, JSCLASS_IS_GLOBAL, JSCLASS_RESERVED_SLOTS_MASK};
use servo_url::MutableOrigin;

use crate::DomTypes;
use crate::codegen::GenericBindings::EventTargetBinding::EventTarget_Binding::BindingTables as EventTargetTables;
use crate::codegen::GenericBindings::WindowBinding::Window_Binding::BindingTables as WindowTables;
use crate::codegen::PrototypeList;
use crate::conversions::DOM_OBJECT_SLOT;
use crate::guard::Guard;
use crate::interface::select_compartment;
use crate::principals::ServoJSPrincipals;
use crate::utils::{
    DOM_PROTOTYPE_SLOT, DOMJSClass, JSCLASS_DOM_GLOBAL, ProtoOrIfaceArray, enumerate_global,
    trace_global,
};

/// Reserved slot holding the page's Window global, which keeps it alive as long as the
/// sandbox is: the sandbox's DOM-object slot points at that Window's Rust object.
const WINDOW_SLOT: u32 = JSCLASS_GLOBAL_SLOT_COUNT + 1;
const SLOT_COUNT: u32 = JSCLASS_GLOBAL_SLOT_COUNT + 2;

struct SandboxClass(DOMJSClass);
// SAFETY: the class is immutable after creation; its raw pointers point to statics.
unsafe impl Send for SandboxClass {}
unsafe impl Sync for SandboxClass {}

static CLASS_OPS: JSClassOps = JSClassOps {
    addProperty: None,
    delProperty: None,
    enumerate: None,
    newEnumerate: Some(enumerate_global),
    resolve: Some(resolve),
    // Window member names resolve lazily too, so every name may resolve.
    mayResolve: None,
    finalize: Some(finalize),
    call: None,
    construct: None,
    trace: Some(JS_GlobalObjectTraceHook),
};
static CLASS: OnceLock<SandboxClass> = OnceLock::new();
/// Set once the first sandbox exists, so [`own_window_proxy`] costs one load until then.
static ANY_SANDBOX: AtomicBool = AtomicBool::new(false);

/// A Window or EventTarget IDL member a sandbox defines on first lookup: its guard and the
/// index of its spec there.
#[derive(Clone, Copy)]
enum Member {
    Method(&'static Guard<&'static [JSFunctionSpec]>, usize),
    Property(&'static Guard<&'static [JSPropertySpec]>, usize),
}
// SAFETY: the guards and specs are immutable statics.
unsafe impl Send for Member {}
unsafe impl Sync for Member {}

/// Name -> member, built from the generated binding tables at the first sandbox.
static MEMBERS: OnceLock<HashMap<&'static str, Member>> = OnceLock::new();
/// `define_member::<D>`, set at the first sandbox (the class hooks are not generic).
static DEFINE_MEMBER: OnceLock<unsafe fn(*mut RawJSContext, RawHandle<*mut JSObject>, Member) -> bool> =
    OnceLock::new();

fn members<D: DomTypes>() -> HashMap<&'static str, Member> {
    let mut map = HashMap::new();
    let name = |string: *const libc::c_char| -> Option<&'static str> {
        // Symbol-named specs store a small integer instead of a string pointer.
        ((string as usize) > 0x1000).then(|| unsafe { CStr::from_ptr(string) }.to_str().ok()).flatten()
    };
    let methods: [&'static [Guard<&'static [JSFunctionSpec]>]; 2] =
        [WindowTables::<D>::sMethods, EventTargetTables::<D>::sMethods];
    for guard in methods.into_iter().flatten() {
        for (index, spec) in guard.value().iter().enumerate() {
            if let Some(name) = name(unsafe { spec.name.string_ }) {
                map.entry(name).or_insert(Member::Method(guard, index));
            }
        }
    }
    let properties: [&'static [Guard<&'static [JSPropertySpec]>]; 2] =
        [WindowTables::<D>::sAttributes, WindowTables::<D>::sLegacyUnforgeableAttributes];
    for guard in properties.into_iter().flatten() {
        for (index, spec) in guard.value().iter().enumerate() {
            if let Some(name) = name(unsafe { spec.name.string_ }) {
                map.entry(name).or_insert(Member::Property(guard, index));
            }
        }
    }
    map
}

/// Define one member on a sandbox, if its guard exposes it there.
unsafe fn define_member<D: DomTypes>(raw_cx: *mut RawJSContext, raw_obj: RawHandle<*mut JSObject>, member: Member) -> bool {
    let mut cx = unsafe { js::context::JSContext::from_ptr(NonNull::new(raw_cx).unwrap()) };
    let obj = unsafe { HandleObject::from_raw(raw_obj) };
    unsafe {
        match member {
            Member::Method(guard, index) => match guard.expose::<D>(&mut cx, obj, obj) {
                Some(specs) => JS_DefineFunctions(raw_cx, raw_obj, [specs[index], JSFunctionSpec::ZERO].as_ptr()),
                None => true,
            },
            Member::Property(guard, index) => match guard.expose::<D>(&mut cx, obj, obj) {
                Some(specs) => JS_DefineProperties(raw_cx, raw_obj, [specs[index], JSPropertySpec::ZERO].as_ptr()),
                None => true,
            },
        }
    }
}

unsafe extern "C" fn resolve(
    cx: *mut RawJSContext,
    obj: RawHandle<*mut JSObject>,
    id: RawHandle<PropertyKey>,
    resolved: *mut bool,
) -> bool {
    unsafe {
        if !JS_ResolveStandardClass(cx, obj, id, resolved) {
            return false;
        }
        if *resolved || !id.get().is_string() {
            return true;
        }
        let (Some(members), Some(define)) = (MEMBERS.get(), DEFINE_MEMBER.get()) else {
            return true;
        };
        let wrapper = js::context::JSContext::from_ptr(NonNull::new(cx).unwrap());
        let Some(name) = crate::conversions::jsid_to_string(&wrapper, js::rust::Handle::from_raw(id)) else {
            return true;
        };
        let Some(member) = members.get(String::from(name).as_str()).copied() else {
            return true;
        };
        if !define(cx, obj, member) {
            return false;
        }
        let mut found = false;
        *resolved = js::jsapi::JS_AlreadyHasOwnPropertyById(cx, obj, id, &mut found) && found;
        true
    }
}

unsafe extern "C" fn finalize(_gcx: *mut GCContext, obj: *mut JSObject) {
    unsafe {
        let mut slot = UndefinedValue();
        JS_GetReservedSlot(obj, DOM_PROTOTYPE_SLOT, &mut slot);
        if slot.is_undefined() {
            return;
        }
        let _: Box<ProtoOrIfaceArray> = Box::from_raw(slot.to_private() as *mut ProtoOrIfaceArray);
    }
}

unsafe extern "C" fn trace(trc: *mut JSTracer, obj: *mut JSObject) {
    unsafe { trace_global(trc, obj) }
}

/// Whether `global` is a content-script sandbox.
pub fn is_sandbox_global(global: *mut JSObject) -> bool {
    CLASS
        .get()
        .is_some_and(|class| unsafe { get_object_class(global) } == &class.0.base as *const JSClass)
}

/// If `obj` is the WindowProxy of the window whose sandbox is running script (the global of
/// the innermost scripted caller: DOM getters such as `event.source` run in the page's realm),
/// return that sandbox: content scripts see their sandbox wherever DOM code returns their
/// window's WindowProxy.
pub fn own_window_proxy(cx: &js::context::JSContext, obj: *mut JSObject) -> Option<*mut JSObject> {
    if !ANY_SANDBOX.load(Ordering::Relaxed) || !unsafe { IsWindowProxy(obj) } {
        return None;
    }
    let global = unsafe { GetScriptedCallerGlobal(cx) };
    if global.is_null() || !is_sandbox_global(global) {
        return None;
    }
    unsafe {
        let mut window = UndefinedValue();
        JS_GetReservedSlot(global, WINDOW_SLOT, &mut window);
        let mut target = UndefinedValue();
        GetProxyPrivate(obj, &mut target);
        (target.is_object() && window.is_object() && target.to_object() == window.to_object())
            .then_some(global)
    }
}

/// Create a sandbox whose prototype is `window`, a Window global object.
///
/// # Safety
/// `window` must be a live Window global of this runtime.
pub unsafe fn create_sandbox_global<D: DomTypes>(
    cx: &mut js::context::JSContext,
    window: HandleObject,
    origin: &MutableOrigin,
    mut rval: MutableHandleObject,
) {
    let class = CLASS.get_or_init(|| {
        let window_class = unsafe { *(get_object_class(window.get()) as *const DOMJSClass) };
        SandboxClass(DOMJSClass {
            base: JSClass {
                name: c"Sandbox".as_ptr(),
                flags: js::JSCLASS_IS_DOMJSCLASS |
                    JSCLASS_IS_GLOBAL |
                    JSCLASS_DOM_GLOBAL |
                    ((SLOT_COUNT & JSCLASS_RESERVED_SLOTS_MASK) << JSCLASS_RESERVED_SLOTS_SHIFT),
                cOps: &CLASS_OPS,
                spec: ptr::null(),
                ext: ptr::null(),
                oOps: ptr::null(),
            },
            dom_class: window_class.dom_class,
        })
    });

    let mut options = RealmOptions::default();
    options.creationOptions_.traceGlobal_ = Some(trace);
    options.creationOptions_.sharedMemoryAndAtomics_ = false;
    select_compartment(cx, &mut options);
    let principal = ServoJSPrincipals::new::<D>(origin);

    unsafe {
        rval.set(JS_NewGlobalObject(
            cx,
            &class.0.base,
            principal.as_raw(),
            OnNewGlobalHookOption::DontFireOnNewGlobalHook,
            &*options,
        ));
        assert!(!rval.is_null());

        let mut window_private = UndefinedValue();
        JS_GetReservedSlot(window.get(), DOM_OBJECT_SLOT, &mut window_private);
        JS_SetReservedSlot(rval.get(), DOM_OBJECT_SLOT, &window_private);
        let proto_array: Box<ProtoOrIfaceArray> =
            Box::new([ptr::null_mut::<JSObject>(); PrototypeList::PROTO_OR_IFACE_LENGTH]);
        let val = PrivateValue(Box::into_raw(proto_array) as *const libc::c_void);
        JS_SetReservedSlot(rval.get(), DOM_PROTOTYPE_SLOT, &val);
        JS_SetReservedSlot(rval.get(), WINDOW_SLOT, &ObjectValue(window.get()));
    }

    let mut realm = AutoRealm::new_from_handle(cx, rval.handle());
    let cx = &mut realm;
    unsafe {
        assert!(JS_SetPrototype(cx, rval.handle(), window));
    }
    // Pristine copies of what a page most easily replaces for everyone: the Window's own IDL
    // members (fetch, setTimeout, getComputedStyle, ...) and EventTarget's methods, created in
    // the sandbox realm on first lookup (`resolve`) and acting on the same Rust Window.
    MEMBERS.get_or_init(members::<D>);
    DEFINE_MEMBER.get_or_init(|| define_member::<D>);
    ANY_SANDBOX.store(true, Ordering::Relaxed);
    unsafe {
        JS_FireOnNewGlobalObject(cx, rval.handle());
    }
}
