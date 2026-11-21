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

use std::ptr;
use std::sync::OnceLock;

use js::glue::JS_GetReservedSlot;
use js::jsapi::{
    GCContext, Handle as RawHandle, JS_GlobalObjectTraceHook, JS_MayResolveStandardClass,
    JS_ResolveStandardClass, JS_SetReservedSlot, JSCLASS_RESERVED_SLOTS_SHIFT, JSClass,
    JSClassOps, JSContext as RawJSContext, JSObject, JSTracer, OnNewGlobalHookOption,
    PropertyKey,
};
use js::jsval::{ObjectValue, PrivateValue, UndefinedValue};
use js::realm::AutoRealm;
use js::rust::wrappers2::{JS_FireOnNewGlobalObject, JS_NewGlobalObject, JS_SetPrototype};
use js::rust::{HandleObject, MutableHandleObject, RealmOptions, get_object_class};
use js::{JSCLASS_GLOBAL_SLOT_COUNT, JSCLASS_IS_GLOBAL, JSCLASS_RESERVED_SLOTS_MASK};
use servo_url::MutableOrigin;

use crate::DomTypes;
use crate::codegen::PrototypeList;
use crate::conversions::DOM_OBJECT_SLOT;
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
    mayResolve: Some(JS_MayResolveStandardClass),
    finalize: Some(finalize),
    call: None,
    construct: None,
    trace: Some(JS_GlobalObjectTraceHook),
};
static CLASS: OnceLock<SandboxClass> = OnceLock::new();

unsafe extern "C" fn resolve(
    cx: *mut RawJSContext,
    obj: RawHandle<*mut JSObject>,
    id: RawHandle<PropertyKey>,
    resolved: *mut bool,
) -> bool {
    unsafe { JS_ResolveStandardClass(cx, obj, id, resolved) }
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
        JS_FireOnNewGlobalObject(cx, rval.handle());
    }
}
