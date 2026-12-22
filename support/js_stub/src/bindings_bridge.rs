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
use std::ptr;

type Native = jsapi::NativeCallback;

/// Keep the original functions when copying unforgeable properties to a window.
#[derive(Clone, Copy)]
struct AccessorPair {
    getter: jsapi::JSVal,
    setter: jsapi::JSVal,
    flags: u32,
}

thread_local! {
    /// (object handle, property name) → accessor natives from the property tables.
    /// Used to copy a window's unforgeable properties to the global object.
    static ACCESSORS: RefCell<HashMap<(usize, String), AccessorPair>> =
        RefCell::new(HashMap::new());

    // Tag and attribute names recur across calls. Compare inside V8 before
    // copying any text across the binding boundary.
    static SHORT_STRINGS: RefCell<[Option<*mut jsapi::JSString>; 32]> =
        const { RefCell::new([None; 32]) };

    static FUNCTIONS: RefCell<HashMap<usize, *const jsapi::JSJitInfo>> = RefCell::new(HashMap::new());
    static CALLS: RefCell<Vec<(Native, *mut jsapi::JSObject, Option<Native>)>> = const { RefCell::new(Vec::new()) };
    pub(crate) static CONSTRUCTING: std::cell::Cell<*mut jsapi::JSVal> = const { std::cell::Cell::new(ptr::null_mut()) };
}

thread_local! {
    static TRACING: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Log a bridge event when `RV8_JS_TRACE` is set in the environment.
pub(crate) fn trace(what: &str) {
    let on = TRACING.with(|t| {
        let on = t
            .get()
            .unwrap_or_else(|| std::env::var_os("RV8_JS_TRACE").is_some());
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

// ── Handles ↔ V8 objects ──────────────────────────────────────────────────

/// The V8 object for a shim handle, as a target for defining properties.
///
/// The context's global proxy does not hold properties that scripts can see.
/// Its prototype, the global object, does, so that is where the window's
/// properties are defined.
pub(crate) fn object_local<'s>(
    scope: &v8::PinScope<'s, '_>,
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
    scope: &v8::PinScope<'a, '_>,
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
    scope: &v8::PinScope<'s, '_>,
    val: jsapi::JSVal,
) -> Option<v8::Local<'s, v8::Value>> {
    if val.is_undefined() {
        Some(v8::undefined(scope).into())
    } else if val.is_null() {
        Some(v8::null(scope).into())
    } else if val.is_boolean() {
        Some(v8::Boolean::new(scope, val.to_boolean()).into())
    } else if val.is_number() || val.is_private_number() {
        let number = if val.is_number() {
            val.to_number()
        } else {
            val.to_double()
        };
        Some(v8::Number::new(scope, number).into())
    } else if val.is_string() {
        v8_glue::lookup_string(val.to_string())
            .map(|g| v8::Local::new(scope, g))
            .map(|s| s.into())
    } else if val.is_object() {
        v8_glue::object_value(scope, val.to_object())
    } else {
        None
    }
}

pub(crate) fn v8_to_jsval<'a, 'b>(
    scope: &v8::PinScope<'a, '_>,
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
    } else if let Ok(string) = v8::Local::<v8::String>::try_from(value) {
        let len = string.length();
        let cached = SHORT_STRINGS.with_borrow(|strings| {
            let handle = (*strings.get(len)?)?;
            v8_glue::STRING_MAP.with_borrow(|map| {
                let previous = v8::Local::new(scope, map.get(&(handle as usize))?);
                (previous == string).then_some(handle)
            })
        });
        if let Some(handle) = cached {
            return jsapi::JSVal::from_string(handle);
        }
        let handle = v8_glue::store_string(scope, string, &string.to_rust_string_lossy(scope));
        SHORT_STRINGS.with_borrow_mut(|strings| {
            if let Some(slot) = strings.get_mut(len) {
                *slot = Some(handle);
            }
        });
        jsapi::JSVal::from_string(handle)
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
        let key: v8::Local<v8::Name> = v8_glue::property_key(hs, id)?.to_string(hs)?.into();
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
            if let Some(descriptor) = current.get_own_property_descriptor(hs, key)
                && !descriptor.is_undefined()
            {
                // A data property, or an accessor with no setter, is left to the caller.
                let Ok(setter) = v8::Local::<v8::Function>::try_from(
                    descriptor.to_object(hs)?.get(hs, setter_key)?,
                ) else {
                    return None;
                };
                return Some(setter.call(hs, receiver, &[value]).is_some());
            }
            let above = current.get_prototype(hs)?;
            current = v8::Local::<v8::Object>::try_from(above).ok()?;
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
        let receiver = v8::Local::<v8::Object>::try_from(receiver).ok()?;
        let value = target.get_with_receiver(hs, key, receiver)?;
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
    scope: &v8::PinScope,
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
                },
                jsapi::JSPropertySpec_ValueWrapper_Type::Double => {
                    crate::jsval::DoubleValue(unsafe { value.__bindgen_anon_1.double_ })
                },
                _ => v8_glue::with_scope(|cs| {
                    let text = unsafe {
                        std::ffi::CStr::from_ptr(value.__bindgen_anon_1.string).to_string_lossy()
                    };
                    jsapi::JSVal::from_string(v8_glue::new_v8_string(cs, &text))
                }),
            };
            v8_glue::with_scope(|cs| {
                define_data(cs, obj, &name, value, attributes(spec.attributes_))
            })
            .ok_or(())?;
            continue;
        }

        let getter = unsafe { spec.u.accessors.getter.native };
        let setter = unsafe { spec.u.accessors.setter.native };
        if getter.op.is_none() && setter.op.is_none() {
            continue;
        }
        v8_glue::with_scope(|cs| {
            let pair = AccessorPair {
                getter: native_function(cs, &format!("get {name}"), getter, 0)?,
                setter: native_function(cs, &format!("set {name}"), setter, 1)?,
                flags: spec.attributes_,
            };
            define_v8_accessor(cs, obj, &name, pair)
        })
        .ok_or(())?;
    }
    Ok(())
}

/// Use an ordinary accessor descriptor, not a named property interceptor:
/// global lexical lookup must see bare identifiers such as `document`.
fn define_v8_accessor(
    cs: &v8::PinScope,
    obj: *mut jsapi::JSObject,
    name: &str,
    pair: AccessorPair,
) -> Option<()> {
    let local = v8::Local::new(cs, lookup_object(obj)?);
    let canonical = handle_for_object(cs, local)?;
    let target = object_local(cs, obj)?;
    let key = v8::String::new(cs, name)?;
    let mut descriptor = v8::PropertyDescriptor::new_from_get_set(
        jsval_to_v8(cs, pair.getter)?,
        jsval_to_v8(cs, pair.setter)?,
    );
    descriptor.set_enumerable(pair.flags & jsapi::JSPROP_ENUMERATE != 0);
    descriptor.set_configurable(pair.flags & jsapi::JSPROP_PERMANENT == 0);
    target
        .define_property(cs, key.into(), &descriptor)?
        .then_some(())?;
    ACCESSORS.with(|a| {
        a.borrow_mut()
            .insert((canonical as usize, name.to_owned()), pair)
    });
    Some(())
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
        if v8_glue::with_scope(|cs| define_v8_accessor(cs, target, &name, pair)).is_none() {
            return false;
        }
    }
    let mut values = Vec::new();
    v8_glue::properties_of(source, &mut values);
    for (name, value) in values {
        if v8_glue::with_scope(|cs| {
            let key = v8::String::new(cs, &name)?;
            let attrs = object_local(cs, source)?.get_property_attributes(cs, key.into())?;
            define_data(cs, target, &name, value, attrs)
        })
        .is_none()
        {
            return false;
        }
    }
    true
}

fn attributes(flags: u32) -> v8::PropertyAttribute {
    let mut attrs = v8::PropertyAttribute::NONE;
    if flags & jsapi::JSPROP_READONLY != 0 {
        attrs = attrs | v8::PropertyAttribute::READ_ONLY;
    }
    if flags & jsapi::JSPROP_ENUMERATE == 0 {
        attrs = attrs | v8::PropertyAttribute::DONT_ENUM;
    }
    if flags & jsapi::JSPROP_PERMANENT != 0 {
        attrs = attrs | v8::PropertyAttribute::DONT_DELETE;
    }
    attrs
}

fn define_data(
    cs: &v8::PinScope,
    obj: *mut jsapi::JSObject,
    name: &str,
    value: jsapi::JSVal,
    attrs: v8::PropertyAttribute,
) -> Option<()> {
    let key = v8::String::new(cs, name)?;
    let target = object_local(cs, obj)?;
    target
        .define_own_property(cs, key.into(), jsval_to_v8(cs, value)?, attrs)?
        .then_some(())?;
    v8_glue::set_property_side_table(obj, name, value).then_some(())
}

/// Each accessor half and method carries its own operation, independent of
/// argument count. The actual V8 function is also the generated native's callee.
fn native_function(
    cs: &v8::PinScope,
    name: &str,
    wrapper: jsapi::JSNativeWrapper,
    length: i32,
) -> Option<jsapi::JSVal> {
    let Some(op) = wrapper.op else {
        return Some(jsapi::JSVal::undefined());
    };
    let handle = create_function(cs, op, None, length)?;
    let function = v8::Local::<v8::Function>::try_from(object_local(cs, handle)?).ok()?;
    function.set_name(v8::String::new(cs, name)?);
    FUNCTIONS.with(|f| f.borrow_mut().insert(handle as usize, wrapper.info));
    v8_glue::register_native(handle, Some(op));
    Some(jsapi::JSVal::from_object(handle))
}

pub(crate) fn create_function(
    cs: &v8::PinScope,
    op: Native,
    construct: Option<Native>,
    length: i32,
) -> Option<*mut jsapi::JSObject> {
    let index = CALLS.with(|calls| {
        let mut calls = calls.borrow_mut();
        let index = u32::try_from(calls.len()).ok()?;
        calls.push((op, ptr::null_mut(), construct));
        Some(index)
    })?;
    let data = v8::Integer::new_from_unsigned(cs, index);
    let function = v8::Function::builder(native_callback)
        .data(data.into())
        .constructor_behavior(if construct.is_some() {
            v8::ConstructorBehavior::Allow
        } else {
            v8::ConstructorBehavior::Throw
        })
        .length(length)
        .build(cs)?;
    let handle = v8_glue::store_object(cs, function.into());
    CALLS.with(|calls| calls.borrow_mut()[index as usize].1 = handle);
    Some(handle)
}

fn native_callback(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let Some(index) = args.data().uint32_value(scope) else {
        return;
    };
    let Some((op, callee, construct)) = CALLS.with(|t| t.borrow().get(index as usize).copied())
    else {
        return;
    };
    // Pass the actual receiver, never the holder. Servo's generic_call
    // applies the interface, cross-origin and lenient-this policies.
    let Some(this) = receiver_handle(scope, args.this()) else {
        return;
    };
    let argc = args.length();
    let mut vp = Vec::with_capacity(2 + argc as usize + usize::from(args.is_construct_call()));
    vp.push(jsapi::JSVal::from_object(callee));
    vp.push(jsapi::JSVal::from_object(this));
    for i in 0..argc {
        vp.push(v8_to_jsval(scope, args.get(i)));
    }
    let op = if args.is_construct_call() {
        vp.push(v8_to_jsval(scope, args.new_target()));
        construct.expect("V8 rejects new on non-constructors")
    } else {
        op
    };
    let previous = CONSTRUCTING.with(|slot| {
        slot.replace(if args.is_construct_call() {
            vp.as_mut_ptr()
        } else {
            ptr::null_mut()
        })
    });
    let ok = v8_glue::in_caller_scope(scope, || {
        // SAFETY: `vp` follows the native call layout and stays live for the call.
        unsafe { op(dummy_cx(), argc as u32, vp.as_mut_ptr()) }
    });
    CONSTRUCTING.with(|slot| slot.set(previous));
    finish_native(scope, ok, &vp, &mut rv);
}

pub(crate) fn finish_native(
    scope: &v8::PinScope,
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
pub(crate) fn throw_pending(scope: &v8::PinScope) {
    let pending = v8_glue::get_pending_exception();
    if pending.is_some() {
        v8_glue::clear_pending_exception();
    } else {
        trace("native failed without a pending exception");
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

fn define_array_method(obj: *mut jsapi::JSObject, method: &jsapi::JSFunctionSpec) -> Option<()> {
    if method.selfHostedName.is_null() {
        return Some(());
    }
    // SAFETY: codegen emits static NUL-terminated self-hosted names.
    let builtin = match unsafe { std::ffi::CStr::from_ptr(method.selfHostedName) }.to_bytes() {
        b"$ArrayValues" => "values",
        b"ArrayKeys" => "keys",
        b"ArrayEntries" => "entries",
        b"ArrayForEach" => "forEach",
        _ => return Some(()),
    };
    let attrs = attributes(method.flags.into());
    v8_glue::with_scope(|cs| {
        // Use the current realm's Array.prototype, not the global Array binding.
        let prototype = v8::Array::new(cs, 0).get_prototype(cs)?;
        let prototype = v8::Local::<v8::Object>::try_from(prototype).ok()?;
        let value = prototype.get(cs, v8::String::new(cs, builtin)?.into())?;
        // Codegen encodes well-known symbols as SymbolCode + 1, not C strings.
        let name = unsafe { method.name.string_ } as *const u8;
        if name as usize == jsapi::SymbolCode::iterator as usize + 1 {
            let key = v8::Symbol::get_iterator(cs);
            object_local(cs, obj)?
                .define_own_property(cs, key.into(), value, attrs)?
                .then_some(())
        } else if let Some(name) = v8_glue::property_name_from_raw(name) {
            define_data(cs, obj, &name, v8_to_jsval(cs, value), attrs)
        } else {
            Some(())
        }
    })
}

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
        if method.call.op.is_none() {
            define_array_method(obj, method).ok_or(())?;
            continue;
        }
        let Some(name) = v8_glue::property_name_from_raw(name_ptr) else {
            continue;
        };
        v8_glue::with_scope(|cs| {
            let value = native_function(cs, &name, method.call, method.nargs.into())?;
            define_data(cs, obj, &name, value, attributes(method.flags.into()))
        })
        .ok_or(())?;
    }
    Ok(())
}

/// Call information for a function object handle, for the generic binding bodies.
pub(crate) fn function_jitinfo(handle: *mut jsapi::JSObject) -> *const jsapi::JSJitInfo {
    FUNCTIONS
        .with(|f| f.borrow().get(&(handle as usize)).copied())
        .unwrap_or(ptr::null())
}
