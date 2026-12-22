//! Real binding bridge: puts WebIDL properties and methods on the V8 objects that
//! page scripts see, and routes V8's calls back into the generated natives.
//!
//! The rest of this crate keeps JSAPI state in side tables keyed by handle. Page
//! scripts run on the underlying V8 objects, so anything that lives only in a
//! side table is invisible to them. This module mirrors `JSPropertySpec` and
//! `JSFunctionSpec` tables onto the V8 objects and calls natives with the
//! SpiderMonkey layout: `vp[0]` is the callee on entry and the return value on
//! exit, `vp[1]` is `this`, and arguments start at `vp[2]`.

#![cfg(feature = "v8")]

use crate::jsapi;
use crate::v8_glue::{self, lookup_object};
use rusty_v8 as v8;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr;

type Native = jsapi::NativeCallback;
type Wrapper = (Option<Native>, *const jsapi::JSJitInfo);

/// Accessor natives registered for one property of one object handle.
#[derive(Clone, Copy)]
struct AccessorPair {
    getter: Option<(Native, *const jsapi::JSJitInfo)>,
    setter: Option<(Native, *const jsapi::JSJitInfo)>,
}

thread_local! {
    /// (object handle, property name) → accessor natives from the property tables.
    /// Used to copy a window's unforgeable properties to the global object.
    static ACCESSORS: RefCell<HashMap<(usize, String), AccessorPair>> =
        RefCell::new(HashMap::new());

    /// function object handle → native and call information.
    static FUNCTIONS: RefCell<HashMap<usize, Wrapper>> = RefCell::new(HashMap::new());

    /// (native, call information, shim handle) for each V8 function created for a
    /// method table. The handle fills the callee slot, where the generic binding
    /// bodies look for their call information.
    static METHOD_TABLE: RefCell<Vec<(Wrapper, *mut jsapi::JSObject)>> =
        RefCell::new(Vec::new());
}

thread_local! {
    static TRACING: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Log a bridge event when `RV8_JS_TRACE` is set in the environment.
pub(crate) fn trace(what: &str) {
    let on = TRACING.with(|t| {
        let on = t.get().unwrap_or_else(|| std::env::var_os("RV8_JS_TRACE").is_some());
        t.set(Some(on));
        on
    });
    if on {
        eprintln!("[js_stub] bridge: {what}");
    }
}

/// A non-null `JSContext` for natives. The shim's context carries no state, and
/// the generated binding bodies unwrap this pointer.
pub(crate) fn dummy_cx() -> *mut jsapi::JSContext {
    ptr::NonNull::<jsapi::JSContext>::dangling().as_ptr()
}

/// Run `f` with a context scope for the context V8 is currently in.
pub(crate) fn with_context<R>(
    scope: &mut v8::HandleScope,
    f: impl FnOnce(&mut v8::ContextScope<v8::HandleScope>) -> R,
) -> R {
    let context = scope.get_current_context();
    let cs = &mut v8::ContextScope::new(scope, context);
    f(cs)
}

// ── Handles ↔ V8 objects ──────────────────────────────────────────────────

/// The V8 object for a shim handle, as a target for defining properties.
///
/// The context's global proxy does not hold properties that scripts can see.
/// Its prototype, the global object, does, so that is where the window's
/// properties are defined.
pub(crate) fn object_local<'s>(
    scope: &mut v8::HandleScope<'s>,
    handle: *mut jsapi::JSObject,
) -> Option<v8::Local<'s, v8::Object>> {
    let local = v8::Local::new(scope, lookup_object(handle)?);
    let context = scope.get_current_context();
    if local == context.global(scope) {
        if let Some(prototype) = local.get_prototype(scope) {
            if let Ok(prototype) = v8::Local::<v8::Object>::try_from(prototype) {
                return Some(prototype);
            }
        }
    }
    Some(local)
}

/// The shim handle for a V8 object.
///
/// One V8 object can be stored under more than one handle, for example when page
/// script hands it back. The lowest-addressed registered handle is the canonical
/// one, so property tables keyed by handle are found again. An object the shim
/// has never stored gets a new handle.
pub(crate) fn handle_for_object<'a, 'b>(
    scope: &mut v8::HandleScope<'a>,
    obj: v8::Local<'b, v8::Object>,
) -> Option<*mut jsapi::JSObject> {
    if let Some(found) = v8_glue::object_handle(scope, obj) {
        return Some(found);
    }
    // An object stored before the index was made is still found by a walk.
    let mut found: Option<usize> = None;
    v8_glue::OBJECT_MAP.with(|map| {
        for (handle, global) in map.borrow().iter() {
            let local: v8::Local<v8::Object> = v8::Local::new(scope, global);
            if local == obj && found.is_none_or(|previous| previous > *handle) {
                found = Some(*handle);
            }
        }
    });
    if let Some(found) = found {
        return Some(found as *mut jsapi::JSObject);
    }
    Some(v8_glue::store_object_in_context(scope, obj))
}

// ── Values ────────────────────────────────────────────────────────────────

pub(crate) fn jsval_to_v8<'s>(
    scope: &mut v8::HandleScope<'s>,
    val: jsapi::JSVal,
) -> Option<v8::Local<'s, v8::Value>> {
    if val.is_undefined() {
        Some(v8::undefined(scope).into())
    } else if val.is_null() {
        Some(v8::null(scope).into())
    } else if val.is_boolean() {
        Some(v8::Boolean::new(scope, val.to_boolean()).into())
    } else if val.is_number() || val.is_private_number() {
        let number = if val.is_number() { val.to_number() } else { val.to_double() };
        Some(v8::Number::new(scope, number).into())
    } else if val.is_string() {
        v8_glue::lookup_string(val.to_string())
            .map(|g| v8::Local::new(scope, g))
            .map(|s| s.into())
    } else if val.is_object() {
        object_local(scope, val.to_object()).map(|o| o.into())
    } else {
        None
    }
}

pub(crate) fn v8_to_jsval<'a, 'b>(
    scope: &mut v8::HandleScope<'a>,
    value: v8::Local<'b, v8::Value>,
) -> jsapi::JSVal {
    if value.is_undefined() {
        jsapi::JSVal::undefined()
    } else if value.is_null() {
        jsapi::JSVal::null()
    } else if value.is_boolean() {
        jsapi::JSVal::from_bool(value.boolean_value(scope))
    } else if value.is_int32() {
        jsapi::JSVal::from_int32(value.int32_value(scope).unwrap_or(0))
    } else if value.is_uint32() {
        jsapi::JSVal::from_uint32(value.uint32_value(scope).unwrap_or(0))
    } else if value.is_number() {
        crate::jsval::DoubleValue(value.number_value(scope).unwrap_or(f64::NAN))
    } else if value.is_string() {
        let text = value.to_rust_string_lossy(scope);
        with_context(scope, |cs| {
            jsapi::JSVal::from_string(v8_glue::new_v8_string(cs, &text))
        })
    } else if value.is_object() {
        match v8::Local::<v8::Object>::try_from(value) {
            Ok(obj) => match handle_for_object(scope, obj) {
                Some(handle) => jsapi::JSVal::from_object(handle),
                None => jsapi::JSVal::undefined(),
            },
            Err(_) => jsapi::JSVal::undefined(),
        }
    } else {
        jsapi::JSVal::undefined()
    }
}

/// Sets `id` on `obj` as page script sets a property that the object holds
/// through an accessor: the setter is called with `receiver` as `this`. The
/// accessor is looked for on the expando object of a DOM proxy, where the
/// binding looks when it reads, then on the prototype of the object and the
/// prototypes above it. Returns `None` when no accessor is found, so that
/// the caller can store the value on the object itself.
pub(crate) fn set_property_through_accessor(
    obj: *mut jsapi::JSObject,
    id: jsapi::jsid,
    value: jsapi::JSVal,
    receiver: jsapi::JSVal,
) -> Option<bool> {
    if !v8_glue::isolate_ready() {
        return None;
    }
    v8_glue::with_scope(|hs| {
        let key = v8_glue::property_key(hs, id)?;
        let value = jsval_to_v8(hs, value)?;
        let receiver = jsval_to_v8(hs, receiver)?;
        let expando = v8_glue::get_proxy_private(obj);
        let start = if expando.is_object() {
            v8_glue::lookup_object(expando.to_object())?
        } else {
            let prototype = v8_glue::get_prototype(obj);
            if prototype.is_null() {
                return None;
            }
            v8_glue::lookup_object(prototype)?
        };
        let mut current = v8::Local::new(hs, start);
        let setter_key: v8::Local<v8::Value> = v8::String::new(hs, "set")?.into();
        loop {
            if let Some(descriptor) = v8_glue::own_property_descriptor(hs, current, key)
                && !descriptor.is_undefined()
            {
                // A data property, or an accessor with no setter, is left to the caller.
                let Ok(setter) = v8::Local::<v8::Function>::try_from(
                    descriptor.to_object(hs)?.get(hs, setter_key)?,
                ) else {
                    return None;
                };
                let called = {
                    let mut try_catch = v8::TryCatch::new(hs);
                    setter.call(&mut try_catch, receiver, &[value])
                };
                if called.is_none() {
                    throw_pending(hs);
                }
                return Some(called.is_some());
            }
            let above = current.get_prototype(hs)?;
            let object = above.to_object(hs)?;
            current = v8::Local::new(hs, object);
        }
    })
}

/// Reads `id` from `obj` as page script reads a property of it: the property
/// is the one the shim keeps for `obj` in its table, else the one on its V8
/// object, which is read with `receiver` as `this`. Returns `None` when `obj`
/// has no such property.
pub(crate) fn get_property(
    obj: *mut jsapi::JSObject,
    id: jsapi::jsid,
    receiver: jsapi::JSVal,
) -> Option<jsapi::JSVal> {
    if let Some(value) = v8_glue::get_property_by_jsid(obj, id) {
        return Some(value);
    }
    if !v8_glue::isolate_ready() {
        return None;
    }
    v8_glue::with_scope(|hs| {
        let target = v8::Local::new(hs, v8_glue::lookup_object(obj)?);
        let key = v8_glue::property_key(hs, id)?;
        if target.has(hs, key) != Some(true) {
            return None;
        }
        let receiver = jsval_to_v8(hs, receiver)?;
        let value = v8_glue::reflect_get(hs, target, key, receiver)?;
        Some(v8_to_jsval(hs, value))
    })
}

/// The handle that a native receives as `this`. Page script reads the window
/// as the context's global object, which holds the window's properties, while
/// the class of the window is on the global proxy above it. A native that
/// checks for the window needs that proxy.
///
/// Page script also reads the window as `window`, which is its window proxy.
/// A native that takes a window receives the window that proxy stands for.
fn receiver_handle(
    scope: &mut v8::HandleScope,
    this: v8::Local<v8::Object>,
) -> Option<*mut jsapi::JSObject> {
    // The window of the world of the host stands for the window of its page.
    if v8_glue::has_host_world() {
        if let Some(page) = v8_glue::host_window_page(scope, this) {
            return Some(page as *mut jsapi::JSObject);
        }
    }
    let context = scope.get_current_context();
    let global = context.global(scope);
    let this_value: v8::Local<v8::Value> = this.into();
    if this != global && global.get_prototype(scope) == Some(this_value) {
        return handle_for_object(scope, global);
    }
    handle_for_object(scope, this).map(v8_glue::resolve_window_proxy)
}

// ── Property tables ────────────────────────────────────────────────────────

/// Mirror a `JSPropertySpec` table onto an object. Accessors become real V8
/// accessors whose callbacks run the table's natives.
pub(crate) fn define_properties(
    obj: *mut jsapi::JSObject,
    props: &[jsapi::JSPropertySpec],
) -> Result<(), ()> {
    if obj.is_null() {
        return Err(());
    }
    for spec in props {
        let name_ptr = unsafe { spec.name.string_ } as *const u8;
        if name_ptr.is_null() {
            break;
        }
        let Some(name) = v8_glue::property_name_from_raw(name_ptr) else {
            continue;
        };
        if matches!(spec.kind_, jsapi::JSPropertySpec_Kind::Value) {
            let value = unsafe { spec.u.value };
            let value = match value.type_ {
                jsapi::JSPropertySpec_ValueWrapper_Type::Int32 => {
                    jsapi::JSVal::from_int32(unsafe { value.__bindgen_anon_1.int32 })
                }
                jsapi::JSPropertySpec_ValueWrapper_Type::Double => {
                    crate::jsval::DoubleValue(unsafe { value.__bindgen_anon_1.double_ })
                }
                _ => v8_glue::with_scope(|cs| {
                    let text = unsafe {
                        std::ffi::CStr::from_ptr(value.__bindgen_anon_1.string).to_string_lossy()
                    };
                    jsapi::JSVal::from_string(v8_glue::new_v8_string(cs, &text))
                }),
            };
            if !v8_glue::set_property(obj, &name, value) {
                return Err(());
            }
            continue;
        }

        let getter = unsafe { spec.u.accessors.getter.native };
        let setter = unsafe { spec.u.accessors.setter.native };
        let pair = AccessorPair {
            getter: getter.op.map(|op| (op, getter.info)),
            setter: setter.op.map(|op| (op, setter.info)),
        };
        if pair.getter.is_none() && pair.setter.is_none() {
            continue;
        }
        let Some(canonical) = define_v8_accessor(obj, &name, pair) else {
            return Err(());
        };
        ACCESSORS.with(|a| a.borrow_mut().insert((canonical as usize, name.clone()), pair));
    }
    Ok(())
}

thread_local! {
    /// (property name, getter, setter) for each pair of accessor functions
    /// created for a method of reaching a property from page script.
    static ACCESSOR_FUNCTIONS: RefCell<Vec<(String, AccessorPair)>> =
        RefCell::new(Vec::new());
}

fn accessor_function_callback(
    scope: &mut v8::HandleScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let scope = scope as *mut v8::HandleScope<'_>;
    // SAFETY: the scope stays open for the whole callback.
    v8_glue::in_caller_scope(scope, || {
        let scope = unsafe { &mut *scope };
    let Some(data) = args.data() else {
        return;
    };
    let Ok(external) = v8::Local::<v8::External>::try_from(data) else {
        return;
    };
    let index = external.value() as usize;
    let Some((_name, pair)) = ACCESSOR_FUNCTIONS.with(|f| f.borrow().get(index).cloned()) else {
        return;
    };
    let Some(handle) = receiver_handle(scope, args.this()) else {
        return;
    };
    let argc = args.length().max(0) as usize;
    let Some((op, info)) = (if argc == 0 { pair.getter } else { pair.setter }) else {
        return;
    };
    let callee = with_context(scope, |cs| callee_for(cs, op, info));
    let mut vp = vec![jsapi::JSVal::from_object(callee), jsapi::JSVal::from_object(handle)];
    for i in 0..argc {
        vp.push(v8_to_jsval(scope, args.get(i as i32)));
    }
    // SAFETY: `vp` follows the native call layout and stays live for the call.
    let ok = unsafe { op(dummy_cx(), argc as u32, vp.as_mut_ptr()) };
    finish_native(scope, ok, &vp, &mut rv);
    })
}

/// Install `name` as an accessor property on an object and return the handle the
/// property is registered under.
///
/// The accessors are ordinary script functions. V8 does not resolve bare
/// identifiers, such as `document` in page script, through accessors installed
/// with its embedding API, and the window's properties must be reachable that
/// way.
fn define_v8_accessor(
    obj: *mut jsapi::JSObject,
    name: &str,
    pair: AccessorPair,
) -> Option<*mut jsapi::JSObject> {
    v8_glue::with_scope(|cs| -> Option<*mut jsapi::JSObject> {
        let local = v8::Local::new(cs, lookup_object(obj)?);
        let canonical = handle_for_object(cs, local);
        let target = object_local(cs, obj)?;
        let key: v8::Local<v8::Value> = v8::String::new(cs, name)?.into();
        let index = ACCESSOR_FUNCTIONS.with(|f| {
            let mut f = f.borrow_mut();
            f.push((name.to_string(), pair));
            f.len() - 1
        });
        let tag = v8::External::new(cs, index as *mut c_void);
        let getter: v8::Local<v8::Object> = v8::Function::builder(accessor_function_callback)
            .data(tag.into())
            .build(cs)?
            .to_object(cs)?;
        let setter: v8::Local<v8::Object> = v8::Function::builder(accessor_function_callback)
            .data(tag.into())
            .build(cs)?
            .to_object(cs)?;
        let descriptor = v8::Object::new(cs);
        let yes: v8::Local<v8::Value> = v8::Boolean::new(cs, true).into();
        let fields = [
            ("get", Some(getter.into())),
            ("set", Some(setter.into())),
            ("enumerable", Some(yes)),
            ("configurable", Some(yes)),
        ];
        for (field, value) in fields {
            let field: v8::Local<v8::Value> = v8::String::new(cs, field)?.into();
            let _ = descriptor.set(cs, field, value?)?;
        }
        // `Object` comes from the page's global object. A prototype object's own
        // prototype chain does not reach it.
        let object_key: v8::Local<v8::Value> = v8::String::new(cs, "Object")?.into();
        let global = cs.get_current_context().global(cs);
        let object = global
            .get(cs, object_key)
            .and_then(|v| v8::Local::<v8::Function>::try_from(v).ok())?;
        let define_key: v8::Local<v8::Value> = v8::String::new(cs, "defineProperty")?.into();
        let Some(define) = object
            .get(cs, define_key)
            .and_then(|v| v8::Local::<v8::Function>::try_from(v).ok())
        else {
            trace(&format!(
                "define_v8_accessor: no Object.defineProperty for {name:?}"
            ));
            return None;
        };
        define.call(
            cs,
            object.into(),
            &[target.into(), key, descriptor.into()],
        )?;
        canonical
    })
}

/// `JS_CopyOwnPropertiesAndPrivateFields`: give `target` the accessors and data
/// properties that were defined on `source`. Servo defines the window's
/// unforgeable properties on a holder object and copies them to the global.
pub(crate) fn copy_own_properties(
    target: *mut jsapi::JSObject,
    source: *mut jsapi::JSObject,
) -> bool {
    if target.is_null() || source.is_null() {
        return false;
    }
    let mut accessors = Vec::new();
    ACCESSORS.with(|a| {
        for ((handle, name), pair) in a.borrow().iter() {
            if *handle == source as usize {
                accessors.push((name.clone(), *pair));
            }
        }
    });
    for (name, pair) in accessors {
        let Some(canonical) = define_v8_accessor(target, &name, pair) else {
            return false;
        };
        trace(&format!(
            "copy_own_properties: accessor {name:?} to {:p} (canonical {:p})",
            target, canonical
        ));
        ACCESSORS.with(|a| a.borrow_mut().insert((canonical as usize, name.clone()), pair));
    }
    let mut values = Vec::new();
    v8_glue::properties_of(source, &mut values);
    for (name, value) in values {
        if !v8_glue::set_property(target, &name, value) {
            return false;
        }
    }
    true
}

thread_local! {
    /// The shim object that carries the call information of a getter or a
    /// setter, by the native and the information it was made for. The generic
    /// binding bodies find that information through the callee of a call.
    static CALLEES: RefCell<HashMap<(usize, usize), *mut jsapi::JSObject>> = RefCell::new(HashMap::new());
}

fn callee_for(
    cs: &mut v8::ContextScope<v8::HandleScope>,
    op: Native,
    info: *const jsapi::JSJitInfo,
) -> *mut jsapi::JSObject {
    let key = (op as usize, info as usize);
    if let Some(callee) = CALLEES.with(|callees| callees.borrow().get(&key).copied()) {
        return callee;
    }
    let obj = v8::Object::new(cs);
    let handle = v8_glue::store_object(cs, obj);
    FUNCTIONS.with(|f| f.borrow_mut().insert(handle as usize, (Some(op), info)));
    v8_glue::register_native(handle, Some(op));
    CALLEES.with(|callees| callees.borrow_mut().insert(key, handle));
    handle
}

fn method_callback(
    scope: &mut v8::HandleScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let scope = scope as *mut v8::HandleScope<'_>;
    // SAFETY: the scope stays open for the whole callback.
    v8_glue::in_caller_scope(scope, || {
        let scope = unsafe { &mut *scope };
    let Some(data) = args.data() else {
        return;
    };
    let Ok(external) = v8::Local::<v8::External>::try_from(data) else {
        return;
    };
    let index = external.value() as usize;
    let Some(((op, _info), callee)) = METHOD_TABLE.with(|t| t.borrow().get(index).copied()) else {
        return;
    };
    let Some(op) = op else {
        return;
    };
    let this = match receiver_handle(scope, args.this()) {
        Some(handle) => jsapi::JSVal::from_object(handle),
        None => jsapi::JSVal::undefined(),
    };
    let argc = args.length().max(0) as usize;
    trace(&format!("method_callback: table index {index}, argc {argc}"));
    let mut vp = Vec::with_capacity(2 + argc);
    vp.push(jsapi::JSVal::from_object(callee));
    vp.push(this);
    for i in 0..argc {
        vp.push(v8_to_jsval(scope, args.get(i as i32)));
    }
    // SAFETY: `vp` follows the native call layout and stays live for the call.
    let ok = unsafe { op(dummy_cx(), argc as u32, vp.as_mut_ptr()) };
    trace(&format!("method_callback: native returned {ok}"));
    finish_native(scope, ok, &vp, &mut rv);
    })
}

pub(crate) fn finish_native(
    scope: &mut v8::HandleScope,
    ok: bool,
    vp: &[jsapi::JSVal],
    rv: &mut v8::ReturnValue,
) {
    if ok {
        let value = jsval_to_v8(scope, vp[0]).unwrap_or_else(|| v8::undefined(scope).into());
        rv.set(value);
        return;
    }
    throw_pending(scope);
}

/// Turn a failed native into a V8 exception, using the shim's pending exception
/// when the native set one.
pub(crate) fn throw_pending(scope: &mut v8::HandleScope) {
    let pending = v8_glue::get_pending_exception();
    if let Some(pending) = pending {
        let text = v8_glue::value_to_source(pending);
        trace(&format!(
            "native failed: pending exception {:?}",
            v8_glue::string_text(text)
        ));
    } else {
        trace("native failed without a pending exception");
    }
    if pending.is_some() {
        v8_glue::clear_pending_exception();
    }
    let exception = pending
        .and_then(|val| jsval_to_v8(scope, val))
        .unwrap_or_else(|| {
            let message = v8::String::new(scope, "WebIDL native call failed").unwrap();
            v8::Exception::error(scope, message)
        });
    scope.throw_exception(exception);
}

// ── Method tables ──────────────────────────────────────────────────────────

/// Mirror a `JSFunctionSpec` table onto an object as callable V8 functions.
pub(crate) fn define_methods(
    obj: *mut jsapi::JSObject,
    methods: &[jsapi::JSFunctionSpec],
) -> Result<(), ()> {
    if obj.is_null() {
        return Err(());
    }
    for method in methods {
        let name_ptr = unsafe { method.name.string_ } as *const u8;
        if name_ptr.is_null() {
            break;
        }
        let Some(name) = v8_glue::property_name_from_raw(name_ptr) else {
            continue;
        };
        let wrapper = (method.call.op, method.call.info);
        v8_glue::with_scope(|cs| -> Result<(), ()> {
            let o = object_local(cs, obj).ok_or(())?;
            let index = METHOD_TABLE.with(|t| {
                let mut t = t.borrow_mut();
                t.push((wrapper, ptr::null_mut()));
                t.len() - 1
            });
            let data = v8::External::new(cs, index as *mut c_void);
            let fun = v8::Function::builder(method_callback)
                .data(data.into())
                .length(method.nargs as i32)
                .build(cs)
                .ok_or(())?;
            let key = v8::String::new(cs, &name).ok_or(())?;
            let fun_obj = fun.to_object(cs).ok_or(())?;
            o.set(cs, key.into(), fun_obj.into())
                .unwrap_or(false)
                .then_some(())
                .ok_or(())?;
            let handle = v8_glue::store_object(cs, fun_obj);
            FUNCTIONS.with(|f| f.borrow_mut().insert(handle as usize, wrapper));
            v8_glue::register_native(handle, method.call.op);
            METHOD_TABLE.with(|t| t.borrow_mut()[index].1 = handle);
            if !v8_glue::set_property_side_table(obj, &name, jsapi::JSVal::from_object(handle)) {
                return Err(());
            }
            Ok(())
        })?;
    }
    Ok(())
}

/// Call information for a function object handle, for the generic binding bodies.
pub(crate) fn function_jitinfo(handle: *mut jsapi::JSObject) -> *const jsapi::JSJitInfo {
    FUNCTIONS
        .with(|f| f.borrow().get(&(handle as usize)).map(|w| w.1))
        .unwrap_or(ptr::null())
}
