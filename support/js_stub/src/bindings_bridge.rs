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
use crate::v8_glue;
use rusty_v8 as v8;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ptr;

type Native = jsapi::NativeCallback;

// Generated bindings are static. Share the recipe across realms, never the
// function object. Only invoked bindings need a callee in the JSAPI tables.
type BindingKey = (String, usize, *const jsapi::JSJitInfo, i32);
type BindingTemplates = indexmap::IndexMap<BindingKey, (Native, v8::Global<v8::FunctionTemplate>)>;
struct BindingCallees {
    context: v8::Weak<v8::Context>,
    global: Option<*mut jsapi::JSObject>,
    handles: RefCell<Vec<Option<(Native, *mut jsapi::JSObject, *const jsapi::JSJitInfo)>>>,
}

thread_local! {
    static BINDINGS: RefCell<BindingTemplates> = RefCell::new(BindingTemplates::new());
    static LAST_CALLEES: RefCell<std::rc::Weak<BindingCallees>> = const { RefCell::new(std::rc::Weak::new()) };
    static ACTIVE_BINDING: std::cell::Cell<(*mut jsapi::JSObject, *const jsapi::JSJitInfo)> =
        const { std::cell::Cell::new((ptr::null_mut(), ptr::null())) };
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
/// Define Window members through V8's global proxy. Its visible prototype is
/// inherited by the global, so defining them there loses own descriptors.
pub(crate) use v8_glue::object_local;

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
    Some(v8_glue::store_object_in_context(scope, obj))
}

// ── Values ────────────────────────────────────────────────────────────────

thread_local! {
    // Keep Symbol identity and arbitrary-width BigInts across WebIDL `any`.
    static NATIVE_PRIMITIVES: RefCell<indexmap::IndexSet<v8::Global<v8::Value>>> =
        RefCell::new(indexmap::IndexSet::new());
}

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
    } else if val.is_number() {
        Some(v8::Number::new(scope, val.to_number()).into())
    } else if val.is_string() {
        v8_glue::string_value(scope, val.to_string())
    } else if val.is_object() {
        v8_glue::object_value(scope, val.to_object())
    } else if let Some(index) = val.native_primitive_index() {
        NATIVE_PRIMITIVES
            .with_borrow(|values| Some(v8::Local::new(scope, values.get_index(index)?)))
    } else {
        None
    }
}

pub(crate) fn owned_string(
    scope: &v8::PinScope,
    s: v8::Local<v8::String>,
) -> v8_glue::CallbackString {
    if s.contains_only_onebyte() {
        v8_glue::CallbackString::Utf8(s.to_rust_string_lossy(scope))
    } else {
        let mut units = vec![0; s.length()];
        s.write_v2(scope, 0, &mut units, v8::WriteFlags::empty());
        v8_glue::CallbackString::Utf16(units)
    }
}

pub(crate) fn owned_bytes(scope: &v8::PinScope, s: v8::Local<v8::String>) -> Option<Vec<u8>> {
    s.contains_only_onebyte().then(|| {
        let mut bytes = vec![0; s.length()];
        s.write_one_byte_v2(scope, 0, &mut bytes, v8::WriteFlags::empty());
        bytes
    })
}

pub(crate) fn v8_to_jsval<'a, 'b>(
    scope: &v8::PinScope<'a, '_>,
    value: v8::Local<'b, v8::Value>,
) -> jsapi::JSVal {
    if let Ok(number) = v8::Local::<v8::Number>::try_from(value) {
        crate::jsval::DoubleValue(number.value())
    } else if value.is_undefined() {
        jsapi::JSVal::undefined()
    } else if value.is_null() {
        jsapi::JSVal::null()
    } else if value.is_boolean() {
        jsapi::JSVal::from_bool(value.boolean_value(scope))
    } else if value.is_big_int() || value.is_symbol() {
        NATIVE_PRIMITIVES.with_borrow_mut(|values| {
            let (index, _) = values.insert_full(v8::Global::new(scope, value));
            jsapi::JSVal::from_native_primitive(index)
        })
    } else {
        string_or_object(scope, value).unwrap_or_else(jsapi::JSVal::undefined)
    }
}

// Neither checked cast coerces a value. A miss leaves it untouched for WebIDL.
fn string_or_object(scope: &v8::PinScope, value: v8::Local<v8::Value>) -> Option<jsapi::JSVal> {
    if let Ok(string) = v8::Local::<v8::String>::try_from(value) {
        let handle = v8_glue::store_string(scope, string);
        return Some(jsapi::JSVal::from_string(handle));
    }
    let obj = v8::Local::<v8::Object>::try_from(value).ok()?;
    Some(match handle_for_object(scope, obj) {
        Some(handle) => jsapi::JSVal::from_object(handle),
        None => jsapi::JSVal::undefined(),
    })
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
        let mut current = if expando.is_object() {
            v8_glue::object_local(hs, expando.to_object())?
        } else {
            let prototype = v8_glue::get_prototype(obj);
            if prototype.is_null() {
                return None;
            }
            v8_glue::object_local(hs, prototype)?
        };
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
        let target = v8_glue::object_local(hs, obj)?;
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

/// Resolve Window proxies for native calls without treating their prototypes
/// as Window instances.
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
    v8_glue::native_receiver(scope, this)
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
        if matches!(spec.kind_, jsapi::JSPropertySpec_Kind::Value) {
            let value = unsafe { spec.u.value };
            let value = match value.type_ {
                jsapi::JSPropertySpec_ValueWrapper_Type::Int32 => {
                    jsapi::JSVal::from_int32(unsafe { value.__bindgen_anon_1.int32 })
                },
                jsapi::JSPropertySpec_ValueWrapper_Type::Double => {
                    crate::jsval::DoubleValue(unsafe { value.__bindgen_anon_1.double_ })
                },
                _ => {
                    let text = unsafe {
                        std::ffi::CStr::from_ptr(value.__bindgen_anon_1.string).to_string_lossy()
                    };
                    v8_glue::string_to_jsval(&text)
                },
            };
            v8_glue::with_scope(|cs| {
                let attrs = attributes(spec.attributes_);
                if name_ptr.addr() == jsapi::SymbolCode::toStringTag as usize + 1 {
                    let tag = v8::Symbol::get_to_string_tag(cs);
                    return object_local(cs, obj)?
                        .define_own_property(cs, tag.into(), jsval_to_v8(cs, value)?, attrs)?
                        .then_some(());
                }
                let name = v8_glue::property_name_from_raw(name_ptr)?;
                define_data(cs, obj, &name, value, attrs)
            })
            .ok_or(())?;
            continue;
        }

        let Some(name) = v8_glue::property_name_from_raw(name_ptr) else {
            continue;
        };
        let getter = unsafe { spec.u.accessors.getter.native };
        let setter = unsafe { spec.u.accessors.setter.native };
        if getter.op.is_none() && setter.op.is_none() {
            continue;
        }
        v8_glue::with_scope(|cs| {
            let target = object_local(cs, obj)?;
            let key = v8::String::new(cs, &name)?;
            let mut descriptor = v8::PropertyDescriptor::new_from_get_set(
                binding_function(cs, format!("get {name}"), getter, 0)?,
                binding_function(cs, format!("set {name}"), setter, 1)?,
            );
            descriptor.set_enumerable(spec.attributes_ & jsapi::JSPROP_ENUMERATE != 0);
            descriptor.set_configurable(spec.attributes_ & jsapi::JSPROP_PERMANENT == 0);
            target.define_property(cs, key.into(), &descriptor)?.then_some(())
        })
        .ok_or(())?;
    }
    Ok(())
}

fn binding_function<'s>(
    cs: &v8::PinScope<'s, '_>,
    name: String,
    wrapper: jsapi::JSNativeWrapper,
    length: i32,
) -> Option<v8::Local<'s, v8::Value>> {
    let Some(op) = wrapper.op else {
        return Some(v8::undefined(cs).into());
    };
    let function_name = v8::String::new(cs, &name)?;
    let template = BINDINGS.with_borrow_mut(|templates| {
        let entry = templates.entry((name, op as usize, wrapper.info, length));
        let index = u32::try_from(entry.index()).ok()?;
        let (_, template) = entry.or_insert_with(|| {
            let template = v8::FunctionTemplate::builder(binding_callback)
                .data(v8::Integer::new_from_unsigned(cs, index).into())
                .constructor_behavior(v8::ConstructorBehavior::Throw)
                .length(length)
                .build(cs);
            (op, v8::Global::new(cs, template))
        });
        Some(v8::Local::new(cs, &*template))
    })?;
    let function = template.get_function(cs)?;
    function.set_name(function_name);
    Some(function.into())
}

fn binding_callback(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    rv: v8::ReturnValue,
) {
    let Some(index) = args.data().uint32_value(scope) else {
        return;
    };
    let index = index as usize;
    let context = scope.get_current_context();
    // A saved method can run in a different realm from its caller. The V8
    // context owns the table; neither weak reference keeps a page alive.
    let hit = LAST_CALLEES.with_borrow(std::rc::Weak::upgrade);
    let callees = hit.filter(|c| c.context == context).unwrap_or_else(|| {
        let callees = context.get_slot::<BindingCallees>().unwrap_or_else(|| {
            let callees = std::rc::Rc::new(BindingCallees {
                context: v8::Weak::new(scope, context),
                global: v8_glue::object_handle(scope, context.global(scope)),
                handles: RefCell::default(),
            });
            context.set_slot(callees.clone());
            callees
        });
        LAST_CALLEES.set(std::rc::Rc::downgrade(&callees));
        callees
    });
    let _realm = callees.global
        .filter(|&global| global != v8_glue::current_global_object())
        .map(|global| crate::realm::AutoRealm::new((), global));
    let cached = callees.handles.borrow().get(index).copied().flatten();
    let (op, callee, info) = if let Some(call) = cached {
        call
    } else {
        let Some(call) = BINDINGS.with_borrow(|templates| {
            let ((_, _, info, _), (op, template)) = templates.get_index(index)?;
            let function = v8::Local::new(scope, template).get_function(scope)?;
            let handle = handle_for_object(scope, function.into())?;
            Some((*op, handle, *info))
        }) else {
            return;
        };
        let mut handles = callees.handles.borrow_mut();
        if handles.len() <= index {
            handles.resize(index + 1, None);
        }
        handles[index] = Some(call);
        call
    };
    // Generic bindings ask for the current callee's static metadata. Nested JS
    // calls can enter another realm before the outer callback returns.
    let previous = ACTIVE_BINDING.replace((callee, info));
    // SAFETY: generated binding metadata is static, or null for plain callbacks.
    let binding = unsafe { info.as_ref() }.map(|info| &info.__bindgen_anon_1);
    invoke_native(scope, args, rv, op, callee, None, binding);
    ACTIVE_BINDING.set(previous);
}

struct HolderProperty {
    key: v8::Global<v8::Name>,
    kind: HolderValue,
    enumerable: bool,
    configurable: bool,
}

enum HolderValue {
    Data(v8::Global<v8::Value>, bool),
    Accessor(v8::Global<v8::Value>, v8::Global<v8::Value>),
}

/// Only generated, private WebIDL holders are immutable. Keep their functions
/// in the originating context and never cache page-owned descriptors.
#[derive(Default)]
struct Unforgeables(RefCell<HashMap<usize, std::rc::Rc<[HolderProperty]>>>);

pub(crate) fn copy_own_properties(
    target: *mut jsapi::JSObject,
    source: *mut jsapi::JSObject,
) -> bool {
    copy_properties(target, source, false)
}

pub(crate) fn install_unforgeables(
    target: *mut jsapi::JSObject,
    source: *mut jsapi::JSObject,
) -> bool {
    copy_properties(target, source, true)
}

fn copy_properties(
    target: *mut jsapi::JSObject,
    source: *mut jsapi::JSObject,
    cache: bool,
) -> bool {
    v8_glue::with_scope(|cs| {
        let destination = object_local(cs, target)?;
        let properties = if cache {
            let context = cs.get_current_context();
            let holders = context.get_slot::<Unforgeables>().unwrap_or_else(|| {
                let holders = std::rc::Rc::new(Unforgeables::default());
                context.set_slot(holders.clone());
                holders
            });
            let cached = holders.0.borrow().get(&(source as usize)).cloned();
            if let Some(properties) = cached {
                properties
            } else {
                let properties = holder_properties(cs, object_local(cs, source)?)?;
                holders
                    .0
                    .borrow_mut()
                    .insert(source as usize, properties.clone());
                properties
            }
        } else {
            holder_properties(cs, object_local(cs, source)?)?
        };
        for entry in properties.iter() {
            let mut property = match &entry.kind {
                HolderValue::Data(value, writable) => {
                    v8::PropertyDescriptor::new_from_value_writable(
                        v8::Local::new(cs, value),
                        *writable,
                    )
                },
                HolderValue::Accessor(get, set) => v8::PropertyDescriptor::new_from_get_set(
                    v8::Local::new(cs, get),
                    v8::Local::new(cs, set),
                ),
            };
            property.set_enumerable(entry.enumerable);
            property.set_configurable(entry.configurable);
            destination
                .define_property(cs, v8::Local::new(cs, &entry.key), &property)?
                .then_some(())?;
        }
        Some(())
    })
    .is_some()
}

fn holder_properties(
    cs: &v8::PinScope,
    holder: v8::Local<v8::Object>,
) -> Option<std::rc::Rc<[HolderProperty]>> {
    let keys = holder.get_own_property_names(
        cs,
        v8::GetPropertyNamesArgs {
            property_filter: v8::PropertyFilter::ALL_PROPERTIES,
            key_conversion: v8::KeyConversionMode::ConvertToString,
            ..Default::default()
        },
    )?;
    let mut entries = Vec::with_capacity(keys.length() as usize);
    for index in 0..keys.length() {
        let key = v8::Local::<v8::Name>::try_from(keys.get_index(cs, index)?).ok()?;
        let desc =
            v8::Local::<v8::Object>::try_from(holder.get_own_property_descriptor(cs, key)?).ok()?;
        let field = |name| desc.get(cs, v8::String::new(cs, name)?.into());
        let value = v8::String::new(cs, "value")?;
        let kind = if desc.has_own_property(cs, value.into())? {
            HolderValue::Data(
                v8::Global::new(cs, desc.get(cs, value.into())?),
                field("writable")?.is_true(),
            )
        } else {
            HolderValue::Accessor(
                v8::Global::new(cs, field("get")?),
                v8::Global::new(cs, field("set")?),
            )
        };
        entries.push(HolderProperty {
            key: v8::Global::new(cs, key),
            kind,
            enumerable: field("enumerable")?.is_true(),
            configurable: field("configurable")?.is_true(),
        });
    }
    Some(entries.into())
}

pub(crate) fn attributes(flags: u32) -> v8::PropertyAttribute {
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

pub(crate) fn create_function(
    cs: &v8::PinScope,
    name: &str,
    op: Native,
    construct: Option<Native>,
    length: i32,
    html_constructor: bool,
) -> Option<*mut jsapi::JSObject> {
    let index = CALLS.with(|calls| {
        let mut calls = calls.borrow_mut();
        let index = u32::try_from(calls.len()).ok()?;
        calls.push((op, ptr::null_mut(), construct));
        Some(index)
    })?;
    let data = v8::Integer::new_from_unsigned(cs, index);
    let function = v8::Function::builder(native_callback::<false>)
        .data(data.into())
        .constructor_behavior(if construct.is_some() {
            v8::ConstructorBehavior::Allow
        } else {
            v8::ConstructorBehavior::Throw
        })
        .length(length)
        .build(cs)?;
    function.set_name(v8::String::new(cs, name)?);
    // An ordinary V8 constructor reads newTarget.prototype to allocate `this`
    // before HTML can check the registry. Intercept only [[Construct]] instead.
    let public = if html_constructor {
        let handler = v8::Object::new(cs);
        handler.set_prototype(cs, v8::null(cs).into())?.then_some(())?;
        let trap = v8::Function::builder(native_callback::<true>)
            .data(data.into())
            .constructor_behavior(v8::ConstructorBehavior::Throw)
            .build(cs)?;
        let key = v8::String::new(cs, "construct")?;
        handler.create_data_property(cs, key.into(), trap.into())?.then_some(())?;
        v8::Proxy::new(cs, function.into(), handler)?.into()
    } else {
        function.into()
    };
    let handle = v8_glue::store_object(cs, public);
    CALLS.with(|calls| calls.borrow_mut()[index as usize].1 = handle);
    Some(handle)
}

fn native_callback<const HTML_TRAP: bool>(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    rv: v8::ReturnValue,
) {
    let Some(index) = args.data().uint32_value(scope) else {
        return;
    };
    let Some((op, callee, construct)) = CALLS.with(|t| t.borrow().get(index as usize).copied())
    else {
        return;
    };
    let _realm = v8_glue::enter_binding_realm(scope);
    if HTML_TRAP {
        // construct(target, argumentsList, newTarget). [HTMLConstructor] takes
        // no IDL arguments; the public proxy, not the target, is the callee.
        let mut vp = [
            jsapi::JSVal::from_object(callee),
            jsapi::JSVal::undefined(),
            v8_to_jsval(scope, args.get(2)),
        ];
        dispatch_native(scope, rv, construct.expect("HTML constructor"), &mut vp, true, None);
    } else {
        invoke_native(scope, args, rv, op, callee, construct, None);
    }
}

fn invoke_native(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    rv: v8::ReturnValue,
    op: Native,
    callee: *mut jsapi::JSObject,
    construct: Option<Native>,
    binding: Option<&jsapi::JSJitInfo__bindgen_ty_1>,
) {
    // V8 rejects `new` on every template without a construct callback.
    let constructing = construct.is_some() && args.is_construct_call();
    let receiver = if constructing {
        // WebIDL constructors create their own reflector using newTarget. Do not
        // permanently register V8's unused provisional receiver in the DOM map.
        jsapi::JSVal::undefined()
    } else {
        let Some(this) = receiver_handle(scope, args.this()) else {
            return;
        };
        jsapi::JSVal::from_object(this)
    };
    let argc = args.length() as usize;
    // Converting an ignored extra argument can permanently root its object.
    let argc = binding.and_then(|info| info.max_arguments)
        .map_or(argc, |max| argc.min(usize::from(max)));
    let callee = jsapi::JSVal::from_object(callee);
    let string_argument = binding.and_then(|info| info.string_argument);
    if !constructing
        && let Some(info) = binding
        && info.max_arguments.is_some()
        && !info.variadic_strings
        && !info.byte_string_pair
        && !info.text_encoder_into
        && info.optional_boolean.is_none()
        && info.numeric_arguments == 0
    {
        if argc == 0 {
            return dispatch_native(scope, rv, op, &mut [callee, receiver], false, None);
        }
        if argc == 1 && string_argument.is_none() {
            let value = args.get(0);
            let arg = if let Ok(number) = v8::Local::<v8::Number>::try_from(value) {
                Some(crate::jsval::DoubleValue(number.value()))
            } else {
                string_or_object(scope, value)
            };
            if let Some(arg) = arg {
                return dispatch_native(scope, rv, op, &mut [callee, receiver, arg], false, None);
            }
        }
        // Check the last slot before interning or rooting the first. Objects
        // must still reach the binding for receiver checks and ordered coercion.
        if let Some((index @ 0..=1, false)) = string_argument
            && argc == usize::from(index) + 1
            && let Ok(s) = v8::Local::<v8::String>::try_from(args.get(i32::from(index)))
        {
            let slot = jsapi::JSVal::from_string(ptr::null());
            let first = if index == 0 {
                Some(slot)
            } else {
                string_or_object(scope, args.get(0))
            };
            if let Some(first) = first {
                let mut vp = [callee, receiver, first, slot];
                let owned = Some((index, v8_glue::StringArgument::Dom(owned_string(scope, s))));
                return dispatch_native(scope, rv, op, &mut vp[..2 + argc], false, owned);
            }
        }
    }
    let len = 2 + argc + usize::from(constructing);
    // Callee, receiver and up to six arguments (e.g. canvas setTransform).
    let mut inline = [jsapi::JSVal::undefined(); 8];
    let mut overflow;
    let vp = if len <= inline.len() {
        &mut inline[..len]
    } else {
        overflow = vec![jsapi::JSVal::undefined(); len];
        overflow.as_mut_slice()
    };
    vp[0] = callee;
    vp[1] = receiver;
    // Only generated conversions that consume this exact slot as an owned
    // string can bypass interning. Other JSVals can escape the call.
    let mut setter_value = None;
    let mut strings = Vec::new();
    for i in 0..argc {
        let value = args.get(i as i32);
        // Preserve undefined for WebIDL omission and default handling.
        if binding.and_then(|info| info.optional_boolean).map(usize::from) == Some(i)
            && !value.is_undefined()
        {
            vp[2 + i] = jsapi::JSVal::from_bool(value.boolean_value(scope));
            continue;
        }
        if binding.is_some_and(|info| info.variadic_strings) {
            vp[2 + i] = jsapi::JSVal::from_string(ptr::null());
            let text = match v8::Local::<v8::String>::try_from(value) {
                Ok(s) => v8_glue::StringArgument::Dom(owned_string(scope, s)),
                // WebIDL checks the receiver before running any user coercions.
                Err(_) => v8_glue::StringArgument::Deferred(v8::Global::new(scope, value)),
            };
            if argc == 1 {
                setter_value = Some((0, text));
            } else {
                strings.push((i, text));
            }
            continue;
        }
        if i == 0 && argc == 2
            && binding.is_some_and(|info| info.text_encoder_into)
            && let Ok(s) = v8::Local::<v8::String>::try_from(value)
            && let Ok(view) = v8::Local::<v8::Uint8Array>::try_from(args.get(1))
            && view.byte_length() < s.length()
            && view.get_backing_store().is_some_and(|store| !store.is_resizable_by_user_javascript())
        {
            // Bound the copy only. Object coercion can change the view, and
            // WebIDL must still validate the destination before any write.
            // Every UTF-16 unit needs at least one byte. If the cut splits a
            // pair, neither the pair nor U+FFFD can fit in the last byte.
            let mut units = vec![0; view.byte_length()];
            if !units.is_empty() {
                s.write_v2(scope, 0, &mut units, v8::WriteFlags::empty());
            }
            vp[2] = jsapi::JSVal::from_string(ptr::null());
            let text = v8_glue::CallbackString::Utf16(units);
            setter_value = Some((0, v8_glue::StringArgument::Dom(text)));
            continue;
        }
        if let Some((index, is_bytes)) = string_argument
            && (usize::from(index) == i ||
                (i == 0 && binding.is_some_and(|info| info.byte_string_pair)))
            && let Ok(s) = v8::Local::<v8::String>::try_from(value)
        {
            vp[2 + i] = jsapi::JSVal::from_string(ptr::null());
            let argument = if is_bytes {
                // Defer rejection until earlier arguments have been coerced.
                v8_glue::StringArgument::Bytes(owned_bytes(scope, s))
            } else {
                v8_glue::StringArgument::Dom(owned_string(scope, s))
            };
            // Queue both primitives in WebIDL order. Mixed pairs still use one slot.
            if let Some((first, text)) = setter_value.take() {
                strings.push((usize::from(first), text));
                strings.push((i, argument));
            } else {
                setter_value = Some((i as u8, argument));
            }
            continue;
        }
        // Primitive string ToNumber cannot run user code. Leave objects,
        // BigInts and range checks to the ordered WebIDL conversions.
        if i < 8 && binding.is_some_and(|info| info.numeric_arguments & (1 << i) != 0)
            && value.is_string()
        {
            let Some(number) = value.number_value(scope) else {
                return;
            };
            vp[2 + i] = crate::jsval::DoubleValue(number);
            continue;
        }
        vp[2 + i] = v8_to_jsval(scope, value);
    }
    if !strings.is_empty() {
        setter_value = Some((0, v8_glue::StringArgument::Variadic(strings.into_iter())));
    }
    let op = if constructing {
        vp[2 + argc] = v8_to_jsval(scope, args.new_target());
        construct.expect("V8 rejects new on non-constructors")
    } else {
        op
    };
    dispatch_native(scope, rv, op, vp, constructing, setter_value);
}

fn dispatch_native(
    scope: &mut v8::PinScope,
    mut rv: v8::ReturnValue,
    op: Native,
    vp: &mut [jsapi::JSVal],
    constructing: bool,
    setter_value: Option<(u8, v8_glue::StringArgument)>,
) {
    let argc = vp.len() - 2 - usize::from(constructing);
    let previous = CONSTRUCTING.with(|slot| {
        slot.replace(if constructing {
            vp.as_mut_ptr()
        } else {
            ptr::null_mut()
        })
    });
    v8_glue::with_return_slot(vp.as_mut_ptr(), || {
        if let Some((index, value)) = setter_value {
            v8_glue::set_setter_string(index, value);
        }
        let ok = v8_glue::in_caller_scope(scope, || {
            // SAFETY: `vp` follows the native call layout and stays live for the call.
            unsafe { op(dummy_cx(), argc as u32, vp.as_mut_ptr()) }
        });
        CONSTRUCTING.with(|slot| slot.set(previous));
        finish_native(scope, ok, vp, &mut rv);
    });
}

pub(crate) fn finish_native(
    scope: &v8::PinScope,
    ok: bool,
    vp: &[jsapi::JSVal],
    rv: &mut v8::ReturnValue,
) {
    if !ok {
        throw_pending(scope);
    } else if vp[0].is_int32() {
        rv.set_int32(vp[0].to_int32());
    } else if vp[0].is_number() {
        rv.set_double(vp[0].to_number());
    } else if vp[0].is_undefined() {
        rv.set_undefined();
    } else if vp[0].is_boolean() {
        rv.set_bool(vp[0].to_boolean());
    } else if let Some(value) = callback_value(scope, vp[0]) {
        rv.set(value);
    } else {
        rv.set_undefined();
    }
}

pub(crate) fn callback_value<'s>(
    scope: &v8::PinScope<'s, '_>,
    value: jsapi::JSVal,
) -> Option<v8::Local<'s, v8::Value>> {
    if value.is_string() && value.to_string().is_null() {
        #[cfg(target_endian = "little")]
        const SHORT: usize = 64;
        v8_glue::take_return_string().and_then(|text| match text {
            // Below 16 bytes rusty_v8 already skips its heap-backed transcode.
            #[cfg(target_endian = "little")]
            v8_glue::CallbackString::Utf8(text) if (16..=4096).contains(&text.len()) => {
                let kind = v8::NewStringType::Normal;
                if text.is_ascii() {
                    return v8::String::new_from_one_byte(scope, text.as_bytes(), kind);
                }
                // V8 narrows Latin-1 itself. Avoid a speculative Latin-1 decode.
                // Bound heap scratch to 8 KiB. NewFromTwoByte copies before returning.
                let mut stack;
                let mut heap;
                let units: &mut [u16] = if text.len() <= SHORT {
                    stack = [0u16; SHORT];
                    &mut stack
                } else {
                    heap = vec![0u16; text.len()];
                    &mut heap
                };
                // SAFETY: String is valid UTF-8 and each input byte has an output slot.
                let len = unsafe {
                    v8::simdutf::convert_valid_utf8_to_utf16le(text.as_bytes(), units)
                };
                v8::String::new_from_two_byte(scope, &units[..len], kind)
            },
            v8_glue::CallbackString::Utf8(text) => v8::String::new(scope, &text),
            v8_glue::CallbackString::Utf16(units) => {
                v8::String::new_from_two_byte(scope, &units, v8::NewStringType::Normal)
            },
        }).map(Into::into)
    } else {
        jsval_to_v8(scope, value)
    }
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
        let value = v8_glue::realm_array_method(cs, builtin)?;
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
            let key = v8::String::new(cs, &name)?;
            let value = binding_function(cs, name, method.call, method.nargs.into())?;
            object_local(cs, obj)?
                .define_own_property(cs, key.into(), value, attributes(method.flags.into()))?
                .then_some(())
        })
        .ok_or(())?;
    }
    Ok(())
}

/// Call information for a function object handle, for the generic binding bodies.
pub(crate) fn function_jitinfo(handle: *mut jsapi::JSObject) -> *const jsapi::JSJitInfo {
    let (callee, info) = ACTIVE_BINDING.get();
    if handle == callee { info } else { ptr::null() }
}

#[test]
fn capped_argument_preserves_numbers_and_the_enclosing_constructor() {
    use std::sync::LazyLock;

    static INFO: LazyLock<jsapi::JSJitInfo> = LazyLock::new(|| jsapi::JSJitInfo {
        __bindgen_anon_1: jsapi::JSJitInfo__bindgen_ty_1 {
            max_arguments: Some(1),
            ..Default::default()
        },
        __bindgen_anon_2: jsapi::JSJitInfo__bindgen_ty_2 { protoID: 34 },
        __bindgen_anon_3: jsapi::JSJitInfo__bindgen_ty_3 { depth: 1 },
        _bitfield_align_1: [],
        _bitfield_1: jsapi::__BindgenBitfieldUnit::new([0; 4]),
    });

    unsafe extern "C" fn echo(_: *mut jsapi::JSContext, argc: u32, vp: *mut jsapi::JSVal) -> bool {
        if argc != 1 {
            return false;
        }
        // SAFETY: dispatch_native owns the frame through the nested conversion.
        let args = unsafe { jsapi::CallArgs::from_vp(vp, argc) };
        let value = args.get(0).get();
        if args.is_constructing() {
            if !args.thisv().get().is_undefined() || v8_glue::to_number(value) != Ok(-2.5) {
                return false;
            }
            // SAFETY: the same frame is still live. Re-read its constructor flag after re-entry.
            let resumed = unsafe { jsapi::CallArgs::from_vp(vp, argc) };
            if !resumed.is_constructing() || resumed.get(0).get() != value {
                return false;
            }
            resumed.rval().set(resumed.new_target().get());
        } else {
            if args.thisv().get().to_object() != v8_glue::current_global_object() {
                return false;
            }
            args.rval().set(value);
        }
        true
    }

    let global = v8_glue::create_dom_global(ptr::null_mut(), ptr::null(), ptr::null_mut());
    let method = jsapi::JSFunctionSpec {
        name: jsapi::JSPropertySpec_Name {
            string_: c"echoOne".as_ptr(),
        },
        call: jsapi::JSNativeWrapper {
            op: Some(echo),
            info: &*INFO,
        },
        nargs: 1,
        flags: jsapi::JSPROP_ENUMERATE as u16,
        selfHostedName: ptr::null(),
    };
    define_methods(global, &[method]).unwrap();
    let ctor = v8_glue::with_scope(|s| create_function(s, "Outer", echo, Some(echo), 1, false));
    assert!(v8_glue::set_property(
        global,
        "Outer",
        jsapi::JSVal::from_object(ctor.unwrap())
    ));
    let check = v8_glue::evaluate_to_string(
        r#"(() => {
            const g = globalThis, marker = Error('coercion'), Other = function() {};
            let hints = '';
            g.seen = { [Symbol.toPrimitive]() { throw marker; } };
            g.ignored = { [Symbol.toPrimitive]() { throw Error('extra'); } };
            const values = [-0, 0, NaN, 19, -2.5, 2**32 + 1, Number.MIN_VALUE, Infinity, -Infinity,
                            '17', 'x\0\ud800', Object(-0), g.seen, null, undefined, false, 1n, Symbol()];
            for (const [i, value] of values.entries()) {
                if (!Object.is(g.echoOne(value), value) ||
                    !Object.is(g.echoOne(value, g.ignored), value)) return 'identity ' + i;
            }
            const token = { [Symbol.toPrimitive](hint) {
                hints += hint;
                if (!Object.is(g.echoOne(-0, g.ignored), -0) || !Number.isNaN(g.echoOne(NaN)))
                    throw Error('nested number');
                return g.echoOne(-2.5);
            } };
            if (Reflect.construct(g.Outer, [token], Other) !== Other || hints !== 'number')
                return 'new.target or coercion';
            try { new g.Outer(g.seen); return 'missing throw'; }
            catch (e) { if (e !== marker) return 'exception identity'; }
            return Object.is(g.echoOne(-0), -0) ? 'ok' : 'after throw';
        })()"#,
    );
    assert_eq!(check.as_deref(), Some("ok"));

    // Checking argc alone misses a bridge that registers the extra object and then truncates.
    v8_glue::with_scope(|scope| {
        let window = scope.get_current_context().global(scope);
        for (name, registered) in [("seen", true), ("ignored", false)] {
            let key = v8::String::new(scope, name).unwrap();
            let value = window.get(scope, key.into()).unwrap();
            let object = v8::Local::<v8::Object>::try_from(value).unwrap();
            assert_eq!(
                v8_glue::object_handle(scope, object).is_some(),
                registered,
                "{name}"
            );
        }
    });
}
