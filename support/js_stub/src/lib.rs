// V8-backed JS engine bridge — replaces mozjs SpiderMonkey FFI.
// Uses rusty_v8 with thread-local isolates and persistent handles.

#[macro_use]
mod macros;

#[cfg(feature = "v8")]
pub mod v8_glue;

#[cfg(feature = "v8")]
pub(crate) mod bindings_bridge;

#[cfg(feature = "v8")]
mod sequence;

#[cfg(feature = "v8")]
pub mod structured_clone;

use std::cell::{RefCell, UnsafeCell};
use std::collections::HashMap;
use std::ptr;
use std::sync::Once;

#[cfg(feature = "v8")]
use rusty_v8 as v8;
#[cfg(feature = "v8")]
static V8_INIT: Once = Once::new();
#[cfg(feature = "v8")]
thread_local! {
    static V8_ISOLATE: RefCell<Option<v8::OwnedIsolate>> = RefCell::new(None);
    static V8_CONTEXTS: RefCell<HashMap<usize, v8::Global<v8::Context>>> = RefCell::new(HashMap::new());
}

#[cfg(feature = "v8")]
/// Servo does not create isolated agent clusters or transport shared stores yet.
pub const CROSS_ORIGIN_ISOLATED: bool = false;

/// V8 can finish work such as WebAssembly compilation on a background thread
/// while the owning event loop is asleep. Post a turn there, never run it here.
#[cfg(feature = "v8")]
pub mod foreground {
    use super::{V8_ISOLATE, v8};
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::sync::{Arc, LazyLock, Mutex};
    use std::thread::{self, ThreadId};
    use std::time::{Duration, Instant};

    type Post = Arc<dyn Fn(v8::Task, Instant) + Send + Sync>;
    static ROUTES: LazyLock<Mutex<HashMap<usize, Post>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    pub struct Task {
        pub deadline: Instant,
        owner: ThreadId,
        task: v8::Task,
    }

    impl Task {
        pub fn run(self) {
            assert_eq!(self.owner, thread::current().id());
            // The event loop performs the checkpoint after this task returns.
            let _defer = super::v8_glue::promises::defer_until_script_cleanup()
                .expect("V8 foreground tasks require an empty JS stack");
            self.task.run();
        }
    }

    /// Register the current thread's isolate only for the lifetime of its event loop.
    #[must_use]
    pub fn register(post: impl Fn(Task) + Send + Sync + 'static) -> impl Drop {
        struct Registration(*mut c_void);
        impl Drop for Registration {
            fn drop(&mut self) {
                let _route = ROUTES.lock().unwrap().remove(&self.0.addr());
            }
        }

        let ptr: *mut c_void = V8_ISOLATE.with_borrow(|isolate| {
            let isolate = isolate.as_ref().expect("script thread has a V8 isolate");
            // SAFETY: rusty_v8's UnsafeRawIsolatePtr is transparent over a pointer.
            // Only compare its address with PlatformImpl's opaque key, never dereference it.
            unsafe { std::mem::transmute(isolate.as_raw_isolate_ptr()) }
        });
        let owner = thread::current().id();
        let route: Post = Arc::new(move |task, deadline| {
            post(Task {
                deadline,
                owner,
                task,
            })
        });
        let previous = ROUTES.lock().unwrap().insert(ptr.addr(), route);
        assert!(previous.is_none(), "one foreground queue per isolate");
        Registration(ptr)
    }

    pub(super) struct Platform;

    impl v8::PlatformImpl for Platform {
        fn post_task(&self, isolate: *mut c_void, task: v8::Task) {
            self.post_delayed_task(isolate, task, 0.0);
        }

        fn post_non_nestable_task(&self, isolate: *mut c_void, task: v8::Task) {
            self.post_task(isolate, task);
        }

        fn post_delayed_task(&self, isolate: *mut c_void, task: v8::Task, delay: f64) {
            let Ok(delay) = Duration::try_from_secs_f64(delay) else {
                return;
            };
            let Some(deadline) = Instant::now().checked_add(delay) else {
                return;
            };
            // Release the lock before posting or destroying a task. A late post
            // after shutdown has no event loop and must never run on the caller.
            let route = ROUTES.lock().unwrap().get(&isolate.addr()).cloned();
            if let Some(post) = route {
                post(task, deadline);
            }
        }

        fn post_non_nestable_delayed_task(&self, isolate: *mut c_void, task: v8::Task, delay: f64) {
            self.post_delayed_task(isolate, task, delay);
        }

        // Idle tasks are disabled; the trait default would run them inline.
        fn post_idle_task(&self, _: *mut c_void, _: v8::IdleTask) {}
    }
}

#[cfg(feature = "v8")]
pub fn ensure_v8() {
    V8_INIT.call_once(|| {
        if !CROSS_ORIGIN_ISOLATED {
            // V8 requires an embedder opt-in for each context under this flag.
            v8::V8::set_flags_from_string("--enable-sharedarraybuffer-per-context");
        }
        // Unlike V8's default platform, rusty_v8's custom platform counts the
        // foreground CPU in its automatic worker count.
        let workers = std::thread::available_parallelism()
            .map_or(1, |cpus| (cpus.get() - 1).clamp(1, 16) as u32);
        let platform =
            v8::new_custom_platform(workers, false, false, foreground::Platform).make_shared();
        v8::V8::initialize_platform(platform);
        v8::V8::initialize();
    });
}

// ── Core types ──────────────────────────────────────────────────────────────

#[expect(non_snake_case, reason = "Servo callers use the generated glue names")]
pub mod glue {
    use super::jsapi;
    use std::cell::RefCell;
    use std::collections::HashMap;

    // ── type definitions ──

    pub type PropertyPresence = unsafe extern "C" fn(
        *mut jsapi::JSContext,
        jsapi::HandleObject<'_>,
        jsapi::HandleId<'_>,
        *mut bool,
    ) -> bool;

    #[repr(C)]
    pub struct ProxyTraps {
        // None for ordinary properties, Some(writable) for WebIDL getters.
        pub indexed: Option<bool>,
        pub named: Option<bool>,
        // The native definer must also reject names hidden by the prototype.
        pub supports_name: Option<PropertyPresence>,
        pub named_deleter: bool,
        pub override_builtins: bool,
        pub enter:
            Option<unsafe extern "C" fn(*mut jsapi::JSContext, *mut jsapi::JSObject) -> bool>,
        pub getOwnPropertyDescriptor: Option<
            unsafe extern "C" fn(
                *mut jsapi::JSContext,
                jsapi::HandleObject<'_>,
                jsapi::HandleId<'_>,
                jsapi::MutableHandle<'_, jsapi::PropertyDescriptor>,
                *mut bool,
            ) -> bool,
        >,
        pub defineProperty: Option<
            unsafe extern "C" fn(
                *mut jsapi::JSContext,
                jsapi::HandleObject<'_>,
                jsapi::HandleId<'_>,
                jsapi::Handle<'_, jsapi::PropertyDescriptor>,
                *mut jsapi::ObjectOpResult,
            ) -> bool,
        >,
        pub ownPropertyKeys: Option<
            unsafe extern "C" fn(
                *mut jsapi::JSContext,
                jsapi::HandleObject<'_>,
                jsapi::MutableHandleIdVector,
            ) -> bool,
        >,
        pub delete_: Option<
            unsafe extern "C" fn(
                *mut jsapi::JSContext,
                jsapi::HandleObject<'_>,
                jsapi::HandleId<'_>,
                *mut jsapi::ObjectOpResult,
            ) -> bool,
        >,
        pub enumerate: Option<
            unsafe extern "C" fn(
                *mut jsapi::JSContext,
                *mut jsapi::JSObject,
                *mut jsapi::ObjectOpResult,
            ) -> bool,
        >,
        pub getPrototypeIfOrdinary: Option<
            unsafe extern "C" fn(
                *mut jsapi::JSContext,
                jsapi::HandleObject<'_>,
                *mut bool,
                jsapi::MutableHandleObject<'_>,
            ) -> bool,
        >,
        pub getPrototype: Option<
            for<'a, 'b> unsafe extern "C" fn(
                *mut jsapi::JSContext,
                jsapi::HandleObject<'a>,
                jsapi::MutableHandleObject<'b>,
            ) -> bool,
        >,
        pub setPrototype: Option<
            for<'a, 'b> unsafe extern "C" fn(
                *mut jsapi::JSContext,
                jsapi::HandleObject<'a>,
                jsapi::HandleObject<'b>,
                *mut jsapi::ObjectOpResult,
            ) -> bool,
        >,
        pub setImmutablePrototype: Option<
            unsafe extern "C" fn(*mut jsapi::JSContext, *mut jsapi::JSObject, *mut bool) -> bool,
        >,
        pub preventExtensions: Option<
            unsafe extern "C" fn(
                *mut jsapi::JSContext,
                jsapi::HandleObject<'_>,
                *mut jsapi::ObjectOpResult,
            ) -> bool,
        >,
        pub isExtensible: Option<
            unsafe extern "C" fn(*mut jsapi::JSContext, jsapi::HandleObject<'_>, *mut bool) -> bool,
        >,
        pub has: Option<PropertyPresence>,
        pub get: Option<
            unsafe extern "C" fn(
                *mut jsapi::JSContext,
                jsapi::HandleObject<'_>,
                jsapi::HandleValue<'_>,
                jsapi::HandleId<'_>,
                jsapi::MutableHandleValue<'_>,
            ) -> bool,
        >,
        pub set: Option<
            for<'a, 'b, 'c, 'd> unsafe extern "C" fn(
                *mut jsapi::JSContext,
                jsapi::HandleObject<'a>,
                jsapi::HandleId<'b>,
                jsapi::HandleValue<'c>,
                jsapi::HandleValue<'d>,
                *mut jsapi::ObjectOpResult,
            ) -> bool,
        >,
        pub call: Option<
            unsafe extern "C" fn(
                *mut jsapi::JSContext,
                jsapi::HandleObject<'_>,
                *mut std::ffi::c_void,
                *const jsapi::JSJitMethodCallArgs,
            ) -> bool,
        >,
        pub construct: Option<
            unsafe extern "C" fn(
                *mut jsapi::JSContext,
                *mut jsapi::JSObject,
                *const jsapi::JSVal,
                *mut jsapi::JSVal,
            ) -> bool,
        >,
        pub hasOwn: Option<PropertyPresence>,
        pub getOwnEnumerablePropertyKeys: Option<
            unsafe extern "C" fn(
                *mut jsapi::JSContext,
                jsapi::HandleObject<'_>,
                jsapi::MutableHandleIdVector,
            ) -> bool,
        >,
        pub nativeCall: Option<
            unsafe extern "C" fn(
                *mut jsapi::JSContext,
                *mut jsapi::JSObject,
                bool,
                *const jsapi::JSVal,
                *mut jsapi::JSVal,
            ) -> bool,
        >,
        pub objectClassIs: Option<
            unsafe extern "C" fn(
                *mut jsapi::JSContext,
                *mut jsapi::JSObject,
                u32,
                *mut bool,
            ) -> bool,
        >,
        pub className: Option<
            unsafe extern "C" fn(
                *mut jsapi::JSContext,
                jsapi::HandleObject<'_>,
            ) -> *const std::os::raw::c_char,
        >,
        pub fun_toString: Option<
            unsafe extern "C" fn(
                *mut jsapi::JSContext,
                *mut jsapi::JSObject,
                bool,
            ) -> *mut jsapi::JSString,
        >,
        pub boxedValue_unbox: Option<
            unsafe extern "C" fn(
                *mut jsapi::JSContext,
                *mut jsapi::JSObject,
                *mut jsapi::JSVal,
            ) -> bool,
        >,
        pub defaultValue: Option<
            unsafe extern "C" fn(
                *mut jsapi::JSContext,
                *mut jsapi::JSObject,
                u32,
                *mut jsapi::JSVal,
            ) -> bool,
        >,
        pub trace: Option<unsafe extern "C" fn(*mut jsapi::JSTracer, *mut jsapi::JSObject)>,
        pub finalize: Option<unsafe extern "C" fn(*mut jsapi::GCContext, *mut jsapi::JSObject)>,
        pub objectMoved: Option<unsafe extern "C" fn(*mut jsapi::JSObject, *const jsapi::JSObject)>,
        pub isCallable: Option<unsafe extern "C" fn(*mut jsapi::JSObject) -> bool>,
        pub isConstructor: Option<unsafe extern "C" fn(*mut jsapi::JSObject) -> bool>,
    }

    #[derive(Default)]
    pub struct ServoSizes {
        pub gcHeapUsed: usize,
        pub gcHeapUnused: usize,
        pub gcHeapAdmin: usize,
        pub gcHeapDecommitted: usize,
        pub mallocHeap: usize,
        pub nonHeap: usize,
    }

    pub type DispatchablePointer = *mut std::ffi::c_void;

    pub struct JSPrincipalsCallbacks {
        pub write: Option<
            unsafe extern "C" fn(
                *mut jsapi::JSPrincipals,
                *mut jsapi::JSContext,
                *mut jsapi::JSStructuredCloneWriter,
            ) -> bool,
        >,
        pub isSystemOrAddonPrincipal:
            Option<unsafe extern "C" fn(*mut jsapi::JSPrincipals) -> bool>,
    }

    pub trait ToSlotValue {
        fn to_slot_value(self) -> jsapi::JSVal;
    }

    impl ToSlotValue for jsapi::JSVal {
        fn to_slot_value(self) -> jsapi::JSVal {
            self
        }
    }

    impl ToSlotValue for &jsapi::JSVal {
        fn to_slot_value(self) -> jsapi::JSVal {
            *self
        }
    }

    // ── stub functions (return default zero/null/false) ──
    // These compile but return placeholder values. When the `v8` feature is
    // active the real V8-backed implementations in `v8_glue` replace them.

    glue_stub!(pub fn IsWrapper(_obj: *mut jsapi::JSObject) -> bool);
    #[cfg(not(feature = "v8"))]
    pub fn UnwrapObjectDynamic<O, C>(_obj: O, _cx: C, _stop: bool) -> *mut jsapi::JSObject {
        ::std::ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn UnwrapObjectDynamic(obj: *mut jsapi::JSObject, _cx: *mut jsapi::JSContext, stop_at_window_proxy: bool) -> *mut jsapi::JSObject {
        crate::v8_glue::accessible_object(obj, stop_at_window_proxy)
    }
    #[cfg(not(feature = "v8"))]
    glue_stub!(pub fn RUST_JSID_TO_STRING(_cx: *mut jsapi::JSContext, _id: *const jsapi::jsid) -> *mut jsapi::JSString);
    #[cfg(feature = "v8")]
    pub fn RUST_JSID_TO_STRING(
        _cx: *mut jsapi::JSContext,
        id: *const jsapi::jsid,
    ) -> *mut jsapi::JSString {
        if id.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: non-null jsid pointer checked above.
        crate::v8_glue::id_to_string(unsafe { *id })
    }
    pub fn AppendToIdVector<V>(_v: V, _id: jsapi::jsid) -> bool {
        false
    }
    glue_stub!(pub fn GetProxyHandler(_proxy: *mut jsapi::JSObject) -> *const std::ffi::c_void);

    // ---- proxy / DOM global (V8-backed when v8 feature is enabled) ----
    #[cfg(not(feature = "v8"))]
    pub fn NewProxyObject<P, O>(
        _cx: *mut jsapi::JSContext,
        _handler: *const std::ffi::c_void,
        _priv: P,
        _proto: *mut jsapi::JSObject,
        _options: O,
        _flag: bool,
    ) -> *mut jsapi::JSObject {
        ::std::ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn NewProxyObject<P, O>(
        cx: *mut jsapi::JSContext,
        handler: *const std::ffi::c_void,
        _priv: P,
        proto: *mut jsapi::JSObject,
        _options: O,
        flag: bool,
    ) -> *mut jsapi::JSObject {
        crate::v8_glue::new_proxy_object(cx, handler, proto, flag)
    }

    #[cfg(not(feature = "v8"))]
    pub fn GetProxyPrivate<O, V>(_proxy: O, _out: V) {}
    #[cfg(feature = "v8")]
    pub fn GetProxyPrivate<O: Into<*mut jsapi::JSObject>>(proxy: O, out: *mut jsapi::JSVal) {
        if !out.is_null() {
            // SAFETY: the out pointer is checked above.
            unsafe { *out = crate::v8_glue::get_proxy_private(proxy.into()) };
        }
    }

    #[cfg(not(feature = "v8"))]
    pub fn SetProxyPrivate<O, V>(_proxy: O, _priv: V) {}
    #[cfg(feature = "v8")]
    pub fn SetProxyPrivate<O, V>(proxy: O, value: V)
    where
        O: Into<*mut jsapi::JSObject>,
        V: ToSlotValue,
    {
        crate::v8_glue::set_proxy_private(proxy.into(), value.to_slot_value())
    }

    #[cfg(not(feature = "v8"))]
    glue_stub!(pub fn DeletePropertyIgnoringResult(_cx: *mut jsapi::JSContext, _obj: *mut jsapi::JSObject, _prop: *const u8));
    #[cfg(feature = "v8")]
    pub fn DeletePropertyIgnoringResult(
        cx: *mut jsapi::JSContext,
        obj: *mut jsapi::JSObject,
        prop: *const u8,
    ) {
        crate::v8_glue::delete_property_ignoring_result(cx, obj, prop)
    }

    #[cfg(not(feature = "v8"))]
    glue_stub!(pub fn DefinePropertyById(_cx: *mut jsapi::JSContext, _obj: *mut jsapi::JSObject, _id: *const jsapi::jsid, _desc: *const jsapi::JSPropertySpec) -> bool);
    #[cfg(feature = "v8")]
    pub fn DefinePropertyById(
        cx: *mut jsapi::JSContext,
        obj: *mut jsapi::JSObject,
        id: *const jsapi::jsid,
        desc: *const jsapi::JSPropertySpec,
    ) -> bool {
        crate::v8_glue::define_property_by_id(cx, obj, id, desc)
    }

    #[cfg(not(feature = "v8"))]
    pub fn SetDataPropertyDescriptor<D, V>(_desc: D, _value: V, _attrs: u32) {}
    #[cfg(feature = "v8")]
    pub fn SetDataPropertyDescriptor<D, V>(_desc: D, _value: V, _attrs: u32) {
        crate::v8_glue::set_data_property_descriptor()
    }

    #[cfg(not(feature = "v8"))]
    glue_stub!(pub fn AtomizeStringN(_cx: *mut jsapi::JSContext, _s: *const u8, _len: usize) -> *mut jsapi::JSString);
    #[cfg(feature = "v8")]
    pub fn AtomizeStringN(
        cx: *mut jsapi::JSContext,
        s: *const u8,
        len: usize,
    ) -> *mut jsapi::JSString {
        crate::v8_glue::atomize_string_n(cx, s, len)
    }

    #[cfg(not(feature = "v8"))]
    glue_stub!(pub fn CreateDOMGlobal(_cx: *mut jsapi::JSContext, _clasp: *const jsapi::JSClass, _principal: *mut std::ffi::c_void) -> *mut jsapi::JSObject);
    #[cfg(feature = "v8")]
    pub fn CreateDOMGlobal(
        cx: *mut jsapi::JSContext,
        clasp: *const jsapi::JSClass,
        principal: *mut std::ffi::c_void,
    ) -> *mut jsapi::JSObject {
        crate::v8_glue::create_dom_global(cx, clasp, principal)
    }

    #[cfg(not(feature = "v8"))]
    pub unsafe fn CallJitGetterOp<'a>(
        _info: *const jsapi::JSJitInfo,
        _cx: &mut crate::context::JSContext,
        _obj: jsapi::HandleObject<'a>,
        _this: *mut std::ffi::c_void,
        _argc: u32,
        _vp: *mut jsapi::JSVal,
    ) -> bool {
        false
    }
    #[cfg(feature = "v8")]
    pub unsafe fn CallJitGetterOp<'a>(
        info: *const jsapi::JSJitInfo,
        cx: &mut crate::context::JSContext,
        obj: jsapi::HandleObject<'a>,
        this: *mut std::ffi::c_void,
        argc: u32,
        vp: *mut jsapi::JSVal,
    ) -> bool {
        // SAFETY: callers pass the vp of a live native call.
        unsafe { crate::v8_glue::call_jit_getter_op(info, cx.raw_cx(), obj, this, argc, vp) }
    }

    #[cfg(not(feature = "v8"))]
    pub unsafe fn CallJitMethodOp<'a>(
        _info: *const jsapi::JSJitInfo,
        _cx: &mut crate::context::JSContext,
        _obj: jsapi::HandleObject<'a>,
        _this: *mut std::ffi::c_void,
        _argc: u32,
        _vp: *mut jsapi::JSVal,
    ) -> bool {
        false
    }
    #[cfg(feature = "v8")]
    pub unsafe fn CallJitMethodOp<'a>(
        info: *const jsapi::JSJitInfo,
        cx: &mut crate::context::JSContext,
        obj: jsapi::HandleObject<'a>,
        this: *mut std::ffi::c_void,
        argc: u32,
        vp: *mut jsapi::JSVal,
    ) -> bool {
        // SAFETY: the caller supplies the live context, receiver and argument frame for this JIT op.
        unsafe { crate::v8_glue::call_jit_method_op(info, cx.raw_cx(), obj, this, argc, vp) }
    }

    #[cfg(not(feature = "v8"))]
    pub fn CallJitSetterOp<O>(
        _info: *const jsapi::JSJitInfo,
        _cx: *mut jsapi::JSContext,
        _obj: O,
        _this: *mut std::ffi::c_void,
        _argc: u32,
        _vp: *mut jsapi::JSVal,
    ) -> bool {
        false
    }
    #[cfg(feature = "v8")]
    pub fn CallJitSetterOp(
        info: *const jsapi::JSJitInfo,
        cx: *mut jsapi::JSContext,
        obj: jsapi::HandleObject<'_>,
        this: *mut std::ffi::c_void,
        argc: u32,
        vp: *mut jsapi::JSVal,
    ) -> bool {
        // SAFETY: callers pass the vp of a live native call.
        unsafe { crate::v8_glue::call_jit_setter_op(info, cx, obj, this, argc, vp) }
    }

    #[cfg(not(feature = "v8"))]
    glue_stub!(pub fn CreateProxyHandler(_traps: &ProxyTraps, _extra: *const std::ffi::c_void) -> *mut std::ffi::c_void);
    #[cfg(feature = "v8")]
    pub fn CreateProxyHandler(
        traps: &ProxyTraps,
        extra: *const std::ffi::c_void,
    ) -> *mut std::ffi::c_void {
        crate::v8_glue::create_proxy_handler(traps, extra)
    }

    #[cfg(not(feature = "v8"))]
    glue_stub!(pub fn GetProxyReservedSlot(_proxy: *mut jsapi::JSObject, _slot: u32, _out: *mut jsapi::JSVal));
    #[cfg(feature = "v8")]
    pub fn GetProxyReservedSlot(proxy: *mut jsapi::JSObject, slot: u32, out: *mut jsapi::JSVal) {
        crate::v8_glue::get_proxy_reserved_slot(proxy, slot, out)
    }

    #[cfg(not(feature = "v8"))]
    pub fn JS_GetReservedSlot<O>(_obj: O, _slot: u32, _out: *mut jsapi::JSVal) {}
    #[cfg(feature = "v8")]
    pub fn JS_GetReservedSlot<O>(obj: O, slot: u32, out: *mut jsapi::JSVal)
    where
        O: Into<*mut jsapi::JSObject>,
    {
        if out.is_null() {
            return;
        }
        // SAFETY: caller supplied non-null out pointer for JSAPI out-param.
        unsafe {
            *out = crate::v8_glue::get_reserved_slot(obj.into(), slot);
        }
    }

    #[cfg(not(feature = "v8"))]
    pub fn SetProxyReservedSlot<V>(_proxy: *mut jsapi::JSObject, _slot: u32, _val: V) {}
    #[cfg(feature = "v8")]
    pub fn SetProxyReservedSlot<V: ToSlotValue>(_proxy: *mut jsapi::JSObject, _slot: u32, _val: V) {
        crate::v8_glue::set_reserved_slot(_proxy, _slot, _val.to_slot_value())
    }

    #[cfg(not(feature = "v8"))]
    pub unsafe fn DispatchableRun<D, M>(
        _cx: *mut jsapi::JSContext,
        _dispatchable: D,
        _maybe_shutting_down: M,
    ) {
    }
    #[cfg(feature = "v8")]
    pub unsafe fn DispatchableRun<D, M>(
        cx: *mut jsapi::JSContext,
        _dispatchable: D,
        _maybe_shutting_down: M,
    ) {
        crate::v8_glue::dispatchable_run(cx)
    }

    // ── pure stubs (no V8 equivalent needed / not yet implemented) ──
    pub fn RUST_JSID_IS_VOID<I>(_id: I) -> bool {
        false
    }
    glue_stub!(pub fn CallObjectTracer(_trc: *mut jsapi::JSTracer, _obj: *mut jsapi::JSObject, _name: *const u8));
    pub fn UncheckedUnwrapObject(obj: *mut jsapi::JSObject, _stopAtOuter: bool) -> *mut jsapi::JSObject {
        obj
    }
    #[cfg(not(feature = "v8"))]
    glue_stub!(pub fn IsProxyHandlerFamily(_obj: *mut jsapi::JSObject) -> bool);
    #[cfg(feature = "v8")]
    pub fn IsProxyHandlerFamily(obj: *mut jsapi::JSObject) -> bool {
        !obj.is_null()
    }
    pub fn CreateRustJSPrincipals<C>(
        _callbacks: C,
        private: *mut std::ffi::c_void,
    ) -> *mut std::ffi::c_void {
        let principal = Box::into_raw(Box::new(0_u8)) as *mut std::ffi::c_void;
        RUST_JS_PRINCIPALS.with(|principals| {
            principals.borrow_mut().insert(principal as usize, private);
        });
        principal
    }
    thread_local! {
        static RUST_JS_PRINCIPALS: RefCell<HashMap<usize, *mut std::ffi::c_void>> = RefCell::new(HashMap::new());
    }
    pub fn GetRustJSPrincipalsPrivate(p: *mut std::ffi::c_void) -> *mut std::ffi::c_void {
        RUST_JS_PRINCIPALS.with(|principals| {
            principals
                .borrow()
                .get(&(p as usize))
                .copied()
                .unwrap_or(::std::ptr::null_mut())
        })
    }
    pub fn DestroyRustJSPrincipals(p: *mut std::ffi::c_void) {
        if p.is_null() {
            return;
        }
        RUST_JS_PRINCIPALS.with(|principals| {
            principals.borrow_mut().remove(&(p as usize));
        });
        unsafe {
            drop(Box::from_raw(p as *mut u8));
        }
    }
    #[cfg(not(feature = "v8"))]
    pub fn UnwrapObjectStatic<O>(_obj: O) -> *mut jsapi::JSObject {
        ::std::ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn UnwrapObjectStatic<O: jsapi::CallableArg>(obj: O) -> *mut jsapi::JSObject {
        obj.callable_object().map_or(std::ptr::null_mut(), |obj| {
            crate::v8_glue::accessible_object(obj, true)
        })
    }
    glue_stub!(pub fn CallScriptTracer(_trc: *mut jsapi::JSTracer, _script: *mut std::ffi::c_void, _name: *const u8));
    glue_stub!(pub fn CallStringTracer(_trc: *mut jsapi::JSTracer, _string: *mut jsapi::JSString, _name: *const u8));
    glue_stub!(pub fn CallValueTracer(_trc: *mut jsapi::JSTracer, _value: *mut jsapi::JSVal, _name: *const u8));
    pub fn CreateWrapperProxyHandler<T>(_traps: T) -> *mut std::ffi::c_void {
        Box::into_raw(Box::new(0_u8)) as *mut std::ffi::c_void
    }
    pub trait ToWrapperProxyHandlerPtr {
        fn to_wrapper_proxy_handler_ptr(self) -> *mut std::ffi::c_void;
    }
    impl ToWrapperProxyHandlerPtr for *mut std::ffi::c_void {
        fn to_wrapper_proxy_handler_ptr(self) -> *mut std::ffi::c_void {
            self
        }
    }
    impl ToWrapperProxyHandlerPtr for *const std::ffi::c_void {
        fn to_wrapper_proxy_handler_ptr(self) -> *mut std::ffi::c_void {
            self as *mut std::ffi::c_void
        }
    }
    pub fn DeleteWrapperProxyHandler<H: ToWrapperProxyHandlerPtr>(handler: H) {
        let handler = handler.to_wrapper_proxy_handler_ptr();
        if !handler.is_null() {
            unsafe {
                drop(Box::from_raw(handler as *mut u8));
            }
        }
    }
    pub fn DumpJSStack<C, A, B, D>(_cx: C, _show_args: A, _show_locals: B, _show_this_props: D) {}
    pub fn InitializeMemoryReporter<F>(_is_dom_object: F) {}
    pub fn CollectServoSizes<C, F>(_cx: C, _sizes: &mut ServoSizes, _get_size: F) -> bool {
        true
    }
    glue_stub!(pub fn RUST_js_GetErrorMessage(_user_ref: *mut std::ffi::c_void, _error_number: u32) -> *const std::os::raw::c_char);
    pub fn RegisterScriptEnvironmentPreparer<C, F>(_cx: C, _callback: F) {}
    pub fn RunScriptEnvironmentPreparerClosure<C, D>(_cx: C, _closure: D) -> bool {
        true
    }
    pub fn SetBuildId<B, P>(_build_id: B, _ptr: P, _len: usize) -> bool {
        true
    }
    pub fn StreamConsumerConsumeChunk<C, B>(_consumer: C, _data: B, _len: usize) -> bool {
        true
    }
    pub fn StreamConsumerNoteResponseURLs<C, U, S>(_consumer: C, _url: U, _source_map_url: S) {}
    pub fn StreamConsumerStreamEnd<C>(_consumer: C) {}
    pub fn StreamConsumerStreamError<C, E>(_consumer: C, _error: E) {}
    glue_stub!(pub fn GetWindowProxyClass() -> *const jsapi::JSClass);
    #[cfg(not(feature = "v8"))]
    glue_stub!(pub fn GetProxyHandlerExtra(_proxy: *mut jsapi::JSObject) -> *mut std::ffi::c_void);
    #[cfg(feature = "v8")]
    pub fn GetProxyHandlerExtra(proxy: *mut jsapi::JSObject) -> *mut std::ffi::c_void {
        crate::v8_glue::get_proxy_handler_extra(proxy)
    }
    #[cfg(not(feature = "v8"))]
    pub fn RUST_FUNCTION_VALUE_TO_JITINFO<V>(_value: V) -> *const jsapi::JSJitInfo {
        ::std::ptr::null()
    }
    #[cfg(feature = "v8")]
    pub fn RUST_FUNCTION_VALUE_TO_JITINFO(value: jsapi::JSVal) -> *const jsapi::JSJitInfo {
        let info = crate::bindings_bridge::function_jitinfo(value.to_object());
        if info.is_null() {
            crate::bindings_bridge::trace("no call information for the callee");
        }
        info
    }
}

#[expect(nonstandard_style, reason = "Match JSAPI names in generated WebIDL bindings")]
pub mod jsapi {
    use super::*;

    #[derive(Debug, Copy, Clone)]
    #[repr(C)]
    pub struct JSContext {
        _unused: [u8; 0],
    }
    #[derive(Debug, Copy, Clone)]
    #[repr(C)]
    pub struct JSObject {
        _unused: [u8; 0],
    }
    #[derive(Debug, Copy, Clone)]
    #[repr(C)]
    pub struct JSString {
        _unused: [u8; 0],
    }

    pub trait ToBytePtr {
        fn to_byte_ptr(self) -> *const u8;
    }

    impl ToBytePtr for *const u8 {
        fn to_byte_ptr(self) -> *const u8 {
            self
        }
    }

    impl ToBytePtr for *mut u8 {
        fn to_byte_ptr(self) -> *const u8 {
            self as *const u8
        }
    }

    impl ToBytePtr for *const std::os::raw::c_char {
        fn to_byte_ptr(self) -> *const u8 {
            self as *const u8
        }
    }

    impl ToBytePtr for *mut std::os::raw::c_char {
        fn to_byte_ptr(self) -> *const u8 {
            self as *const u8
        }
    }

    #[derive(Debug, Copy, Clone)]
    #[repr(C)]
    pub struct JSStringData {
        pub data_: *const std::os::raw::c_char,
    }
    #[derive(Debug, Copy, Clone)]
    #[repr(C)]
    pub struct ColumnNumber {
        pub _base: u32,
    }
    #[derive(Debug, Copy, Clone)]
    #[repr(C)]
    pub struct JSErrorReportBase {
        pub filename: JSStringData,
        pub lineno: u32,
        pub column: ColumnNumber,
        pub message_: JSStringData,
    }
    #[derive(Debug, Copy, Clone)]
    #[repr(C)]
    pub struct JSErrorReport {
        pub _base: JSErrorReportBase,
    }
    #[derive(Debug, Copy, Clone)]
    #[repr(C)]
    pub struct JSFunction {
        _unused: [u8; 0],
    }
    #[derive(Debug, Copy, Clone)]
    #[repr(C)]
    pub struct JSTracer {
        _unused: [u8; 0],
    }
    #[derive(Debug, Copy, Clone)]
    #[repr(C)]
    pub struct JSRuntime {
        _unused: [u8; 0],
    }
    pub type JSPrincipals = std::ffi::c_void;
    pub type JSClass = JSClassDef;
    #[derive(Copy, Clone, PartialEq, Eq, Hash)]
    #[repr(transparent)]
    pub struct jsid {
        pub asBits_: u64,
    }
    pub const fn jsid(asBits_: u64) -> jsid {
        jsid { asBits_ }
    }
    impl std::ops::Deref for jsid {
        type Target = u64;
        fn deref(&self) -> &u64 {
            &self.asBits_
        }
    }
    impl std::fmt::Debug for jsid {
        fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            write!(f, "jsid({})", self.asBits_)
        }
    }
    impl From<u64> for jsid {
        fn from(v: u64) -> jsid {
            jsid(v)
        }
    }
    impl From<*const jsid> for jsid {
        fn from(p: *const jsid) -> jsid {
            unsafe { *p }
        }
    }
    impl From<&jsid> for *const jsid {
        fn from(p: &jsid) -> *const jsid {
            p as *const jsid
        }
    }
    impl jsid {
        const STRING_TAG: u64 = 0x1000_0000_0000_0000;
        const INT_TAG: u64 = 0x2000_0000_0000_0000;
        const TAG_MASK: u64 = 0xf000_0000_0000_0000;
        const PAYLOAD_MASK: u64 = 0x0fff_ffff_ffff_ffff;

        pub fn from_string(s: *mut JSString) -> Self {
            Self {
                asBits_: Self::STRING_TAG | ((s as u64) & Self::PAYLOAD_MASK),
            }
        }
        pub fn from_int(i: i32) -> Self {
            Self {
                asBits_: Self::INT_TAG | (i as u32 as u64),
            }
        }
        pub fn is_string(&self) -> bool {
            (self.asBits_ & Self::TAG_MASK) == Self::STRING_TAG
        }
        pub fn is_int(&self) -> bool {
            (self.asBits_ & Self::TAG_MASK) == Self::INT_TAG
        }
        pub fn is_void(&self) -> bool {
            self.asBits_ == 0
        }
        pub fn is_symbol(&self) -> bool {
            false
        }
        pub fn to_int(&self) -> i32 {
            (self.asBits_ & u32::MAX as u64) as u32 as i32
        }
        pub fn to_string(&self) -> *mut JSString {
            if self.is_string() {
                (self.asBits_ & Self::PAYLOAD_MASK) as *mut JSString
            } else {
                ptr::null_mut()
            }
        }
    }
    #[derive(Debug, Copy, Clone, Default, PartialEq)]
    #[repr(C)]
    pub struct JSVal {
        pub asBits_: u64,
    }
    impl JSVal {
        const TAG_MASK: u64 = 0xff00_0000_0000_0000;
        const PAYLOAD_MASK: u64 = 0x00ff_ffff_ffff_ffff;
        const NULL: u64 = 0x0100_0000_0000_0000;
        const FALSE: u64 = 0x0200_0000_0000_0000;
        const TRUE: u64 = 0x0300_0000_0000_0000;
        const OBJECT: u64 = 0x0400_0000_0000_0000;
        const STRING: u64 = 0x0500_0000_0000_0000;
        const PRIVATE: u64 = 0x0600_0000_0000_0000;
        const INT32: u64 = 0x0700_0000_0000_0000;
        const UINT32: u64 = 0x0800_0000_0000_0000;
        const NATIVE_PRIMITIVE: u64 = 0x0900_0000_0000_0000;
        // Only tiny positive doubles can overlap the reserved high bytes.
        const BOXED_DOUBLE: u64 = 0x0a00_0000_0000_0000;

        // No double pool can reach this index. Only the active output slot
        // may use it, until finish_native or callback_value reads the number.
        #[cfg(feature = "v8")]
        pub(crate) const RETURN_DOUBLE: Self = Self {
            asBits_: Self::BOXED_DOUBLE | Self::PAYLOAD_MASK,
        };

        pub(crate) fn needs_double_box(number: f64) -> bool {
            number.to_bits() & Self::TAG_MASK <= Self::BOXED_DOUBLE
        }

        pub(crate) fn from_double(number: f64) -> Self {
            let bits = number.to_bits();
            if !Self::needs_double_box(number) {
                return Self { asBits_: bits };
            }
            let index = crate::jsval::box_double(bits);
            Self { asBits_: Self::BOXED_DOUBLE | index as u64 }
        }

        pub(crate) fn from_native_primitive(index: usize) -> Self {
            Self { asBits_: Self::NATIVE_PRIMITIVE | index as u64 }
        }
        pub(crate) fn native_primitive_index(self) -> Option<usize> {
            (self.asBits_ & Self::TAG_MASK == Self::NATIVE_PRIMITIVE)
                .then_some((self.asBits_ & Self::PAYLOAD_MASK) as usize)
        }

        pub fn from_object(obj: *const JSObject) -> Self {
            Self {
                asBits_: Self::OBJECT | ((obj as u64) & Self::PAYLOAD_MASK),
            }
        }
        pub fn from_string(s: *const JSString) -> Self {
            Self {
                asBits_: Self::STRING | ((s as u64) & Self::PAYLOAD_MASK),
            }
        }
        pub fn from_private(p: *const std::ffi::c_void) -> Self {
            Self {
                asBits_: Self::PRIVATE | ((p as u64) & Self::PAYLOAD_MASK),
            }
        }
        pub fn from_bool(b: bool) -> Self {
            Self {
                asBits_: if b { Self::TRUE } else { Self::FALSE },
            }
        }
        pub fn from_int32(i: i32) -> Self {
            Self {
                asBits_: Self::INT32 | (i as u32 as u64),
            }
        }
        pub fn from_uint32(u: u32) -> Self {
            Self {
                asBits_: Self::UINT32 | (u as u64),
            }
        }
        pub const fn null() -> Self {
            Self {
                asBits_: Self::NULL,
            }
        }
        pub fn undefined() -> Self {
            Self::default()
        }
        pub fn get(&self) -> Self {
            *self
        }
        pub fn is_object(&self) -> bool {
            (self.asBits_ & Self::TAG_MASK) == Self::OBJECT
        }
        pub fn is_object_or_null(&self) -> bool {
            self.is_object() || self.is_null()
        }
        pub fn is_string(&self) -> bool {
            (self.asBits_ & Self::TAG_MASK) == Self::STRING
        }
        pub fn is_null(&self) -> bool {
            self.asBits_ == Self::NULL
        }
        pub fn is_null_or_undefined(&self) -> bool {
            self.is_null() || self.is_undefined()
        }
        pub(crate) fn is_int32(&self) -> bool {
            (self.asBits_ & Self::TAG_MASK) == Self::INT32
        }
        pub fn is_number(&self) -> bool {
            let tag = self.asBits_ & Self::TAG_MASK;
            matches!(tag, Self::INT32 | Self::UINT32) || tag >= Self::BOXED_DOUBLE
        }
        pub fn is_boolean(&self) -> bool {
            matches!(self.asBits_, Self::TRUE | Self::FALSE)
        }
        pub fn is_markable(&self) -> bool {
            self.is_object() || self.is_string()
        }
        pub fn is_undefined(&self) -> bool {
            self.asBits_ == 0
        }
        pub fn to_boolean(&self) -> bool {
            self.asBits_ == Self::TRUE
        }
        pub fn to_number(&self) -> f64 {
            match self.asBits_ & Self::TAG_MASK {
                Self::INT32 => self.to_int32() as f64,
                Self::UINT32 => (self.asBits_ & u32::MAX as u64) as u32 as f64,
                #[cfg(feature = "v8")]
                Self::BOXED_DOUBLE if *self == Self::RETURN_DOUBLE => crate::v8_glue::return_double(),
                Self::BOXED_DOUBLE => crate::jsval::unbox_double((self.asBits_ & Self::PAYLOAD_MASK) as usize),
                tag if tag > Self::BOXED_DOUBLE => f64::from_bits(self.asBits_),
                _ => 0.0,
            }
        }
        pub fn to_int32(&self) -> i32 {
            (self.asBits_ & u32::MAX as u64) as u32 as i32
        }
        pub fn to_private(&self) -> *mut std::ffi::c_void {
            if (self.asBits_ & Self::TAG_MASK) == Self::PRIVATE {
                (self.asBits_ & Self::PAYLOAD_MASK) as *mut std::ffi::c_void
            } else {
                ptr::null_mut()
            }
        }
        pub fn to_object(&self) -> *mut JSObject {
            if self.is_object() {
                (self.asBits_ & Self::PAYLOAD_MASK) as *mut JSObject
            } else {
                ptr::null_mut()
            }
        }
        pub fn to_string(&self) -> *mut JSString {
            if self.is_string() {
                (self.asBits_ & Self::PAYLOAD_MASK) as *mut JSString
            } else {
                ptr::null_mut()
            }
        }
        pub fn to_object_or_null(&self) -> *mut JSObject {
            if self.is_null() {
                ptr::null_mut()
            } else {
                self.to_object()
            }
        }
        pub fn trace_kind(&self) -> TraceKind {
            if self.is_string() {
                TraceKind::String
            } else {
                TraceKind::Object
            }
        }
    }
    pub type Value = JSVal;

    pub trait ToJsapiPropertyValue {
        fn to_jsapi_property_value(self) -> JSVal;
    }

    impl ToJsapiPropertyValue for JSVal {
        fn to_jsapi_property_value(self) -> JSVal {
            self
        }
    }

    impl ToJsapiPropertyValue for &JSVal {
        fn to_jsapi_property_value(self) -> JSVal {
            *self
        }
    }

    impl ToJsapiPropertyValue for HandleValue<'_> {
        fn to_jsapi_property_value(self) -> JSVal {
            self.get()
        }
    }

    impl ToJsapiPropertyValue for *mut JSObject {
        fn to_jsapi_property_value(self) -> JSVal {
            JSVal::from_object(self)
        }
    }

    impl<T> ToJsapiPropertyValue for *const T {
        fn to_jsapi_property_value(self) -> JSVal {
            JSVal::from_private(self as *const std::ffi::c_void)
        }
    }

    impl ToJsapiPropertyValue for *mut std::ffi::c_void {
        fn to_jsapi_property_value(self) -> JSVal {
            JSVal::from_private(self as *const std::ffi::c_void)
        }
    }

    impl ToJsapiPropertyValue for HandleObject<'_> {
        fn to_jsapi_property_value(self) -> JSVal {
            JSVal::from_object(self.get())
        }
    }

    impl ToJsapiPropertyValue for Handle<'_, PropertyDescriptor> {
        fn to_jsapi_property_value(self) -> JSVal {
            self.get().value_
        }
    }

    pub trait SetJsapiValOut {
        fn set_jsapi_val_out(self, val: JSVal);
    }

    impl SetJsapiValOut for *mut JSVal {
        fn set_jsapi_val_out(self, val: JSVal) {
            if !self.is_null() {
                // SAFETY: non-null JSAPI out-param checked above.
                unsafe { *self = val };
            }
        }
    }

    impl SetJsapiValOut for MutableHandleValue<'_> {
        fn set_jsapi_val_out(mut self, val: JSVal) {
            self.set(val);
        }
    }

    pub trait SetJsapiBoolOut {
        fn set_jsapi_bool_out(self, val: bool);
    }

    pub trait SetJsapiIdOut {
        fn set_jsapi_id_out(self, val: jsid);
    }

    impl SetJsapiIdOut for *mut jsid {
        fn set_jsapi_id_out(self, val: jsid) {
            if !self.is_null() {
                // SAFETY: non-null JSAPI out-param checked above.
                unsafe { *self = val };
            }
        }
    }

    impl SetJsapiIdOut for MutableHandleId<'_> {
        fn set_jsapi_id_out(mut self, val: jsid) {
            self.set(val);
        }
    }

    pub trait SetJsapiObjectOut {
        fn set_jsapi_object_out(self, val: *mut JSObject);
    }

    pub trait SetObjectOpResultOut {
        fn set_object_op_success(self);
    }

    impl SetObjectOpResultOut for *mut ObjectOpResult {
        fn set_object_op_success(self) {
            if !self.is_null() {
                // SAFETY: non-null JSAPI out-param checked above.
                unsafe { (*self).succeed() };
            }
        }
    }

    impl SetObjectOpResultOut for &mut ObjectOpResult {
        fn set_object_op_success(self) {
            self.succeed();
        }
    }

    impl SetObjectOpResultOut for () {
        fn set_object_op_success(self) {}
    }

    impl SetJsapiObjectOut for *mut *mut JSObject {
        fn set_jsapi_object_out(self, val: *mut JSObject) {
            if !self.is_null() {
                // SAFETY: non-null JSAPI out-param checked above.
                unsafe { *self = val };
            }
        }
    }

    impl SetJsapiObjectOut for MutableHandleObject<'_> {
        fn set_jsapi_object_out(mut self, val: *mut JSObject) {
            self.set(val);
        }
    }

    pub trait ToFunctionObjectPtr {
        fn to_function_object_ptr(self) -> *mut JSObject;
    }

    impl ToFunctionObjectPtr for *mut JSObject {
        fn to_function_object_ptr(self) -> *mut JSObject {
            self
        }
    }

    #[cfg(feature = "v8")]
    impl ToFunctionObjectPtr for *mut JSFunction {
        fn to_function_object_ptr(self) -> *mut JSObject {
            crate::v8_glue::get_function_object(self)
        }
    }

    impl ToFunctionObjectPtr for HandleObject<'_> {
        fn to_function_object_ptr(self) -> *mut JSObject {
            self.get()
        }
    }

    impl ToFunctionObjectPtr for JSVal {
        fn to_function_object_ptr(self) -> *mut JSObject {
            self.to_object()
        }
    }

    impl ToFunctionObjectPtr for HandleValue<'_> {
        fn to_function_object_ptr(self) -> *mut JSObject {
            self.get().to_object()
        }
    }

    pub trait ToCallArgs {
        fn to_call_args(self) -> HandleValueArray;
    }

    pub trait ToArrayObjectInit {
        fn to_array_values(self) -> Option<Vec<JSVal>>;
    }

    impl ToArrayObjectInit for HandleValueArray {
        fn to_array_values(self) -> Option<Vec<JSVal>> {
            if self.length_ == 0 {
                return Some(Vec::new());
            }
            if self.elements_.is_null() {
                return None;
            }
            // SAFETY: HandleValueArray promises `elements_` points to `length_` values.
            Some(unsafe { std::slice::from_raw_parts(self.elements_, self.length_) }.to_vec())
        }
    }

    impl ToArrayObjectInit for &HandleValueArray {
        fn to_array_values(self) -> Option<Vec<JSVal>> {
            (*self).to_array_values()
        }
    }

    impl ToArrayObjectInit for usize {
        fn to_array_values(self) -> Option<Vec<JSVal>> {
            Some(vec![JSVal::undefined(); self])
        }
    }

    impl ToArrayObjectInit for u32 {
        fn to_array_values(self) -> Option<Vec<JSVal>> {
            (self as usize).to_array_values()
        }
    }

    impl ToArrayObjectInit for i32 {
        fn to_array_values(self) -> Option<Vec<JSVal>> {
            if self < 0 {
                None
            } else {
                (self as usize).to_array_values()
            }
        }
    }

    impl ToCallArgs for HandleValueArray {
        fn to_call_args(self) -> HandleValueArray {
            self
        }
    }

    impl ToCallArgs for &HandleValueArray {
        fn to_call_args(self) -> HandleValueArray {
            *self
        }
    }

    impl ToCallArgs for &Vec<JSVal> {
        fn to_call_args(self) -> HandleValueArray {
            HandleValueArray::from(self)
        }
    }

    impl SetJsapiBoolOut for *mut bool {
        fn set_jsapi_bool_out(self, val: bool) {
            if !self.is_null() {
                // SAFETY: non-null JSAPI out-param checked above.
                unsafe { *self = val };
            }
        }
    }

    impl SetJsapiBoolOut for &mut bool {
        fn set_jsapi_bool_out(self, val: bool) {
            *self = val;
        }
    }

    pub type GCContext = *mut std::ffi::c_void;

    #[derive(Debug)]
    #[repr(transparent)]
    pub struct Handle<'a, T> {
        pub ptr: *const T,
        _phantom: std::marker::PhantomData<&'a T>,
    }
    impl<'a, T> Copy for Handle<'a, T> {}
    impl<'a, T> Clone for Handle<'a, T> {
        fn clone(&self) -> Self {
            *self
        }
    }
    impl<'a, T> Handle<'a, T> {
        pub unsafe fn from_raw<P: Into<*const T>>(ptr: P) -> Self {
            Self {
                ptr: ptr.into(),
                _phantom: std::marker::PhantomData,
            }
        }
        pub fn as_ptr(self) -> *const T {
            self.ptr
        }
        pub fn handle(&self) -> Handle<'_, T> {
            unsafe { Handle::from_raw(self.ptr) }
        }
        pub fn into_handle(self) -> Handle<'a, T> {
            self
        }
        pub fn get(self) -> T
        where
            T: Copy,
        {
            if self.ptr.is_null() {
                unsafe { std::mem::zeroed() }
            } else {
                unsafe { *self.ptr }
            }
        }
    }
    impl<'a, T> std::ops::Deref for Handle<'a, T> {
        type Target = T;
        fn deref(&self) -> &T {
            unsafe { &*self.ptr }
        }
    }
    impl<'a, T: Copy> Handle<'a, Vec<T>> {
        pub fn len(&self) -> u32 {
            std::ops::Deref::deref(self).len() as u32
        }
        pub fn at(&self, index: u32) -> Option<Handle<'_, T>> {
            let vec = std::ops::Deref::deref(self);
            if (index as usize) >= vec.len() {
                return None;
            }
            // SAFETY: index is in bounds for this rooted vector handle.
            Some(unsafe { Handle::from_raw(vec.as_ptr().add(index as usize)) })
        }
    }
    impl<'a, T: PartialEq + Copy> PartialEq for Handle<'a, T> {
        fn eq(&self, other: &Self) -> bool {
            self.get() == other.get()
        }
    }
    impl<'a, T> From<Handle<'a, T>> for *const T {
        fn from(handle: Handle<'a, T>) -> Self {
            handle.ptr
        }
    }
    impl<'a, T> From<Handle<'a, T>> for *mut T {
        fn from(handle: Handle<'a, T>) -> Self {
            handle.ptr as *mut T
        }
    }
    impl<'a> From<Handle<'a, JSVal>> for JSVal {
        fn from(handle: Handle<'a, JSVal>) -> Self {
            handle.get()
        }
    }
    impl<'a> From<Handle<'a, jsid>> for jsid {
        fn from(handle: Handle<'a, jsid>) -> Self {
            handle.get()
        }
    }
    impl<'a> Handle<'a, jsid> {
        pub fn is_symbol(&self) -> bool {
            self.get().is_symbol()
        }
    }
    impl<'a> From<Handle<'a, *mut JSObject>> for *mut JSObject {
        fn from(handle: Handle<'a, *mut JSObject>) -> Self {
            handle.get()
        }
    }
    impl<T> Handle<'_, *mut T> {
        pub fn null() -> Self {
            Self { ptr: ptr::null(), _phantom: std::marker::PhantomData }
        }
    }
    impl<'a> Handle<'a, JSVal> {
        pub fn null() -> Self {
            // A zero-filled JSVal represents undefined, not the WebIDL null default.
            static NULL: JSVal = JSVal::null();
            Self { ptr: &NULL, _phantom: std::marker::PhantomData }
        }
        pub fn undefined() -> Self {
            undefined_argument()
        }
        pub fn is_boolean(&self) -> bool {
            self.get().is_boolean()
        }
        pub fn is_primitive(&self) -> bool {
            !self.get().is_object()
        }
        pub fn to_boolean(&self) -> bool {
            self.get().to_boolean()
        }
        pub fn to_string(&self) -> *mut JSString {
            self.get().to_string()
        }
        pub unsafe fn from_marked_location(ptr: *const JSVal) -> Self {
            unsafe { Self::from_raw(ptr) }
        }
    }

    #[derive(Debug, Copy, Clone)]
    #[repr(transparent)]
    pub struct MutableHandle<'a, T> {
        pub ptr: *mut T,
        _phantom: std::marker::PhantomData<&'a mut T>,
    }
    impl<'a, T> MutableHandle<'a, T> {
        pub unsafe fn from_raw<P: Into<*mut T>>(ptr: P) -> Self {
            Self {
                ptr: ptr.into(),
                _phantom: std::marker::PhantomData,
            }
        }
        pub fn null() -> Self {
            Self {
                ptr: ptr::null_mut(),
                _phantom: std::marker::PhantomData,
            }
        }
        pub fn as_ptr(self) -> *mut T {
            self.ptr
        }
        pub fn handle(&self) -> Handle<'_, T> {
            unsafe { Handle::from_raw(self.ptr as *const T) }
        }
        pub fn into_handle(self) -> Handle<'a, T> {
            unsafe { Handle::from_raw(self.ptr as *const T) }
        }
        pub fn get(self) -> T
        where
            T: Copy,
        {
            if self.ptr.is_null() {
                unsafe { std::mem::zeroed() }
            } else {
                unsafe { *self.ptr }
            }
        }
        pub fn set(&mut self, val: T) {
            if !self.ptr.is_null() {
                unsafe {
                    *self.ptr = val;
                }
            }
        }
        pub fn reborrow(&mut self) -> MutableHandle<'_, T> {
            MutableHandle {
                ptr: self.ptr,
                _phantom: std::marker::PhantomData,
            }
        }
    }
    impl<'a, T> std::ops::Deref for MutableHandle<'a, T> {
        type Target = T;
        fn deref(&self) -> &T {
            unsafe { &*self.ptr }
        }
    }
    impl<'a, T> std::ops::DerefMut for MutableHandle<'a, T> {
        fn deref_mut(&mut self) -> &mut T {
            unsafe { &mut *self.ptr }
        }
    }
    impl<'a, T> From<MutableHandle<'a, T>> for *mut T {
        fn from(handle: MutableHandle<'a, T>) -> Self {
            handle.ptr
        }
    }
    impl<'a> From<MutableHandle<'a, JSVal>> for JSVal {
        fn from(handle: MutableHandle<'a, JSVal>) -> Self {
            handle.get()
        }
    }

    // from_raw helpers — accessed as Handle::from_raw / MutableHandle::from_raw
    // These live in a nested module to avoid conflicting with the type alias at this level.
    pub mod handle_from_raw {
        pub unsafe fn Handle<T>(_: super::Handle<'static, T>, raw: *const T) -> *const T {
            raw
        }
        pub unsafe fn MutableHandle<T>(_: super::MutableHandle<'static, T>, raw: *mut T) -> *mut T {
            raw
        }
    }
    pub unsafe fn handle_from_raw<T>(raw: *const T) -> *const T {
        raw
    }
    pub unsafe fn mutable_handle_from_raw<T>(raw: *mut T) -> *mut T {
        raw
    }

    pub type HandleId<'a> = Handle<'a, jsid>;
    pub type HandleObject<'a> = Handle<'a, *mut JSObject>;
    pub type HandleValue<'a> = Handle<'a, JSVal>;
    #[derive(Debug, Copy, Clone)]
    #[repr(C)]
    pub struct HandleValueArray {
        pub length_: usize,
        pub elements_: *const JSVal,
    }
    impl HandleValueArray {
        pub fn empty() -> Self {
            Self {
                length_: 0,
                elements_: ptr::null(),
            }
        }
    }
    impl<'a> From<&crate::gc::RootedGuard<'a, Vec<JSVal>>> for HandleValueArray {
        fn from(values: &crate::gc::RootedGuard<'a, Vec<JSVal>>) -> Self {
            Self {
                length_: values.len(),
                elements_: values.as_ptr(),
            }
        }
    }
    impl From<&Vec<JSVal>> for HandleValueArray {
        fn from(values: &Vec<JSVal>) -> Self {
            Self {
                length_: values.len(),
                elements_: values.as_ptr(),
            }
        }
    }
    impl<'a> From<&crate::gc::RootedVec<'a, JSVal>> for HandleValueArray {
        fn from(values: &crate::gc::RootedVec<'a, JSVal>) -> Self {
            Self {
                length_: values.len(),
                elements_: values.as_ptr(),
            }
        }
    }
    pub type MutableHandleIdVector = *mut Vec<jsid>;
    pub type MutableHandleId<'a> = MutableHandle<'a, jsid>;
    pub type MutableHandleObject<'a> = MutableHandle<'a, *mut JSObject>;
    pub type MutableHandleValue<'a> = MutableHandle<'a, JSVal>;
    pub fn UndefinedHandleValue() -> HandleValue<'static> {
        undefined_argument()
    }
    /// A handle to an undefined value, for an argument a caller did not pass.
    fn undefined_argument() -> HandleValue<'static> {
        static UNDEFINED: std::sync::OnceLock<JSVal> = std::sync::OnceLock::new();
        // SAFETY: the value is static, so the handle outlives every use of it.
        unsafe { HandleValue::from_raw(UNDEFINED.get_or_init(JSVal::undefined) as *const JSVal) }
    }

    #[derive(Copy, Clone)]
    #[repr(C)]
    pub struct CallArgs {
        pub argc_: u32,
        _constructing_: bool,
        _pad_: [u8; 3],
        argv_: *const JSVal,
        rval_: *mut JSVal,
    }
    impl CallArgs {
        pub unsafe fn from_vp(vp: *mut JSVal, argc: u32) -> Self {
            CallArgs {
                argc_: argc,
                #[cfg(feature = "v8")]
                _constructing_: crate::bindings_bridge::CONSTRUCTING.with(|slot| slot.get() == vp),
                #[cfg(not(feature = "v8"))]
                _constructing_: false,
                _pad_: [0u8; 3],
                // SpiderMonkey layout: vp[0] holds the callee on entry and the return
                // value on exit, vp[1] is `this`, and arguments start at vp[2].
                argv_: unsafe { vp.offset(2) },
                rval_: vp,
            }
        }
        pub fn get(&self, index: u32) -> HandleValue<'_> {
            if (index as usize) < self.argc_ as usize {
                unsafe { HandleValue::from_raw(self.argv_.offset(index as isize)) }
            } else {
                // An argument the caller did not pass reads as undefined.
                undefined_argument()
            }
        }
        pub fn rval(&self) -> MutableHandleValue<'_> {
            unsafe { MutableHandleValue::from_raw(self.rval_) }
        }
        pub fn new_target(&self) -> HandleValue<'_> {
            if self.is_constructing() {
                // V8 constructor callbacks append new.target after the positional arguments.
                unsafe { HandleValue::from_raw(self.argv_.add(self.argc_ as usize)) }
            } else {
                HandleValue::null()
            }
        }
        pub fn callee(&self) -> HandleValue<'_> {
            if self.rval_.is_null() {
                HandleValue::null()
            } else {
                unsafe { HandleValue::from_raw(self.rval_ as *const JSVal) }
            }
        }
        pub fn thisv(&self) -> HandleValue<'_> {
            if self.rval_.is_null() {
                HandleValue::null()
            } else {
                unsafe { HandleValue::from_raw(self.rval_.add(1) as *const JSVal) }
            }
        }
        pub fn is_constructing(&self) -> bool {
            self._constructing_
        }
    }
    #[derive(Debug, Copy, Clone, PartialEq, Eq)]
    #[repr(usize)]
    pub enum JSErrNum {
        JSMSG_CANT_PREVENT_EXTENSIONS = 1,
        JSMSG_CANT_SET_PROTO = 2,
        JSMSG_CANT_DEFINE_WINDOW_NAMED_PROPERTY = 3,
        JSMSG_CANT_DELETE_WINDOW_NAMED_PROPERTY = 4,
        JSMSG_CANT_DEFINE_WINDOW_ELEMENT = 5,
        JSMSG_READ_ONLY = 6,
    }

    #[derive(Debug, Copy, Clone)]
    #[repr(C)]
    pub struct ObjectOpResult {
        pub code_: usize,
    }
    impl ObjectOpResult {
        pub fn succeed(&mut self) -> bool {
            self.code_ = 0;
            true
        }
        pub fn failNoIndexedSetter(&mut self) -> bool {
            false
        }
        pub fn fail_no_named_setter(&mut self) -> bool {
            false
        }
    }

    #[derive(Copy, Clone)]
    #[repr(C)]
    pub struct PropertyDescriptor {
        pub obj: *mut JSObject,
        pub attrs: u32,
        pub getter_: *mut JSObject,
        pub setter_: *mut JSObject,
        pub value_: JSVal,
        has_getter_: bool,
        has_setter_: bool,
        has_writable_: bool,
        has_value_: bool,
    }
    impl PropertyDescriptor {
        pub fn set_data_descriptor(&mut self, obj: *mut JSObject, value: JSVal, attrs: u32) {
            self.obj = obj;
            self.attrs = attrs;
            self.getter_ = ptr::null_mut();
            self.setter_ = ptr::null_mut();
            self.value_ = value;
            self.has_getter_ = false;
            self.has_setter_ = false;
            self.has_writable_ = true;
            self.has_value_ = true;
        }

        pub fn clear(&mut self) {
            *self = Self::default();
        }

        pub fn value(&self) -> JSVal {
            self.value_
        }

        pub fn hasGetter_(&self) -> bool {
            self.has_getter_
        }
        pub fn hasSetter_(&self) -> bool {
            self.has_setter_
        }
        pub fn hasWritable_(&self) -> bool {
            self.has_writable_
        }
        pub fn writable_(&self) -> bool {
            (self.attrs & JSPROP_READONLY) == 0
        }
        pub fn hasConfigurable_(&self) -> bool {
            self.obj != ptr::null_mut()
        }
        pub fn configurable_(&self) -> bool {
            (self.attrs & JSPROP_PERMANENT) == 0
        }
        pub fn hasEnumerable_(&self) -> bool {
            self.obj != ptr::null_mut()
        }
        pub fn hasValue_(&self) -> bool {
            self.has_value_
        }
        pub fn enumerable_(&self) -> bool {
            (self.attrs & JSPROP_ENUMERATE) != 0
        }
    }
    impl Default for PropertyDescriptor {
        fn default() -> Self {
            Self {
                obj: ptr::null_mut(),
                attrs: 0,
                getter_: ptr::null_mut(),
                setter_: ptr::null_mut(),
                value_: JSVal::default(),
                has_getter_: false,
                has_setter_: false,
                has_writable_: false,
                has_value_: false,
            }
        }
    }

    pub struct HeapPtr<T>(*mut T);
    impl<T> HeapPtr<T> {
        pub fn get(&self) -> *mut T {
            self.0
        }
    }
    /// A rooted slot for a value the engine's collector knows. The style
    /// threads of Servo read the slots of one DOM from several threads at
    /// once, so a read takes no borrow: a borrowed cell shared by threads
    /// failed on one load in eight and left the load unfinished. The slot is
    /// still set only on the thread of the page, while no style runs.
    pub struct Heap<T> {
        pub ptr: HeapPtr<T>,
        cell: UnsafeCell<Option<Box<T>>>,
    }
    impl<T> Heap<T> {
        pub fn new(val: T) -> Self {
            Self {
                ptr: HeapPtr(ptr::null_mut()),
                cell: UnsafeCell::new(Some(Box::new(val))),
            }
        }
        pub fn boxed(val: T) -> Box<Self> {
            Box::new(Self::new(val))
        }
        pub fn set(&self, val: T) {
            // SAFETY: only the thread of the page sets a slot. See the type.
            unsafe { *self.cell.get() = Some(Box::new(val)) };
        }
        pub fn get(&self) -> T
        where
            T: Copy,
        {
            // SAFETY: the slot is read in place, and no thread sets it now.
            unsafe {
                (*self.cell.get())
                    .as_ref()
                    .map(|value| **value)
                    .unwrap_or_else(|| std::mem::zeroed())
            }
        }
        pub fn handle(&self) -> *const T {
            // SAFETY: as in `get`.
            unsafe {
                (*self.cell.get())
                    .as_ref()
                    .map(|value| &**value as *const T)
                    .unwrap_or(ptr::null())
            }
        }
        pub unsafe fn get_unsafe(&self) -> *mut T {
            // SAFETY: the caller guarantees exclusive access to the slot.
            unsafe { (*self.cell.get()).as_mut() }
                .map(|value| &mut **value as *mut T)
                .unwrap_or(ptr::null_mut())
        }
        pub unsafe fn unbarriered_get(&self) -> *const T {
            self.handle()
        }
    }
    impl<T> Default for Heap<T> {
        fn default() -> Self {
            Self {
                ptr: HeapPtr(ptr::null_mut()),
                cell: UnsafeCell::new(None),
            }
        }
    }
    impl<T> std::fmt::Debug for Heap<T> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("Heap").finish()
        }
    }
    impl<T: Copy + PartialEq> PartialEq for Heap<T> {
        fn eq(&self, other: &Self) -> bool {
            self.get() == other.get()
        }
    }

    #[repr(u32)]
    #[derive(Debug, Copy, Clone, Hash, PartialEq, Eq)]
    pub enum JSValueType {
        JSVAL_TYPE_DOUBLE = 0,
        JSVAL_TYPE_INT32 = 1,
        JSVAL_TYPE_BOOLEAN = 2,
        JSVAL_TYPE_UNDEFINED = 3,
        JSVAL_TYPE_NULL = 4,
        JSVAL_TYPE_MAGIC = 5,
        JSVAL_TYPE_STRING = 6,
        JSVAL_TYPE_SYMBOL = 7,
        JSVAL_TYPE_PRIVATE_GCTHING = 8,
        JSVAL_TYPE_BIGINT = 9,
        JSVAL_TYPE_OBJECT = 12,
        JSVAL_TYPE_UNKNOWN = 32,
    }

    #[repr(u32)]
    #[derive(Debug, Copy, Clone, Hash, PartialEq, Eq)]
    pub enum JSJitInfo_OpType {
        Getter = 0,
        Setter = 1,
        Method = 2,
        StaticMethod = 3,
        InlinableNative = 4,
        TrampolineNative = 5,
        IgnoresReturnValueNative = 6,
        OpTypeCount = 7,
    }

    #[repr(u32)]
    #[derive(Debug, Copy, Clone, Hash, PartialEq, Eq)]
    pub enum JSJitInfo_AliasSet {
        AliasNone = 0,
        AliasDOMSets = 1,
        AliasEverything = 2,
        AliasSetCount = 3,
    }

    #[repr(i32)]
    #[derive(Debug, Copy, Clone, Hash, PartialEq, Eq)]
    pub enum JSJitInfo_ArgType {
        Null = 0,
        String = 1,
        Integer = 2,
        Double = 4,
        Boolean = 8,
        Object = 16,
        Any = 32,
        ArgTypeListEnd = 64,
    }

    #[derive(Copy, Clone)]
    #[repr(C)]
    pub struct JSJitGetterCallArgs {
        pub _base: *mut JSVal,
    }
    impl JSJitGetterCallArgs {
        pub fn get(&self, _index: u32) -> HandleValue<'_> {
            // A getter is called with no arguments.
            undefined_argument()
        }
        pub fn rval(&self) -> MutableHandleValue<'_> {
            unsafe { MutableHandleValue::from_raw(self._base) }
        }
    }
    #[derive(Copy, Clone)]
    #[repr(C)]
    pub struct JSJitMethodCallArgs {
        pub _base: *mut JSVal,
        pub argc_: u32,
    }
    impl JSJitMethodCallArgs {
        pub fn get(&self, index: u32) -> HandleValue<'_> {
            if index >= self.argc_ {
                return undefined_argument();
            }
            // Arguments start at vp[2] in the SpiderMonkey call layout.
            unsafe { HandleValue::from_raw(self._base.add(2 + index as usize) as *const JSVal) }
        }
        pub fn rval(&self) -> MutableHandleValue<'_> {
            unsafe { MutableHandleValue::from_raw(self._base) }
        }
    }
    #[derive(Copy, Clone)]
    #[repr(C)]
    pub struct JSJitSetterCallArgs {
        pub _base: *mut JSVal,
        pub argc_: u32,
    }
    impl JSJitSetterCallArgs {
        pub fn get(&self, index: u32) -> HandleValue<'_> {
            if index >= self.argc_ {
                return undefined_argument();
            }
            // Arguments start at vp[2] in the SpiderMonkey call layout.
            unsafe { HandleValue::from_raw(self._base.add(2 + index as usize) as *const JSVal) }
        }
        pub fn rval(&self) -> MutableHandleValue<'_> {
            unsafe { MutableHandleValue::from_raw(self._base) }
        }
    }

    #[repr(C)]
    pub struct JSJitInfo__bindgen_ty_1 {
        /// Argument index and whether WebIDL consumes a ByteString.
        pub string_argument: Option<(u8, bool)>,
        pub byte_string_pair: bool,
        pub variadic_strings: bool,
        pub optional_boolean: Option<u8>,
        /// Bit i marks a non-variadic, non-nullable number in a single signature.
        pub numeric_arguments: u8,
        pub text_encoder_into: bool,
        pub max_arguments: Option<u8>,
        pub method: Option<
            for<'a> unsafe extern "C" fn(
                *mut JSContext,
                HandleObject<'a>,
                *mut std::ffi::c_void,
                *const JSJitMethodCallArgs,
            ) -> bool,
        >,
        pub getter: Option<
            for<'a> unsafe extern "C" fn(
                *mut JSContext,
                HandleObject<'a>,
                *mut std::ffi::c_void,
                JSJitGetterCallArgs,
            ) -> bool,
        >,
        pub setter: Option<
            for<'a> unsafe extern "C" fn(
                *mut JSContext,
                HandleObject<'a>,
                *mut std::ffi::c_void,
                JSJitSetterCallArgs,
            ) -> bool,
        >,
        pub staticMethod: Option<unsafe extern "C" fn(*mut JSContext, u32, *mut JSVal) -> bool>,
        pub staticGetter: Option<
            for<'a> unsafe extern "C" fn(
                *mut JSContext,
                HandleObject<'a>,
                *mut std::ffi::c_void,
                JSJitGetterCallArgs,
            ) -> bool,
        >,
        pub staticSetter: Option<
            for<'a> unsafe extern "C" fn(
                *mut JSContext,
                HandleObject<'a>,
                *mut std::ffi::c_void,
                JSJitSetterCallArgs,
            ) -> bool,
        >,
    }
    impl Default for JSJitInfo__bindgen_ty_1 {
        fn default() -> Self {
            JSJitInfo__bindgen_ty_1 {
                string_argument: None,
                byte_string_pair: false,
                variadic_strings: false,
                optional_boolean: None,
                numeric_arguments: 0,
                text_encoder_into: false,
                max_arguments: None,
                method: None,
                getter: None,
                setter: None,
                staticMethod: None,
                staticGetter: None,
                staticSetter: None,
            }
        }
    }
    #[repr(C)]
    pub struct JSJitInfo__bindgen_ty_2 {
        pub protoID: u16,
    }
    #[repr(C)]
    pub struct JSJitInfo__bindgen_ty_3 {
        pub depth: u16,
    }

    #[repr(C)]
    pub struct JSJitInfo {
        pub __bindgen_anon_1: JSJitInfo__bindgen_ty_1,
        pub __bindgen_anon_2: JSJitInfo__bindgen_ty_2,
        pub __bindgen_anon_3: JSJitInfo__bindgen_ty_3,
        pub _bitfield_align_1: [u8; 0],
        pub _bitfield_1: __BindgenBitfieldUnit<[u8; 4usize]>,
    }

    #[repr(C)]
    pub struct JSTypedMethodJitInfo {
        pub base: JSJitInfo,
        pub argTypes: *const JSJitInfo_ArgType,
    }
    pub struct CompileOptions {
        pub asmJSOption_: AsmJSOption,
        importAttributes_: bool,
    }
    impl Default for CompileOptions {
        fn default() -> Self {
            Self {
                asmJSOption_: AsmJSOption::DisabledByAsmJSPref,
                importAttributes_: false,
            }
        }
    }
    impl CompileOptions {
        pub fn set_importAttributes_(&mut self, value: bool) {
            self.importAttributes_ = value;
        }
    }
    pub struct ContextOptions {
        pub compileOptions_: CompileOptions,
        wasm_: bool,
        wasmBaseline_: bool,
        wasmIon_: bool,
    }
    impl Default for ContextOptions {
        fn default() -> Self {
            Self {
                compileOptions_: CompileOptions::default(),
                wasm_: false,
                wasmBaseline_: false,
                wasmIon_: false,
            }
        }
    }
    impl ContextOptions {
        pub fn set_wasm_(&mut self, value: bool) {
            self.wasm_ = value;
        }
        pub fn set_wasmBaseline_(&mut self, value: bool) {
            self.wasmBaseline_ = value;
        }
        pub fn set_wasmIon_(&mut self, value: bool) {
            self.wasmIon_ = value;
        }
    }
    thread_local! {
        static CONTEXT_OPTIONS: RefCell<ContextOptions> = RefCell::new(ContextOptions::default());
    }
    pub fn context_options_ref() -> *mut ContextOptions {
        CONTEXT_OPTIONS.with(|options| options.as_ptr())
    }

    pub type NativeCallback = unsafe extern "C" fn(*mut JSContext, u32, *mut JSVal) -> bool;

    pub trait ToNativeCallback {
        fn to_native_callback(self) -> Option<NativeCallback>;
    }

    impl ToNativeCallback for Option<NativeCallback> {
        fn to_native_callback(self) -> Option<NativeCallback> {
            self
        }
    }

    impl ToNativeCallback for NativeCallback {
        fn to_native_callback(self) -> Option<NativeCallback> {
            Some(self)
        }
    }

    #[derive(Copy, Clone)]
    #[repr(C)]
    pub struct JSNativeWrapper {
        pub op: Option<NativeCallback>,
        pub info: *const JSJitInfo,
    }

    #[repr(C)]
    pub struct __BindgenBitfieldUnit<Storage> {
        storage: Storage,
    }
    impl<Storage> __BindgenBitfieldUnit<Storage> {
        pub const fn new(storage: Storage) -> Self {
            Self { storage }
        }
    }

    #[derive(Copy, Clone)]
    #[repr(C)]
    pub struct ProxyClassExtensionDef {
        _private: u8,
    }

    #[derive(Copy, Clone)]
    #[repr(C)]
    pub struct JSClassDef {
        pub name: *const std::os::raw::c_char,
        pub flags: u32,
        pub cOps: *const JSClassOps,
        pub spec: *const std::ffi::c_void,
        pub ext: *const ProxyClassExtensionDef,
        pub oOps: *const ObjectOps,
    }

    #[repr(C)]
    pub struct JSClassOps {
        pub addProperty:
            Option<unsafe extern "C" fn(*mut JSContext, *mut JSObject, jsid, *const JSVal)>,
        pub delProperty:
            Option<unsafe extern "C" fn(*mut JSContext, *mut JSObject, jsid, *const JSVal)>,
        pub enumerate: Option<unsafe extern "C" fn(*mut JSContext, *mut JSObject)>,
        pub newEnumerate: Option<
            for<'a> unsafe extern "C" fn(
                *mut JSContext,
                HandleObject<'a>,
                MutableHandleIdVector,
                bool,
            ) -> bool,
        >,
        pub resolve: Option<
            for<'a, 'b> unsafe extern "C" fn(
                *mut JSContext,
                HandleObject<'a>,
                HandleId<'b>,
                *mut bool,
            ) -> bool,
        >,
        pub mayResolve:
            Option<unsafe extern "C" fn(*const JSAtomState, PropertyKey, *mut JSObject) -> bool>,
        pub finalize: Option<unsafe extern "C" fn(*mut GCContext, *mut JSObject)>,
        pub call: Option<unsafe extern "C" fn(*mut JSContext, u32, *mut JSVal) -> bool>,
        pub construct: Option<unsafe extern "C" fn(*mut JSContext, u32, *mut JSVal) -> bool>,
        pub trace: Option<unsafe extern "C" fn(*mut JSTracer, *mut JSObject)>,
    }
    unsafe impl Sync for JSClassDef {}
    unsafe impl Sync for JSClassOps {}
    pub static ProxyClassOps: JSClassOps = JSClassOps {
        addProperty: None,
        delProperty: None,
        enumerate: None,
        newEnumerate: None,
        resolve: None,
        mayResolve: None,
        finalize: None,
        call: None,
        construct: None,
        trace: None,
    };
    pub static ProxyClassExtension: ProxyClassExtensionDef = ProxyClassExtensionDef { _private: 0 };
    pub static ProxyClass: JSClassDef = JSClassDef {
        name: std::ptr::null(),
        flags: 1 << 3,
        cOps: &ProxyClassOps,
        spec: std::ptr::null(),
        ext: &ProxyClassExtension,
        oOps: std::ptr::null(),
    };

    #[derive(Copy, Clone)]
    #[repr(C)]
    pub union JSPropertySpec_Name {
        pub string_: *const std::os::raw::c_char,
        pub symbol_: usize,
    }

    #[derive(Copy, Clone)]
    #[repr(C)]
    pub union JSPropertySpec_Accessor {
        pub native: JSNativeWrapper,
    }

    #[derive(Copy, Clone)]
    #[repr(C)]
    pub struct JSPropertySpec_AccessorsOrValue_Accessors {
        pub getter: JSPropertySpec_Accessor,
        pub setter: JSPropertySpec_Accessor,
    }

    #[derive(Copy, Clone)]
    #[repr(u8)]
    pub enum JSPropertySpec_Kind {
        Value = 0,
        SelfHostedAccessor = 1,
        NativeAccessor = 2,
    }

    #[derive(Copy, Clone)]
    #[repr(u8)]
    pub enum JSPropertySpec_ValueWrapper_Type {
        String = 0,
        Int32 = 1,
        Double = 2,
    }

    #[derive(Copy, Clone)]
    #[repr(C)]
    pub union JSPropertySpec_ValueWrapper__bindgen_ty_1 {
        pub string: *const std::os::raw::c_char,
        pub int32: i32,
        pub double_: f64,
    }

    #[derive(Copy, Clone)]
    #[repr(C)]
    pub struct JSPropertySpec_ValueWrapper {
        pub type_: JSPropertySpec_ValueWrapper_Type,
        pub __bindgen_anon_1: JSPropertySpec_ValueWrapper__bindgen_ty_1,
    }

    #[derive(Copy, Clone)]
    #[repr(C)]
    pub union JSPropertySpec_AccessorsOrValue {
        pub accessors: JSPropertySpec_AccessorsOrValue_Accessors,
        pub value: JSPropertySpec_ValueWrapper,
    }

    #[repr(C)]
    pub struct JSPropertySpec {
        pub name: JSPropertySpec_Name,
        pub attributes_: u32,
        pub kind_: JSPropertySpec_Kind,
        pub u: JSPropertySpec_AccessorsOrValue,
    }
    unsafe impl Sync for JSPropertySpec {}
    impl JSPropertySpec {
        pub const ZERO: Self = JSPropertySpec {
            name: JSPropertySpec_Name {
                string_: ptr::null(),
            },
            attributes_: 0,
            kind_: JSPropertySpec_Kind::NativeAccessor,
            u: JSPropertySpec_AccessorsOrValue {
                accessors: JSPropertySpec_AccessorsOrValue_Accessors {
                    getter: JSPropertySpec_Accessor {
                        native: JSNativeWrapper {
                            op: None,
                            info: ptr::null(),
                        },
                    },
                    setter: JSPropertySpec_Accessor {
                        native: JSNativeWrapper {
                            op: None,
                            info: ptr::null(),
                        },
                    },
                },
            },
        };
    }

    #[repr(C)]
    pub struct JSFunctionSpec {
        pub name: JSPropertySpec_Name,
        pub call: JSNativeWrapper,
        pub nargs: u16,
        pub flags: u16,
        pub selfHostedName: *const std::os::raw::c_char,
    }
    unsafe impl Sync for JSFunctionSpec {}

    pub const JSCLASS_IS_DOMJSCLASS: u32 = 1 << 4;
    pub const JSCLASS_IS_GLOBAL: u32 = 1 << 5;
    pub const JSCLASS_FOREGROUND_FINALIZE: u32 = 1 << 6;
    pub const JSCLASS_RESERVED_SLOTS_SHIFT: u32 = 8;
    pub const JSCLASS_RESERVED_SLOTS_MASK: u32 = 0xff << 8;
    pub const JSCLASS_GLOBAL_SLOT_COUNT: u32 = 4;
    pub const JSPROP_RESOLVING: u32 = 0x8000;
    pub const JSPROP_ENUMERATE: u32 = 0x01;
    pub const JSPROP_READONLY: u32 = 0x02;
    pub const JSPROP_PERMANENT: u32 = 0x04;
    pub const JSFUN_STUB_GSOPS: u32 = 0;
    pub const JSITER_HIDDEN: u32 = 0x1;
    pub const JSITER_OWNONLY: u32 = 0x8;
    pub const JSITER_SYMBOLS: u32 = 0x100;
    pub const JS_CALLEE: u32 = 0;

    pub struct JSProtoKey(pub u32);

    pub mod JS {
        pub const ProtoKey: u32 = 0;
        #[derive(Copy, Clone)]
        pub struct TaggedColumnNumberOneOrigin {
            pub value_: u32,
        }
    }

    /// What `IsCallable` accepts: a handle to a value, or an object.
    pub trait CallableArg {
        fn callable_object(self) -> Option<*mut JSObject>;
    }

    impl<'a> CallableArg for Handle<'a, JSVal> {
        fn callable_object(self) -> Option<*mut JSObject> {
            // SAFETY: a handle points at a valid value for as long as it lives.
            let value = unsafe { *self.ptr };
            if value.is_object() {
                Some(value.to_object())
            } else {
                None
            }
        }
    }

    impl CallableArg for *mut JSObject {
        fn callable_object(self) -> Option<*mut JSObject> {
            if self.is_null() {
                None
            } else {
                Some(self)
            }
        }
    }

    pub fn IsCallable<T: CallableArg>(value: T) -> bool {
        value
            .callable_object()
            .is_some_and(crate::v8_glue::is_callable_object)
    }
    pub fn GetWellKnownSymbol<C, W>(_cx: C, _which: W) -> JSVal {
        JSVal::default()
    }
    #[cfg(not(feature = "v8"))]
    pub fn GetRealmErrorPrototype<C: ?Sized>(_cx: &C) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn GetRealmErrorPrototype<C: ?Sized>(_cx: &C) -> *mut JSObject {
        crate::v8_glue::get_realm_error_prototype()
    }
    #[cfg(not(feature = "v8"))]
    pub fn GetRealmFunctionPrototype<C: ?Sized>(_cx: &C) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn GetRealmFunctionPrototype<C: ?Sized>(_cx: &C) -> *mut JSObject {
        crate::v8_glue::get_realm_function_prototype()
    }
    #[cfg(not(feature = "v8"))]
    pub fn GetRealmIteratorPrototype<C: ?Sized>(_cx: &C) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn GetRealmIteratorPrototype<C: ?Sized>(_cx: &C) -> *mut JSObject {
        crate::v8_glue::get_realm_iterator_prototype()
    }
    #[cfg(not(feature = "v8"))]
    pub fn GetRealmObjectPrototype<C: ?Sized>(_cx: &C) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn GetRealmObjectPrototype<C: ?Sized>(_cx: &C) -> *mut JSObject {
        crate::v8_glue::get_realm_object_prototype()
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_AtomizeAndPinString<C, S>(_cx: C, _s: S) -> *mut JSString {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn JS_AtomizeAndPinString<C, S: ToBytePtr>(_cx: C, s: S) -> *mut JSString {
        let bytes = s.to_byte_ptr();
        if bytes.is_null() {
            return ptr::null_mut();
        }
        // SAFETY: JSAPI string name inputs are null-terminated C strings.
        let len = unsafe { std::ffi::CStr::from_ptr(bytes as *const std::os::raw::c_char) }
            .to_bytes()
            .len();
        crate::v8_glue::atomize_string_n(ptr::null_mut(), bytes, len)
    }
    #[cfg(not(feature = "v8"))]
    pub fn ArrayBufferClone<C>(
        _cx: C,
        _obj: HandleObject<'_>,
        _byte_offset: usize,
        _byte_length: usize,
    ) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn ArrayBufferClone<C>(
        _cx: C,
        obj: HandleObject<'_>,
        byte_offset: usize,
        byte_length: usize,
    ) -> *mut JSObject {
        crate::v8_glue::clone_array_buffer(obj.get(), byte_offset, byte_length)
    }
    pub type BuildIdCharVector = std::ffi::c_void;
    #[derive(Copy, Clone)]
    pub struct DOMCallbacks {
        pub instanceClassMatchesProto:
            Option<unsafe extern "C" fn(*const JSClass, u32, u32) -> bool>,
        pub instanceClassIsError: Option<unsafe extern "C" fn(*const JSClass) -> bool>,
    }
    #[derive(Copy, Clone)]
    pub struct Dispatchable_MaybeShuttingDown;
    impl Dispatchable_MaybeShuttingDown {
        pub const NotShuttingDown: Self = Self;
    }
    pub type DispatchablePointer = std::ffi::c_void;
    pub struct JSGCParamKey;
    impl JSGCParamKey {
        pub const JSGC_MAX_BYTES: u32 = 0;
        pub const JSGC_INCREMENTAL_GC_ENABLED: u32 = 1;
        pub const JSGC_PER_ZONE_GC_ENABLED: u32 = 2;
        pub const JSGC_SLICE_TIME_BUDGET_MS: u32 = 3;
        pub const JSGC_COMPACTING_ENABLED: u32 = 4;
        pub const JSGC_HIGH_FREQUENCY_TIME_LIMIT: u32 = 5;
        pub const JSGC_LOW_FREQUENCY_HEAP_GROWTH: u32 = 6;
        pub const JSGC_HIGH_FREQUENCY_LARGE_HEAP_GROWTH: u32 = 7;
        pub const JSGC_HIGH_FREQUENCY_SMALL_HEAP_GROWTH: u32 = 8;
        pub const JSGC_SMALL_HEAP_SIZE_MAX: u32 = 9;
        pub const JSGC_LARGE_HEAP_SIZE_MIN: u32 = 10;
        pub const JSGC_MIN_EMPTY_CHUNK_COUNT: u32 = 11;
    }
    pub struct JSJitCompilerOption;
    impl JSJitCompilerOption {
        pub const JSJITCOMPILER_BASELINE_INTERPRETER_ENABLE: u32 = 0;
        pub const JSJITCOMPILER_BASELINE_ENABLE: u32 = 1;
        pub const JSJITCOMPILER_ION_ENABLE: u32 = 2;
        pub const JSJITCOMPILER_NATIVE_REGEXP_ENABLE: u32 = 3;
        pub const JSJITCOMPILER_BASELINE_WARMUP_TRIGGER: u32 = 4;
        pub const JSJITCOMPILER_ION_NORMAL_WARMUP_TRIGGER: u32 = 5;
    }
    pub type JSScript = std::ffi::c_void;
    pub struct JSSecurityCallbacks {
        pub contentSecurityPolicyAllows: Option<
            unsafe extern "C" fn(
                *mut JSContext,
                RuntimeCode,
                HandleString<'_>,
                CompilationType,
                Handle<'_, Vec<*mut JSString>>,
                HandleString<'_>,
                Handle<'_, Vec<JSVal>>,
                HandleValue<'_>,
                *mut bool,
            ) -> bool,
        >,
        pub codeForEvalGets: Option<
            unsafe extern "C" fn(*mut JSContext, HandleObject<'_>, MutableHandleString<'_>) -> bool,
        >,
        pub subsumes: Option<unsafe extern "C" fn(*mut JSPrincipals, *mut JSPrincipals) -> bool>,
    }
    unsafe impl Sync for JSSecurityCallbacks {}
    pub type JSStructuredCloneReader = std::ffi::c_void;
    pub type JSStructuredCloneWriter = std::ffi::c_void;
    pub type MimeType = std::ffi::c_void;
    #[derive(Copy, Clone, PartialEq, Eq)]
    #[repr(u32)]
    pub enum ModuleErrorBehaviour {
        ThrowModuleErrorsSync = 0,
    }
    #[derive(Copy, Clone, PartialEq, Eq, Hash)]
    #[repr(u32)]
    pub enum ModuleType {
        Unknown = 0,
        JavaScript = 1,
        JSON = 2,
        CSS = 3,
    }
    #[derive(Copy, Clone)]
    #[repr(u32)]
    pub enum PromiseRejectionHandlingState {
        Unhandled = 0,
        Handled = 1,
    }
    #[derive(Copy, Clone, PartialEq, Eq)]
    #[repr(u32)]
    pub enum PromiseState {
        Pending = 0,
        Fulfilled = 1,
        Rejected = 2,
    }
    #[derive(Copy, Clone)]
    #[repr(u32)]
    pub enum RuntimeCode {
        JS = 0,
        WASM = 1,
    }
    pub type ScriptEnvironmentPreparer_Closure = std::ffi::c_void;
    pub fn SetProcessBuildIdOp<F>(_op: F) {}
    pub type StreamConsumer = std::ffi::c_void;
    #[derive(Copy, Clone, PartialEq, Eq)]
    pub enum Type {
        Int8,
        Uint8,
        Uint8Clamped,
        Int16,
        Uint16,
        Float16,
        Int32,
        Uint32,
        Float32,
        Int64,
        Float64,
        BigInt64,
        BigUint64,
        Simd128,
        MaxTypedArrayViewType,
    }
    #[derive(Copy, Clone, PartialEq, Eq)]
    pub enum JSType {
        JSTYPE_UNDEFINED,
        JSTYPE_OBJECT,
        JSTYPE_FUNCTION,
        JSTYPE_STRING,
        JSTYPE_NUMBER,
        JSTYPE_BOOLEAN,
        JSTYPE_SYMBOL,
        JSTYPE_NULL,
    }
    #[derive(Copy, Clone, PartialEq, Eq)]
    pub enum ESClass {
        Other,
        Object,
        Array,
        Function,
        Map,
        Set,
        Date,
        RegExp,
    }
    #[derive(Copy, Clone, PartialEq, Eq)]
    #[repr(u32)]
    pub enum CompilationType {
        Function,
        Script,
        Module,
    }
    #[derive(Copy, Clone)]
    pub enum AsmJSOption {
        Enabled,
        DisabledByAsmJSPref,
    }
    #[derive(Copy, Clone)]
    pub enum SavedFrameSelfHosted {
        Include,
        Exclude,
    }
    pub type HandleString<'a> = Handle<'a, *mut JSString>;
    pub type MutableHandleString<'a> = MutableHandle<'a, *mut JSString>;
    pub const JSCLASS_DELAY_METADATA_BUILDER: u32 = 0;
    pub const JSClass_NON_NATIVE: u32 = 0;
    pub fn ArrayBufferCopyData<C>(
        _cx: C,
        _to: HandleObject<'_>,
        _to_offset: usize,
        _from: HandleObject<'_>,
        _from_offset: usize,
        _len: usize,
    ) -> bool {
        #[cfg(feature = "v8")]
        return crate::v8_glue::stream_buffers::copy(
            _to.get(), _to_offset, _from.get(), _from_offset, _len,
        );
        #[cfg(not(feature = "v8"))]
        false
    }
    #[cfg(not(feature = "v8"))]
    pub fn GetArrayBufferByteLength<O>(_obj: O) -> usize {
        0
    }
    #[cfg(feature = "v8")]
    pub fn GetArrayBufferByteLength<O>(obj: O) -> usize
    where
        O: Into<*mut JSObject>,
    {
        crate::v8_glue::array_buffer_len(obj.into())
    }
    pub fn HasDefinedArrayBufferDetachKey<C>(
        _cx: C,
        _obj: HandleObject<'_>,
        is_defined: &mut bool,
    ) -> bool {
        #[cfg(feature = "v8")]
        {
            *is_defined = !crate::v8_glue::stream_buffers::transferable(_obj.get());
            true
        }
        #[cfg(not(feature = "v8"))]
        { false }
    }
    #[cfg(not(feature = "v8"))]
    pub fn IsArrayBufferObject<O>(_obj: O) -> bool {
        false
    }
    #[cfg(feature = "v8")]
    pub fn IsArrayBufferObject<O>(obj: O) -> bool
    where
        O: Into<*mut JSObject>,
    {
        crate::v8_glue::is_array_buffer(obj.into())
    }
    #[cfg(not(feature = "v8"))]
    pub fn IsDetachedArrayBufferObject<O>(_obj: O) -> bool {
        false
    }
    #[cfg(feature = "v8")]
    pub fn IsDetachedArrayBufferObject<O>(obj: O) -> bool
    where
        O: Into<*mut JSObject>,
    {
        crate::v8_glue::is_detached_array_buffer(obj.into())
    }
    #[cfg(not(feature = "v8"))]
    pub fn IsConstructor<O>(_obj: O) -> bool {
        false
    }
    #[cfg(feature = "v8")]
    pub fn IsConstructor(obj: *mut JSObject) -> bool {
        crate::v8_glue::is_constructor(obj)
    }
    #[cfg(not(feature = "v8"))]
    pub fn IsPromiseObject<O>(_obj: O) -> bool {
        false
    }
    #[cfg(feature = "v8")]
    pub fn IsPromiseObject<O>(obj: O) -> bool
    where
        O: Into<*mut JSObject>,
    {
        crate::v8_glue::promises::is_promise(obj.into())
    }
    pub fn JS_AddInterruptCallback<C, F>(_cx: C, _callback: F) -> bool {
        false
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_ForwardSetPropertyTo<C, O, I, V, R, S>(
        _cx: C,
        _obj: O,
        _id: I,
        _v: V,
        _receiver: R,
        _result: S,
    ) -> bool {
        false
    }
    #[cfg(feature = "v8")]
    pub fn JS_ForwardSetPropertyTo<C, O, I, V, R, S>(
        _cx: C,
        obj: O,
        id: I,
        v: V,
        _receiver: R,
        _result: S,
    ) -> bool
    where
        O: Into<*mut JSObject>,
        I: Into<jsid>,
        V: ToJsapiPropertyValue,
    {
        crate::v8_glue::set_property_by_jsid(obj.into(), id.into(), v.to_jsapi_property_value())
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_GetArrayBufferViewBuffer<C>(
        _cx: C,
        _obj: HandleObject<'_>,
        is_shared: &mut bool,
    ) -> *mut JSObject {
        *is_shared = false;
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn JS_GetArrayBufferViewBuffer<C>(
        _cx: C,
        obj: HandleObject<'_>,
        is_shared: &mut bool,
    ) -> *mut JSObject {
        *is_shared = false;
        crate::v8_glue::array_view_buffer(obj.get())
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_GetArrayBufferViewByteLength<O>(_obj: O) -> usize {
        0
    }
    #[cfg(feature = "v8")]
    pub fn JS_GetArrayBufferViewByteLength<O>(obj: O) -> usize
    where
        O: Into<*mut JSObject>,
    {
        crate::v8_glue::array_view_byte_length(obj.into())
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_GetArrayBufferViewByteOffset<O>(_obj: O) -> usize {
        0
    }
    #[cfg(feature = "v8")]
    pub fn JS_GetArrayBufferViewByteOffset<O>(obj: O) -> usize
    where
        O: Into<*mut JSObject>,
    {
        crate::v8_glue::array_view_byte_offset(obj.into())
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_GetArrayBufferViewType<O>(_obj: O) -> Type {
        Type::MaxTypedArrayViewType
    }
    #[cfg(feature = "v8")]
    pub fn JS_GetArrayBufferViewType<O>(obj: O) -> Type
    where
        O: Into<*mut JSObject>,
    {
        crate::v8_glue::array_view_type(obj.into())
    }
    pub fn JS_GetFunctionArity<F>(_fun: F) -> u16 {
        0
    }
    pub fn JS_GetFunctionDisplayId<C, F, O>(_cx: C, _fun: F, _out: O) -> bool {
        false
    }
    pub fn JS_GetFunctionId<C, F, O>(_cx: C, _fun: F, _out: O) -> bool {
        false
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_GetOwnPropertyDescriptorById<C, O, I, D, F>(
        _cx: C,
        _obj: O,
        _id: I,
        _desc: D,
        _found: F,
    ) -> bool {
        false
    }
    #[cfg(feature = "v8")]
    pub fn JS_GetOwnPropertyDescriptorById<C, O, I, D, F>(
        _cx: C,
        obj: O,
        id: I,
        desc: D,
        is_none: F,
    ) -> bool
    where
        O: Into<*mut JSObject>,
        I: Into<jsid>,
        D: Into<*mut PropertyDescriptor>,
        F: SetJsapiBoolOut,
    {
        crate::v8_glue::get_property_descriptor_by_jsid(obj.into(), id.into(), desc.into(), is_none)
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_GetPendingException<C>(_cx: C, _vp: MutableHandleValue<'_>) -> bool {
        false
    }
    #[cfg(feature = "v8")]
    pub fn JS_GetPendingException<C>(_cx: C, vp: MutableHandleValue<'_>) -> bool {
        if let Some(val) = crate::v8_glue::get_pending_exception() {
            vp.set_jsapi_val_out(val);
            true
        } else {
            false
        }
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_GetPropertyById<C, O, I, V>(_cx: C, _obj: O, _id: I, _vp: V) -> bool {
        false
    }
    #[cfg(feature = "v8")]
    pub fn JS_GetPropertyById<C, O, I, V>(_cx: C, obj: O, id: I, vp: V) -> bool
    where
        O: Into<*mut JSObject>,
        I: Into<jsid>,
        V: SetJsapiValOut,
    {
        let obj = obj.into();
        match crate::bindings_bridge::get_property(obj, id.into(), JSVal::from_object(obj)) {
            Some(val) => {
                vp.set_jsapi_val_out(val);
                true
            },
            None => false,
        }
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_GetStringLength<S>(_s: S) -> usize {
        0
    }
    #[cfg(feature = "v8")]
    pub fn JS_GetStringLength<S: Into<*mut JSString>>(s: S) -> usize {
        crate::v8_glue::string_len(s.into())
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_GetTypedArrayLength<O>(_obj: O) -> usize {
        0
    }
    #[cfg(feature = "v8")]
    pub fn JS_GetTypedArrayLength<O>(obj: O) -> usize
    where
        O: Into<*mut JSObject>,
    {
        crate::v8_glue::typed_array_length(obj.into())
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_HasOwnPropertyById<C, O, I, F>(_cx: C, _obj: O, _id: I, _found: F) -> bool {
        false
    }
    #[cfg(feature = "v8")]
    pub fn JS_HasOwnPropertyById<C, O, I, F>(_cx: C, obj: O, id: I, found: F) -> bool
    where
        O: Into<*mut JSObject>,
        I: Into<jsid>,
        F: SetJsapiBoolOut,
    {
        found.set_jsapi_bool_out(crate::v8_glue::has_property_by_jsid(obj.into(), id.into()));
        true
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_IsArrayBufferViewObject<O>(_obj: O) -> bool {
        false
    }
    #[cfg(feature = "v8")]
    pub fn JS_IsArrayBufferViewObject<O>(obj: O) -> bool
    where
        O: Into<*mut JSObject>,
    {
        crate::v8_glue::is_array_buffer_view(obj.into())
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_IsTypedArrayObject<O>(_obj: O) -> bool {
        false
    }
    #[cfg(feature = "v8")]
    pub fn JS_IsTypedArrayObject<O>(obj: O) -> bool
    where
        O: Into<*mut JSObject>,
    {
        crate::v8_glue::is_typed_array(obj.into())
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_NewDataView<C>(
        _cx: C,
        _obj: HandleObject<'_>,
        _offset: usize,
        _len: usize,
    ) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn JS_NewDataView<C>(
        _cx: C,
        obj: HandleObject<'_>,
        offset: usize,
        len: usize,
    ) -> *mut JSObject {
        crate::v8_glue::new_data_view(obj.get(), offset, len)
    }
    #[cfg(not(feature = "v8"))]
    pub fn CurrentGlobalOrNull<C: ?Sized>(_cx: &C) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn CurrentGlobalOrNull<C: ?Sized>(_cx: &C) -> *mut JSObject {
        crate::v8_glue::current_global_object()
    }
    pub fn DisableJitBackend() {}
    #[cfg(not(feature = "v8"))]
    pub fn GetObjectRealmOrNull<O>(_obj: O) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn GetObjectRealmOrNull(obj: *mut JSObject) -> *mut JSObject {
        crate::v8_glue::resolve_object_global(obj)
    }
    #[cfg(not(feature = "v8"))]
    pub fn GetPropertyKeys<C, O, F, V>(_cx: C, _obj: O, _flags: F, _props: V) -> bool {
        false
    }
    #[cfg(feature = "v8")]
    pub fn GetPropertyKeys<C, O, F, V>(_cx: C, obj: O, _flags: F, props: V) -> bool
    where
        O: Into<*mut JSObject>,
        V: Into<MutableHandleIdVector>,
    {
        crate::v8_glue::get_property_keys(obj.into(), props.into())
    }
    pub fn GetRealmPrincipals<T>(realm: *mut T) -> *mut JSPrincipals {
        crate::v8_glue::realm_principals(realm.cast())
    }
    #[cfg(not(feature = "v8"))]
    pub fn NewFunctionWithReserved<C, N>(
        _cx: C,
        _native: Option<NativeCallback>,
        _nargs: u32,
        _flags: u32,
        _name: N,
    ) -> *mut JSFunction {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn NewFunctionWithReserved<C, N>(
        _cx: C,
        native: Option<NativeCallback>,
        nargs: u32,
        flags: u32,
        name: N,
    ) -> *mut JSFunction
    where
        N: ToBytePtr,
    {
        let name = crate::v8_glue::property_name_from_raw(name.to_byte_ptr());
        crate::v8_glue::js_new_function(ptr::null_mut(), native, nargs, flags, name)
    }
    pub fn JS_WriteBytes<W>(_writer: W, _data: *const std::ffi::c_void, _len: usize) -> bool {
        false
    }
    pub fn JS_ReadBytes<R>(_reader: R, _data: *mut std::ffi::c_void, _len: usize) -> bool {
        false
    }
    pub fn GetSavedFrameFunctionDisplayName<C, O, S, R>(
        _cx: *mut JSContext,
        _principals: C,
        _obj: O,
        _name: S,
        _self_hosted: R,
    ) -> bool {
        false
    }
    pub fn GetSavedFrameSource<C, O, S, R>(
        _cx: *mut JSContext,
        _principals: C,
        _obj: O,
        _source: S,
        _self_hosted: R,
    ) -> bool {
        false
    }
    pub fn GetSavedFrameLine<C, O, L, R>(
        _cx: *mut JSContext,
        _principals: C,
        _obj: O,
        _line: L,
        _self_hosted: R,
    ) -> bool {
        false
    }
    pub fn GetSavedFrameColumn<C, O, L, R>(
        _cx: *mut JSContext,
        _principals: C,
        _obj: O,
        _column: L,
        _self_hosted: R,
    ) -> bool {
        false
    }
    pub fn JS_NewStringCopyUTF8N<C, S>(_cx: C, _s: S) -> *mut JSString {
        ptr::null_mut()
    }
    pub fn JS_ReadUint32Pair<R>(_reader: R, _a: *mut u32, _b: *mut u32) -> bool {
        false
    }
    pub fn JS_SetImmutablePrototype<C, O>(_cx: C, _obj: O, succeeded: *mut bool) -> bool {
        if !succeeded.is_null() {
            unsafe {
                *succeeded = true;
            }
        }
        true
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_SetPendingException<C, B>(_cx: C, _val: JSVal, _behavior: B) {}
    #[cfg(feature = "v8")]
    pub fn JS_SetPendingException<C, B>(_cx: C, val: JSVal, _behavior: B) {
        crate::v8_glue::set_pending_exception(val);
    }
    pub fn JS_ValueToFunction<C>(_cx: C, _val: JSVal) -> *mut JSObject {
        ptr::null_mut()
    }
    pub fn JS_WriteUint32Pair<W>(_writer: W, _a: u32, _b: u32) -> bool {
        false
    }
    #[cfg(not(feature = "v8"))]
    pub fn NewArrayBuffer<C>(_cx: C, _len: usize) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn NewArrayBuffer<C>(_cx: C, len: usize) -> *mut JSObject {
        crate::v8_glue::new_array_buffer(len)
    }
    #[cfg(not(feature = "v8"))]
    pub unsafe fn NewExternalArrayBuffer(
        _cx: *mut JSContext,
        _len: usize,
        _data: *mut std::ffi::c_void,
        _free_func: Option<unsafe extern "C" fn(*mut std::ffi::c_void, *mut std::ffi::c_void)>,
        _free_user_data: *mut std::ffi::c_void,
    ) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub unsafe fn NewExternalArrayBuffer(
        _cx: *mut JSContext,
        len: usize,
        data: *mut std::ffi::c_void,
        free_func: Option<unsafe extern "C" fn(*mut std::ffi::c_void, *mut std::ffi::c_void)>,
        free_user_data: *mut std::ffi::c_void,
    ) -> *mut JSObject {
        let buffer = unsafe { crate::v8_glue::new_array_buffer_with_contents(len, data.cast()) };
        // V8 owns a copy, so the caller's allocation is no longer needed.
        if !buffer.is_null() && let Some(free) = free_func {
            unsafe { free(data, free_user_data) };
        }
        buffer
    }
    #[cfg(not(feature = "v8"))]
    pub unsafe fn DetachArrayBuffer<C, O>(_cx: C, _obj: O) -> bool {
        false
    }
    #[cfg(feature = "v8")]
    pub unsafe fn DetachArrayBuffer<C, O>(_cx: C, obj: O) -> bool
    where
        O: Into<*mut JSObject>,
    {
        crate::v8_glue::detach_array_buffer(obj.into())
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_NewBigInt64ArrayWithBuffer<C>(
        _cx: C,
        _buffer: HandleObject<'_>,
        _offset: usize,
        _len: i64,
    ) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn JS_NewBigInt64ArrayWithBuffer<C>(
        _cx: C,
        buffer: HandleObject<'_>,
        offset: usize,
        len: i64,
    ) -> *mut JSObject {
        crate::v8_glue::new_typed_array_with_buffer(buffer.get(), offset, len, Type::BigInt64)
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_NewBigUint64ArrayWithBuffer<C>(
        _cx: C,
        _buffer: HandleObject<'_>,
        _offset: usize,
        _len: i64,
    ) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn JS_NewBigUint64ArrayWithBuffer<C>(
        _cx: C,
        buffer: HandleObject<'_>,
        offset: usize,
        len: i64,
    ) -> *mut JSObject {
        crate::v8_glue::new_typed_array_with_buffer(buffer.get(), offset, len, Type::BigUint64)
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_NewFloat16ArrayWithBuffer<C>(
        _cx: C,
        _buffer: HandleObject<'_>,
        _offset: usize,
        _len: i64,
    ) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn JS_NewFloat16ArrayWithBuffer<C>(
        _cx: C,
        buffer: HandleObject<'_>,
        offset: usize,
        len: i64,
    ) -> *mut JSObject {
        crate::v8_glue::new_typed_array_with_buffer(buffer.get(), offset, len, Type::Float16)
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_NewFloat32ArrayWithBuffer<C>(
        _cx: C,
        _buffer: HandleObject<'_>,
        _offset: usize,
        _len: i64,
    ) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn JS_NewFloat32ArrayWithBuffer<C>(
        _cx: C,
        buffer: HandleObject<'_>,
        offset: usize,
        len: i64,
    ) -> *mut JSObject {
        crate::v8_glue::new_typed_array_with_buffer(buffer.get(), offset, len, Type::Float32)
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_NewFloat64ArrayWithBuffer<C>(
        _cx: C,
        _buffer: HandleObject<'_>,
        _offset: usize,
        _len: i64,
    ) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn JS_NewFloat64ArrayWithBuffer<C>(
        _cx: C,
        buffer: HandleObject<'_>,
        offset: usize,
        len: i64,
    ) -> *mut JSObject {
        crate::v8_glue::new_typed_array_with_buffer(buffer.get(), offset, len, Type::Float64)
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_NewInt8ArrayWithBuffer<C>(
        _cx: C,
        _buffer: HandleObject<'_>,
        _offset: usize,
        _len: i64,
    ) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn JS_NewInt8ArrayWithBuffer<C>(
        _cx: C,
        buffer: HandleObject<'_>,
        offset: usize,
        len: i64,
    ) -> *mut JSObject {
        crate::v8_glue::new_typed_array_with_buffer(buffer.get(), offset, len, Type::Int8)
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_NewInt16ArrayWithBuffer<C>(
        _cx: C,
        _buffer: HandleObject<'_>,
        _offset: usize,
        _len: i64,
    ) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn JS_NewInt16ArrayWithBuffer<C>(
        _cx: C,
        buffer: HandleObject<'_>,
        offset: usize,
        len: i64,
    ) -> *mut JSObject {
        crate::v8_glue::new_typed_array_with_buffer(buffer.get(), offset, len, Type::Int16)
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_NewInt32ArrayWithBuffer<C>(
        _cx: C,
        _buffer: HandleObject<'_>,
        _offset: usize,
        _len: i64,
    ) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn JS_NewInt32ArrayWithBuffer<C>(
        _cx: C,
        buffer: HandleObject<'_>,
        offset: usize,
        len: i64,
    ) -> *mut JSObject {
        crate::v8_glue::new_typed_array_with_buffer(buffer.get(), offset, len, Type::Int32)
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_NewUint8ArrayWithBuffer<C>(
        _cx: C,
        _buffer: HandleObject<'_>,
        _offset: usize,
        _len: i64,
    ) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn JS_NewUint8ArrayWithBuffer<C>(
        _cx: C,
        buffer: HandleObject<'_>,
        offset: usize,
        len: i64,
    ) -> *mut JSObject {
        crate::v8_glue::new_typed_array_with_buffer(buffer.get(), offset, len, Type::Uint8)
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_NewUint8ClampedArrayWithBuffer<C>(
        _cx: C,
        _buffer: HandleObject<'_>,
        _offset: usize,
        _len: i64,
    ) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn JS_NewUint8ClampedArrayWithBuffer<C>(
        _cx: C,
        buffer: HandleObject<'_>,
        offset: usize,
        len: i64,
    ) -> *mut JSObject {
        crate::v8_glue::new_typed_array_with_buffer(buffer.get(), offset, len, Type::Uint8Clamped)
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_NewUint16ArrayWithBuffer<C>(
        _cx: C,
        _buffer: HandleObject<'_>,
        _offset: usize,
        _len: i64,
    ) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn JS_NewUint16ArrayWithBuffer<C>(
        _cx: C,
        buffer: HandleObject<'_>,
        offset: usize,
        len: i64,
    ) -> *mut JSObject {
        crate::v8_glue::new_typed_array_with_buffer(buffer.get(), offset, len, Type::Uint16)
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_NewUint32ArrayWithBuffer<C>(
        _cx: C,
        _buffer: HandleObject<'_>,
        _offset: usize,
        _len: i64,
    ) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn JS_NewUint32ArrayWithBuffer<C>(
        _cx: C,
        buffer: HandleObject<'_>,
        offset: usize,
        len: i64,
    ) -> *mut JSObject {
        crate::v8_glue::new_typed_array_with_buffer(buffer.get(), offset, len, Type::Uint32)
    }
    #[cfg(not(feature = "v8"))]
    pub fn NewArrayObject<C, A>(_cx: C, _args: A) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn NewArrayObject<C, A>(_cx: C, args: A) -> *mut JSObject
    where
        A: ToArrayObjectInit,
    {
        match args.to_array_values() {
            Some(values) => crate::v8_glue::new_array_object(values),
            None => ptr::null_mut(),
        }
    }
    #[cfg(not(feature = "v8"))]
    pub fn NewArrayObject1<C, A>(_cx: C, _args: A) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn NewArrayObject1<C, A>(_cx: C, args: A) -> *mut JSObject
    where
        A: ToArrayObjectInit,
    {
        NewArrayObject(_cx, args)
    }
    #[cfg(not(feature = "v8"))]
    pub fn SetFunctionNativeReserved<F, V>(_fun: F, _which: usize, _val: V) {}
    #[cfg(feature = "v8")]
    pub fn SetFunctionNativeReserved<F, V>(fun: F, which: usize, val: V)
    where
        F: ToFunctionObjectPtr,
        V: ToJsapiPropertyValue,
    {
        crate::v8_glue::set_function_native_reserved(
            fun.to_function_object_ptr(),
            which,
            val.to_jsapi_property_value(),
        )
    }
    #[cfg(not(feature = "v8"))]
    pub fn GetFunctionNativeReserved<F>(_fun: F, _which: usize) -> JSVal {
        JSVal::default()
    }
    #[cfg(feature = "v8")]
    pub fn GetFunctionNativeReserved<F>(fun: F, which: usize) -> JSVal
    where
        F: ToFunctionObjectPtr,
    {
        crate::v8_glue::get_function_native_reserved(fun.to_function_object_ptr(), which)
    }
    #[cfg(not(feature = "v8"))]
    pub fn SetModulePrivate<M, V>(_module: M, _value: V) {}
    #[cfg(feature = "v8")]
    pub fn SetModulePrivate<M, V>(_module: M, value: V)
    where
        M: crate::realm::IntoJSObject,
        V: IntoScriptPrivateValue,
    {
        crate::v8_glue::set_module_private(_module.into_js_object(), value.into_script_private_value());
    }
    #[cfg(not(feature = "v8"))]
    pub fn SetScriptPrivate<S, V>(_script: S, _value: V) {}
    #[cfg(feature = "v8")]
    pub fn SetScriptPrivate<S, V>(_script: S, value: V)
    where
        S: Into<*mut JSScript>,
        V: IntoScriptPrivateValue,
    {
        crate::v8_glue::set_script_private(_script.into(), value.into_script_private_value());
    }

    pub trait IntoScriptPrivateValue {
        fn into_script_private_value(self) -> JSVal;
    }

    impl IntoScriptPrivateValue for JSVal {
        fn into_script_private_value(self) -> JSVal {
            self
        }
    }

    impl IntoScriptPrivateValue for &JSVal {
        fn into_script_private_value(self) -> JSVal {
            *self
        }
    }

    impl IntoScriptPrivateValue for HandleValue<'_> {
        fn into_script_private_value(self) -> JSVal {
            self.get()
        }
    }

    impl IntoScriptPrivateValue for &HandleValue<'_> {
        fn into_script_private_value(self) -> JSVal {
            self.get()
        }
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_ForwardGetPropertyTo<C, O, R, V>(
        _cx: C,
        _obj: O,
        _id: impl Into<jsid>,
        _receiver: R,
        _vp: V,
    ) -> bool {
        false
    }
    #[cfg(feature = "v8")]
    pub fn JS_ForwardGetPropertyTo<C, O, R, V>(
        _cx: C,
        obj: O,
        id: impl Into<jsid>,
        receiver: R,
        vp: V,
    ) -> bool
    where
        O: Into<*mut JSObject>,
        R: ToJsapiPropertyValue,
        V: SetJsapiValOut,
    {
        match crate::bindings_bridge::get_property(
            obj.into(),
            id.into(),
            receiver.to_jsapi_property_value(),
        ) {
            Some(val) => {
                vp.set_jsapi_val_out(val);
                true
            },
            None => false,
        }
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_GetPropertyDescriptorById<C, O, D, Ign>(
        _cx: C,
        _obj: O,
        _id: impl Into<jsid>,
        _desc: D,
        _ignored: Ign,
        _found: *mut bool,
    ) -> bool
    where
        O: Into<*mut JSObject>,
        D: Into<*mut PropertyDescriptor>,
    {
        false
    }
    #[cfg(feature = "v8")]
    pub fn JS_GetPropertyDescriptorById<C, O, D, Ign>(
        _cx: C,
        obj: O,
        id: impl Into<jsid>,
        desc: D,
        _ignored: Ign,
        is_none: *mut bool,
    ) -> bool
    where
        O: Into<*mut JSObject>,
        D: Into<*mut PropertyDescriptor>,
    {
        crate::v8_glue::get_property_descriptor_by_jsid(obj.into(), id.into(), desc.into(), is_none)
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_HasPropertyById<C, O>(
        _cx: C,
        _obj: O,
        _id: impl Into<jsid>,
        _found: *mut bool,
    ) -> bool {
        false
    }
    #[cfg(feature = "v8")]
    pub fn JS_HasPropertyById<C, O>(_cx: C, obj: O, id: impl Into<jsid>, found: *mut bool) -> bool
    where
        O: Into<*mut JSObject>,
    {
        found.set_jsapi_bool_out(crate::v8_glue::has_property_by_jsid(obj.into(), id.into()));
        true
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_NewPlainObject<C: ?Sized>(_cx: &C) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn JS_NewPlainObject<C: ?Sized>(_cx: &C) -> *mut JSObject {
        crate::v8_glue::js_new_object()
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_SetReservedSlot<V>(_obj: *mut JSObject, _index: u32, _val: V) {}
    #[cfg(feature = "v8")]
    pub fn JS_SetReservedSlot<V>(_obj: *mut JSObject, _index: u32, _val: V)
    where
        V: crate::glue::ToSlotValue,
    {
        crate::v8_glue::set_reserved_slot(_obj, _index, _val.to_slot_value())
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_NewObject<C>(_cx: C, _clasp: *const JSClass) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn JS_NewObject<C>(_cx: C, clasp: *const JSClass) -> *mut JSObject {
        crate::v8_glue::js_new_object_with_class(clasp)
    }
    #[repr(u32)]
    #[derive(Debug, Copy, Clone, Hash, PartialEq, Eq)]
    pub enum SymbolCode {
        isConcatSpreadable = 0,
        iterator = 1,
        match_ = 2,
        replace = 3,
        search = 4,
        species = 5,
        hasInstance = 6,
        split = 7,
        toPrimitive = 8,
        toStringTag = 9,
        unscopables = 10,
        asyncIterator = 11,
        matchAll = 12,
        Limit = 13,
        WellKnownAPILimit = 2147483648,
        PrivateNameSymbol = 4294967293,
        InSymbolRegistry = 4294967294,
        UniqueSymbol = 4294967295,
    }

    pub fn AddAssociatedMemory(_obj: *mut JSObject, _sz: usize, _assoc: u32) {}
    pub unsafe extern "C" fn JS_GlobalObjectTraceHook(_trc: *mut JSTracer, _global: *mut JSObject) {
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_DeprecatedStringHasLatin1Chars(_s: *mut JSString) -> bool {
        false
    }
    #[cfg(feature = "v8")]
    pub fn JS_DeprecatedStringHasLatin1Chars(s: *mut JSString) -> bool {
        crate::v8_glue::has_latin1_chars(s)
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_GetTwoByteLatin1Chars(_s: *mut JSString) -> *const u8 {
        ptr::null()
    }
    #[cfg(feature = "v8")]
    pub fn JS_GetTwoByteLatin1Chars(s: *mut JSString) -> *const u8 {
        crate::v8_glue::latin1_chars_and_len(s, ptr::null_mut())
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_GetTwoByteStringChars(_s: *mut JSString) -> *const u16 {
        ptr::null()
    }
    #[cfg(feature = "v8")]
    pub fn JS_GetTwoByteStringChars(s: *mut JSString) -> *const u16 {
        crate::v8_glue::two_byte_chars_and_len(s, ptr::null_mut())
    }
    pub const JSCLASS_IS_PROXY: u32 = 1 << 3;
    pub const JSCLASS_USERBIT1: u32 = 1 << 14;

    pub fn AddRawValueRoot(
        _cx: *mut JSContext,
        _vp: *mut JSVal,
        _name: *const std::os::raw::c_char,
    ) -> bool {
        true
    }
    pub fn RemoveRawValueRoot(_cx: *mut JSContext, _vp: *mut JSVal) {}
    pub fn RemoveAssociatedMemory(_obj: *mut JSObject, _sz: usize, _assoc: u32) {}
    #[cfg(not(feature = "v8"))]
    pub fn IsWindowProxy(_obj: *mut JSObject) -> bool {
        false
    }
    #[cfg(feature = "v8")]
    pub fn IsWindowProxy(obj: *mut JSObject) -> bool {
        crate::v8_glue::is_window_proxy(obj)
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_GetLatin1StringCharsAndLength<C>(
        _cx: C,
        _nogc: *const std::ffi::c_void,
        _s: *mut JSString,
        _len: *mut usize,
    ) -> *const u8 {
        ptr::null()
    }
    #[cfg(feature = "v8")]
    pub fn JS_GetLatin1StringCharsAndLength<C>(
        _cx: C,
        _nogc: *const std::ffi::c_void,
        s: *mut JSString,
        len: *mut usize,
    ) -> *const u8 {
        crate::v8_glue::latin1_chars_and_len(s, len)
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_GetTwoByteStringCharsAndLength<C>(
        _cx: C,
        _nogc: *const std::ffi::c_void,
        _s: *mut JSString,
        _len: *mut usize,
    ) -> *const u16 {
        ptr::null()
    }
    #[cfg(feature = "v8")]
    pub fn JS_GetTwoByteStringCharsAndLength<C>(
        _cx: C,
        _nogc: *const std::ffi::c_void,
        s: *mut JSString,
        len: *mut usize,
    ) -> *const u16 {
        crate::v8_glue::two_byte_chars_and_len(s, len)
    }

    #[cfg(not(feature = "v8"))]
    pub fn JS_NewStringCopyN<C, S>(_cx: C, _s: S, _len: usize) -> *mut JSString {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn JS_NewStringCopyN<C, S: ToBytePtr>(_cx: C, s: S, len: usize) -> *mut JSString {
        crate::v8_glue::atomize_string_n(ptr::null_mut(), s.to_byte_ptr(), len)
    }
    pub fn CheckedUnwrapStatic(_obj: *mut JSObject) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(not(feature = "v8"))]
    pub fn GetNonCCWObjectGlobal(_obj: *mut JSObject) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn GetNonCCWObjectGlobal(obj: *mut JSObject) -> *mut JSObject {
        crate::v8_glue::get_non_ccw_object_global(obj)
    }
    #[cfg(not(feature = "v8"))]
    pub fn GetRealmGlobalOrNull<C: ?Sized>(_cx: &C) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn GetRealmGlobalOrNull<C: ?Sized>(_cx: &C) -> *mut JSObject {
        crate::v8_glue::current_global_object()
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_GetFunctionObject<F>(_fun: F) -> *mut JSObject {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn JS_GetFunctionObject<F>(fun: F) -> *mut JSObject
    where
        F: ToFunctionObjectPtr,
    {
        fun.to_function_object_ptr()
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_NewFunction<N>(
        _cx: *mut JSContext,
        _call: Option<NativeCallback>,
        _nargs: u32,
        _flags: u16,
        _name: N,
    ) -> *mut JSFunction {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn JS_NewFunction<N>(
        cx: *mut JSContext,
        call: Option<NativeCallback>,
        nargs: u32,
        flags: u16,
        name: N,
    ) -> *mut JSFunction
    where
        N: ToBytePtr,
    {
        let name = crate::v8_glue::property_name_from_raw(name.to_byte_ptr());
        crate::v8_glue::js_new_function(cx, call, nargs, flags as u32, name)
    }
    pub fn JS_SetTrustedPrincipals(_cx: *mut JSContext, _p: *mut std::ffi::c_void) -> bool {
        false
    }
    pub const JSFUN_CONSTRUCTOR: u16 = 0x01;
    #[repr(C)]
    pub struct ObjectOps {
        pub lookupProperty: Option<unsafe extern "C" fn()>,
        pub defineProperty: Option<unsafe extern "C" fn()>,
        pub hasProperty: Option<unsafe extern "C" fn()>,
        pub getProperty: Option<unsafe extern "C" fn()>,
        pub setProperty: Option<unsafe extern "C" fn()>,
        pub getOwnPropertyDescriptor: Option<unsafe extern "C" fn()>,
        pub deleteProperty: Option<unsafe extern "C" fn()>,
        pub getElements: Option<unsafe extern "C" fn()>,
        pub funToString:
            Option<unsafe extern "C" fn(*mut JSContext, HandleObject<'_>, bool) -> *mut JSString>,
    }
    pub static ProxyObjectOps: ObjectOps = ObjectOps {
        lookupProperty: None,
        defineProperty: None,
        hasProperty: None,
        getProperty: None,
        setProperty: None,
        getOwnPropertyDescriptor: None,
        deleteProperty: None,
        getElements: None,
        funToString: None,
    };
    pub const TrueHandleValue: *const JSVal = std::ptr::null();
    pub enum TraceKind {
        Object,
        String,
        Symbol,
        BigInt,
        Script,
        Shape,
        BaseShape,
        JitCode,
    }
    pub fn GCTraceKindToAscii(_kind: TraceKind) -> *const u8 {
        b"Object\0".as_ptr()
    }
    pub fn StringIsArrayIndex(_s: *mut JSString, _indexp: *mut u32) -> bool {
        false
    }
    pub type PropertyKey = jsid;
    #[cfg(not(feature = "v8"))]
    pub fn JS_IsExceptionPending(_cx: *mut JSContext) -> bool {
        false
    }
    #[cfg(feature = "v8")]
    pub fn JS_IsExceptionPending(_cx: *mut JSContext) -> bool {
        crate::v8_glue::is_exception_pending()
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_ClearPendingException(_cx: *mut JSContext) {}
    #[cfg(feature = "v8")]
    pub fn JS_ClearPendingException(_cx: *mut JSContext) {
        crate::v8_glue::clear_pending_exception();
    }
    pub fn JS_IsGlobalObject(_obj: *mut JSObject) -> bool {
        false
    }
    pub fn JS_MayResolveStandardClass<N, I, O>(_names: N, _id: I, _maybe_obj: O) -> bool {
        false
    }
    pub fn JS_NewEnumerateStandardClasses<C, O, P>(
        _cx: C,
        _obj: O,
        _props: P,
        _enum_op: bool,
    ) -> bool {
        false
    }
    pub fn JS_ResolveStandardClass<C, O, I, R>(_cx: C, _obj: O, _id: I, _resolved: R) -> bool {
        false
    }
    pub fn JS_DropPrincipals(_cx: *mut JSContext, _p: *mut std::ffi::c_void) {}
    pub fn JS_HoldPrincipals<P>(_p: P) {}
    #[cfg(not(feature = "v8"))]
    pub fn JS_DefinePropertyById<C, I, V, R>(
        _cx: C,
        _obj: *mut JSObject,
        _id: I,
        _val: V,
        _result: R,
    ) -> bool {
        false
    }
    #[cfg(feature = "v8")]
    pub fn JS_DefinePropertyById<C, I, V, R>(
        _cx: C,
        obj: *mut JSObject,
        id: I,
        val: V,
        result: R,
    ) -> bool
    where
        I: Into<jsid>,
        V: ToJsapiPropertyValue,
        R: SetObjectOpResultOut,
    {
        let ok =
            crate::v8_glue::define_property_by_jsid(obj, id.into(), val.to_jsapi_property_value());
        if ok {
            result.set_object_op_success();
        }
        ok
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_IdToValue(_cx: *mut JSContext, _id: jsid, _vp: *mut JSVal) -> bool {
        false
    }
    #[cfg(feature = "v8")]
    pub fn JS_IdToValue(_cx: *mut JSContext, id: jsid, vp: *mut JSVal) -> bool {
        crate::v8_glue::id_to_value(id, vp)
    }
    pub fn GetStaticPrototype(_obj: *mut JSObject) -> *mut JSObject {
        ptr::null_mut()
    }
    pub fn HideScriptedCaller(_cx: *mut JSContext) {}
    pub fn UnhideScriptedCaller(_cx: *mut JSContext) {}
    pub struct MemoryUse;
    impl MemoryUse {
        pub const DOMBinding: u32 = 0;
    }
    pub type JSAtom = *mut std::ffi::c_void;
    pub type JSAtomState = *mut std::ffi::c_void;

    pub trait ToLinearStringPtr {
        fn to_linear_string_ptr(self) -> *mut JSString;
    }

    impl ToLinearStringPtr for *mut JSString {
        fn to_linear_string_ptr(self) -> *mut JSString {
            self
        }
    }

    impl ToLinearStringPtr for *mut std::ffi::c_void {
        fn to_linear_string_ptr(self) -> *mut JSString {
            self as *mut JSString
        }
    }

    impl ToLinearStringPtr for *mut *mut std::ffi::c_void {
        fn to_linear_string_ptr(self) -> *mut JSString {
            self as *mut JSString
        }
    }

    pub fn AtomToLinearString<A: ToLinearStringPtr>(atom: A) -> *mut JSString {
        atom.to_linear_string_ptr()
    }
    #[cfg(not(feature = "v8"))]
    pub fn GetLinearStringCharAt(_s: *mut JSString, _index: usize) -> u16 {
        0
    }
    #[cfg(feature = "v8")]
    pub fn GetLinearStringCharAt(s: *mut JSString, index: usize) -> u16 {
        crate::v8_glue::linear_string_char_at(s, index)
    }
    #[cfg(not(feature = "v8"))]
    pub fn GetLinearStringLength(_s: *mut JSString) -> usize {
        0
    }
    #[cfg(feature = "v8")]
    pub fn GetLinearStringLength(s: *mut JSString) -> usize {
        crate::v8_glue::string_len(s)
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_AtomizeStringN<S>(_cx: *mut JSContext, _s: S, _len: usize) -> *mut JSString {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn JS_AtomizeStringN<S: ToBytePtr>(cx: *mut JSContext, s: S, len: usize) -> *mut JSString {
        crate::v8_glue::atomize_string_n(cx, s.to_byte_ptr(), len)
    }
    pub enum ExceptionStackBehavior {
        Capture,
        DoNotCapture,
    }
    #[cfg(not(feature = "v8"))]
    pub fn GetCurrentRealmOrNull(_cx: *mut JSContext) -> *mut std::ffi::c_void {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn GetCurrentRealmOrNull(_cx: *mut JSContext) -> *mut std::ffi::c_void {
        crate::v8_glue::current_global_object() as *mut std::ffi::c_void
    }
    #[cfg(not(feature = "v8"))]
    pub fn JS_ValueToSource(_cx: *mut JSContext, _val: JSVal) -> *mut JSString {
        ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub fn JS_ValueToSource(_cx: *mut JSContext, val: JSVal) -> *mut JSString {
        crate::v8_glue::value_to_source(val)
    }
    pub fn GetObjectProto<C, O>(_cx: C, _obj: O, _result: *mut *mut JSObject) -> bool {
        false
    }

    pub mod glue {
        pub use crate::rust::wrappers2::JS_GetOwnPropertyDescriptorById;
    }
}

// ── Rust wrappers ───────────────────────────────────────────────────────────
#[expect(non_snake_case, reason = "Wrapper names mirror JSAPI entry points")]
pub mod rust {
    use std::ptr;

    pub mod wrappers {
        use super::super::jsapi;
        use std::ptr;

        pub trait ToPropertyValue {
            fn to_property_value(self) -> jsapi::JSVal;
        }

        impl ToPropertyValue for jsapi::JSVal {
            fn to_property_value(self) -> jsapi::JSVal {
                self
            }
        }

        impl ToPropertyValue for &jsapi::JSVal {
            fn to_property_value(self) -> jsapi::JSVal {
                *self
            }
        }

        impl ToPropertyValue for jsapi::HandleValue<'_> {
            fn to_property_value(self) -> jsapi::JSVal {
                self.get()
            }
        }

        impl ToPropertyValue for *mut jsapi::JSObject {
            fn to_property_value(self) -> jsapi::JSVal {
                jsapi::JSVal::from_object(self)
            }
        }

        impl ToPropertyValue for jsapi::HandleObject<'_> {
            fn to_property_value(self) -> jsapi::JSVal {
                jsapi::JSVal::from_object(self.get())
            }
        }

        impl ToPropertyValue for *mut jsapi::JSString {
            fn to_property_value(self) -> jsapi::JSVal {
                jsapi::JSVal::from_string(self)
            }
        }

        impl ToPropertyValue for jsapi::Handle<'_, *mut jsapi::JSString> {
            fn to_property_value(self) -> jsapi::JSVal {
                jsapi::JSVal::from_string(self.get())
            }
        }

        impl ToPropertyValue for i32 {
            fn to_property_value(self) -> jsapi::JSVal {
                jsapi::JSVal::from_int32(self)
            }
        }

        impl ToPropertyValue for u32 {
            fn to_property_value(self) -> jsapi::JSVal {
                jsapi::JSVal::from_uint32(self)
            }
        }

        pub trait SetPropertyOut {
            fn set_property_out(self, val: jsapi::JSVal);
        }

        pub trait SetBoolOut {
            fn set_bool_out(self, val: bool);
        }

        impl SetBoolOut for *mut bool {
            fn set_bool_out(self, val: bool) {
                if !self.is_null() {
                    // SAFETY: non-null JSAPI out-param checked above.
                    unsafe { *self = val };
                }
            }
        }

        impl SetPropertyOut for *mut jsapi::JSVal {
            fn set_property_out(self, val: jsapi::JSVal) {
                if !self.is_null() {
                    // SAFETY: non-null JSAPI out-param checked above.
                    unsafe { *self = val };
                }
            }
        }

        impl SetPropertyOut for jsapi::MutableHandleValue<'_> {
            fn set_property_out(mut self, val: jsapi::JSVal) {
                self.set(val);
            }
        }

        pub unsafe fn JS_GetClass(_obj: *mut jsapi::JSObject) -> *const jsapi::JSClass {
            ptr::null()
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_GetReservedSlot<O>(_obj: O, _index: u32, _out: *mut jsapi::JSVal) {}
        #[cfg(feature = "v8")]
        pub unsafe fn JS_GetReservedSlot<O>(obj: O, index: u32, out: *mut jsapi::JSVal)
        where
            O: Into<*mut jsapi::JSObject>,
        {
            if out.is_null() {
                return;
            }
            // SAFETY: caller supplied non-null out pointer for JSAPI out-param.
            unsafe {
                *out = crate::v8_glue::get_reserved_slot(obj.into(), index);
            }
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_SetReservedSlot(
            _obj: impl Into<*mut jsapi::JSObject>,
            _index: u32,
            _val: jsapi::JSVal,
        ) {
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_SetReservedSlot(
            obj: impl Into<*mut jsapi::JSObject>,
            index: u32,
            val: jsapi::JSVal,
        ) {
            crate::v8_glue::set_reserved_slot(obj.into(), index, val)
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_GetPrivate(_obj: *mut jsapi::JSObject) -> *mut std::ffi::c_void {
            ptr::null_mut()
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_GetPrivate(obj: *mut jsapi::JSObject) -> *mut std::ffi::c_void {
            crate::v8_glue::get_private(obj)
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_SetPrivate(_obj: *mut jsapi::JSObject, _data: *mut std::ffi::c_void) {}
        #[cfg(feature = "v8")]
        pub unsafe fn JS_SetPrivate(obj: *mut jsapi::JSObject, data: *mut std::ffi::c_void) {
            crate::v8_glue::set_private(obj, data)
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_GetPrototype<C, O, R>(_cx: &C, _obj: O, _result: R) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_GetPrototype<C, O, R>(_cx: &C, obj: O, result: R) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            R: jsapi::SetJsapiObjectOut,
        {
            result.set_jsapi_object_out(crate::v8_glue::get_prototype(obj.into()));
            true
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_DefineProperty<C: ?Sized, O, N, V>(
            _cx: &C,
            _obj: O,
            _name: N,
            _val: V,
            _attrs: u32,
        ) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_DefineProperty<C: ?Sized, O, N, V>(
            _cx: &C,
            obj: O,
            name: N,
            val: V,
            attrs: u32,
        ) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            N: jsapi::ToBytePtr,
            V: ToPropertyValue,
        {
            JS_DefineProperty3(_cx, obj, name, val, attrs)
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_GetProperty<C, O, N, V>(_cx: &C, _obj: O, _name: N, _vp: V) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_GetProperty<C, O, N, V>(_cx: &C, obj: O, name: N, vp: V) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            N: jsapi::ToBytePtr,
            V: SetPropertyOut,
        {
            match crate::v8_glue::get_property_by_name(obj.into(), name.to_byte_ptr()) {
                Some(val) => {
                    vp.set_property_out(val);
                    true
                },
                None => false,
            }
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_SetProperty<C, O, N, V>(_cx: &C, _obj: O, _name: N, _vp: V) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_SetProperty<C, O, N, V>(_cx: &C, obj: O, name: N, vp: V) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            N: jsapi::ToBytePtr,
            V: ToPropertyValue,
        {
            crate::v8_glue::set_property_by_name(
                obj.into(),
                name.to_byte_ptr(),
                vp.to_property_value(),
            )
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_NewPlainObject(_cx: *mut jsapi::JSContext) -> *mut jsapi::JSObject {
            ptr::null_mut()
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_NewPlainObject(_cx: *mut jsapi::JSContext) -> *mut jsapi::JSObject {
            crate::v8_glue::js_new_object()
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_NewFunction<N>(
            _cx: *mut jsapi::JSContext,
            _call: Option<jsapi::NativeCallback>,
            _nargs: u32,
            _flags: u16,
            _name: N,
        ) -> *mut jsapi::JSFunction {
            ptr::null_mut()
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_NewFunction<N>(
            cx: *mut jsapi::JSContext,
            call: Option<jsapi::NativeCallback>,
            nargs: u32,
            flags: u16,
            name: N,
        ) -> *mut jsapi::JSFunction
        where
            N: jsapi::ToBytePtr,
        {
            let name = crate::v8_glue::property_name_from_raw(name.to_byte_ptr());
            crate::v8_glue::js_new_function(cx, call, nargs, flags as u32, name)
        }

        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_GetFunctionObject(_fun: *mut jsapi::JSFunction) -> *mut jsapi::JSObject {
            ptr::null_mut()
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_GetFunctionObject(fun: *mut jsapi::JSFunction) -> *mut jsapi::JSObject {
            crate::v8_glue::get_function_object(fun)
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_NewStringCopyN(
            _cx: *mut jsapi::JSContext,
            _s: *const u8,
            _len: usize,
        ) -> *mut jsapi::JSString {
            ptr::null_mut()
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_NewStringCopyN(
            cx: *mut jsapi::JSContext,
            s: *const u8,
            len: usize,
        ) -> *mut jsapi::JSString {
            crate::v8_glue::atomize_string_n(cx, s, len)
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_GetTwoByteStringCharsAndLength(
            _cx: *mut jsapi::JSContext,
            _s: *mut jsapi::JSString,
            _len: *mut usize,
        ) -> *const u16 {
            ptr::null()
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_GetTwoByteStringCharsAndLength(
            _cx: *mut jsapi::JSContext,
            s: *mut jsapi::JSString,
            len: *mut usize,
        ) -> *const u16 {
            crate::v8_glue::two_byte_chars_and_len(s, len)
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_AtomizeStringN<S>(
            _cx: *mut jsapi::JSContext,
            _s: S,
            _len: usize,
        ) -> *mut jsapi::JSString {
            ptr::null_mut()
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_AtomizeStringN<S: jsapi::ToBytePtr>(
            cx: *mut jsapi::JSContext,
            s: S,
            len: usize,
        ) -> *mut jsapi::JSString {
            crate::v8_glue::atomize_string_n(cx, s.to_byte_ptr(), len)
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn Call<C, T, F, A, R>(_cx: &C, _this: T, _fun: F, _args: A, _rval: R) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn Call<C, T, F, A, R>(
            _cx: &C,
            this: T,
            fun: F,
            args: A,
            rval: R,
        ) -> bool
        where
            T: std::ops::Deref<Target = jsapi::JSVal>,
            F: jsapi::ToFunctionObjectPtr,
            A: jsapi::ToCallArgs,
            R: Into<*mut jsapi::JSVal>,
        {
            crate::v8_glue::call_function(
                ptr::null_mut(),
                *this,
                jsapi::JSVal::from_object(fun.to_function_object_ptr()),
                args.to_call_args(),
                rval.into(),
            )
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn AppendToIdVector<V, I>(_v: V, _id: I) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn AppendToIdVector<V, I>(v: V, id: I) -> bool
        where
            V: Into<jsapi::MutableHandleIdVector>,
            I: Into<jsapi::jsid>,
        {
            crate::v8_glue::append_to_id_vector(v.into(), id.into())
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn GetPropertyKeys<C, O, I>(_cx: &C, _obj: O, _flags: u32, _ids: I) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn GetPropertyKeys<C, O, I>(_cx: &C, obj: O, _flags: u32, ids: I) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            I: Into<jsapi::MutableHandleIdVector>,
        {
            crate::v8_glue::get_property_keys(obj.into(), ids.into())
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_CopyOwnPropertiesAndPrivateFields<C: ?Sized, T, O>(
            _cx: &C,
            _target: T,
            _obj: O,
        ) -> bool {
            true
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_CopyOwnPropertiesAndPrivateFields<C: ?Sized, T, O>(
            _cx: &C,
            target: T,
            obj: O,
        ) -> bool
        where
            T: Into<*mut jsapi::JSObject>,
            O: Into<*mut jsapi::JSObject>,
        {
            crate::bindings_bridge::copy_own_properties(target.into(), obj.into())
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_DefinePropertyById2<C: ?Sized, O, I, V, A>(
            _cx: &C,
            _obj: O,
            _id: I,
            _val: V,
            _attrs: A,
        ) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_DefinePropertyById2<C: ?Sized, O, I, V, A>(
            _cx: &C,
            obj: O,
            id: I,
            val: V,
            _attrs: A,
        ) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            I: Into<jsapi::jsid>,
            V: ToPropertyValue,
        {
            crate::v8_glue::define_property_by_jsid(obj.into(), id.into(), val.to_property_value())
        }
        pub unsafe fn JS_InitializePropertiesFromCompatibleNativeObject<C: ?Sized, D, S>(
            _cx: &C,
            dst: D,
            src: S,
        ) -> bool
        where
            D: Into<*mut jsapi::JSObject>,
            S: Into<*mut jsapi::JSObject>,
        {
            crate::bindings_bridge::install_unforgeables(dst.into(), src.into())
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_NewObjectWithGivenProto<C: ?Sized, P>(
            _cx: &C,
            _clasp: *const jsapi::JSClass,
            _proto: P,
        ) -> *mut jsapi::JSObject {
            ptr::null_mut()
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_NewObjectWithGivenProto<C: ?Sized, P>(
            _cx: &C,
            clasp: *const jsapi::JSClass,
            proto: P,
        ) -> *mut jsapi::JSObject
        where
            P: Into<*mut jsapi::JSObject>,
        {
            crate::v8_glue::js_new_object_with_proto(clasp, proto.into())
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_NewObjectWithoutMetadata<C: ?Sized, P>(
            _cx: &C,
            _clasp: *const jsapi::JSClass,
            _proto: P,
        ) -> *mut jsapi::JSObject {
            ptr::null_mut()
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_NewObjectWithoutMetadata<C: ?Sized, P>(
            _cx: &C,
            clasp: *const jsapi::JSClass,
            proto: P,
        ) -> *mut jsapi::JSObject
        where
            P: Into<*mut jsapi::JSObject>,
        {
            crate::v8_glue::js_new_object_with_proto(clasp, proto.into())
        }
        pub unsafe fn JS_SetImmutablePrototype<C: ?Sized, O>(
            _cx: &C,
            _obj: O,
            succeeded: *mut bool,
        ) -> bool {
            if !succeeded.is_null() {
                unsafe { *succeeded = true; }
            }
            true
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_SetPrototype<C, O, P>(_cx: &C, _obj: O, _proto: P) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_SetPrototype<C, O, P>(_cx: &C, obj: O, proto: P) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            P: Into<*mut jsapi::JSObject>,
        {
            !crate::v8_glue::set_prototype(obj.into(), proto.into()).is_null()
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_WrapObject<C, O>(_cx: &C, _obj: O) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_WrapObject<C, O>(_cx: &C, _obj: O) -> bool {
            let _ = _obj;
            true
        }
        pub trait ToJsContextPtr {
            fn to_js_context_ptr(&self) -> *mut jsapi::JSContext;
        }
        impl ToJsContextPtr for *mut jsapi::JSContext {
            fn to_js_context_ptr(&self) -> *mut jsapi::JSContext {
                *self
            }
        }
        impl ToJsContextPtr for crate::context::JSContext {
            fn to_js_context_ptr(&self) -> *mut jsapi::JSContext {
                unsafe { self.raw_cx_no_gc() }
            }
        }
        pub unsafe fn NewProxyObject<C: ?Sized, Pr, P>(
            cx: &C,
            handler: *const std::ffi::c_void,
            _priv: Pr,
            proto: P,
            _options: *const std::ffi::c_void,
            flag: bool,
        ) -> *mut jsapi::JSObject
        where
            C: ToJsContextPtr,
            P: Into<*mut jsapi::JSObject>,
        {
            crate::v8_glue::new_proxy_object(cx.to_js_context_ptr(), handler, proto.into(), flag)
        }
        pub fn RUST_INTERNED_STRING_TO_JSID<C, S, O>(_cx: &C, _s: S, _out: O) -> jsapi::jsid {
            jsapi::jsid(0)
        }
        #[cfg(not(feature = "v8"))]
        pub fn RUST_SYMBOL_TO_JSID(
            _sym: jsapi::JSVal,
            _out: jsapi::MutableHandleId<'_>,
        ) -> jsapi::jsid {
            jsapi::jsid(0)
        }
        #[cfg(feature = "v8")]
        pub fn RUST_SYMBOL_TO_JSID(
            _sym: jsapi::JSVal,
            mut out: jsapi::MutableHandleId<'_>,
        ) -> jsapi::jsid {
            let name = b"@@unscopables";
            let string = crate::v8_glue::atomize_string_n(
                std::ptr::null_mut(),
                name.as_ptr(),
                name.len(),
            );
            let id = jsapi::jsid::from_string(string);
            out.set(id);
            id
        }
        pub fn int_to_jsid(i: i32, mut out: jsapi::MutableHandleId<'_>) -> jsapi::jsid {
            let id = jsapi::jsid::from_int(i);
            out.set(id);
            id
        }

        pub type Handle<'a, T> = jsapi::Handle<'a, T>;
        pub type HandleObject<'a> = jsapi::Handle<'a, *mut jsapi::JSObject>;
        pub type HandleValue<'a> = jsapi::Handle<'a, jsapi::JSVal>;
        pub type MutableHandle<'a, T> = jsapi::MutableHandle<'a, T>;
        pub type MutableHandleObject<'a> = jsapi::MutableHandle<'a, *mut jsapi::JSObject>;

        pub trait IntoHandle {
            type Target;
            fn into_handle(self) -> Self::Target;
        }
        impl<T> IntoHandle for *const T {
            type Target = *const T;
            fn into_handle(self) -> *const T {
                self
            }
        }

        #[cfg(not(feature = "v8"))]
        pub fn IsArrayObject<C, V>(_cx: &C, _val: V, _out: *mut bool) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub fn IsArrayObject<C, V>(_cx: &C, val: V, out: *mut bool) -> bool
        where
            V: Into<jsapi::JSVal>,
        {
            if !out.is_null() {
                // SAFETY: non-null JSAPI out-param checked above.
                unsafe {
                    *out = super::is_array_object(val.into().to_object());
                }
            }
            true
        }
        pub fn JS_DefineProperty3<C: ?Sized, O, N, V>(
            _cx: &C,
            obj: O,
            name: N,
            val: V,
            attrs: u32,
        ) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            N: jsapi::ToBytePtr,
            V: ToPropertyValue,
        {
            crate::v8_glue::define_property_by_name(
                obj.into(),
                name.to_byte_ptr(),
                val.to_property_value(),
                attrs,
            )
        }
        pub use self::JS_DefineProperty3 as JS_DefineProperty4;
        pub use self::JS_DefineProperty3 as JS_DefineProperty5;
        #[cfg(not(feature = "v8"))]
        pub fn JS_DefinePropertyById5<C: ?Sized, O, I, V>(
            _cx: &C,
            _obj: O,
            _id: I,
            _val: V,
            _attrs: u32,
        ) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub fn JS_DefinePropertyById5<C: ?Sized, O, I, V>(
            _cx: &C,
            obj: O,
            id: I,
            val: V,
            _attrs: u32,
        ) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            I: Into<jsapi::jsid>,
            V: ToPropertyValue,
        {
            crate::v8_glue::define_property_by_jsid(obj.into(), id.into(), val.to_property_value())
        }
        #[cfg(not(feature = "v8"))]
        pub fn JS_FireOnNewGlobalObject<O>(_cx: *mut jsapi::JSContext, _obj: O) {}
        #[cfg(feature = "v8")]
        pub fn JS_FireOnNewGlobalObject<O>(_cx: *mut jsapi::JSContext, obj: O)
        where
            O: crate::realms::IntoJSObject,
        {
            crate::v8_glue::fire_on_new_global_object(obj.into_js_object())
        }
        #[cfg(not(feature = "v8"))]
        pub fn JS_AlreadyHasOwnPropertyById<C: ?Sized, O, I>(
            _cx: &C,
            _obj: O,
            _id: I,
            _found: *mut bool,
        ) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub fn JS_AlreadyHasOwnPropertyById<C: ?Sized, O, I>(
            _cx: &C,
            obj: O,
            id: I,
            found: *mut bool,
        ) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            I: Into<jsapi::jsid>,
        {
            found.set_bool_out(crate::v8_glue::has_property_by_jsid(obj.into(), id.into()));
            true
        }
        pub fn SetDataPropertyDescriptor(
            mut desc: MutableHandle<'_, jsapi::PropertyDescriptor>,
            value: HandleValue<'_>,
            attrs: u32,
        ) {
            desc.set_data_descriptor(std::ptr::null_mut(), value.get(), attrs);
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_GetPropertyById<C, O, I, V>(_cx: &C, _obj: O, _id: I, _vp: V) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_GetPropertyById<C, O, I, V>(_cx: &C, obj: O, id: I, vp: V) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            I: Into<jsapi::jsid>,
            V: SetPropertyOut,
        {
            let obj = obj.into();
            let value = crate::bindings_bridge::get_property(
                obj,
                id.into(),
                jsapi::JSVal::from_object(obj),
            )
            .unwrap_or_else(jsapi::JSVal::undefined);
            vp.set_property_out(value);
            true
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_HasProperty<C: ?Sized, O, N>(
            _cx: &C,
            _obj: O,
            _name: N,
            _found: *mut bool,
        ) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_HasProperty<C: ?Sized, O, N>(
            _cx: &C,
            obj: O,
            name: N,
            found: *mut bool,
        ) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            N: jsapi::ToBytePtr,
        {
            let name_str = unsafe { std::ffi::CStr::from_ptr(name.to_byte_ptr() as *const std::os::raw::c_char) }
                .to_string_lossy();
            let result = crate::v8_glue::has_property_by_name(obj.into(), &name_str);
            if !found.is_null() {
                unsafe { *found = result; }
            }
            true
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_HasPropertyById<C: ?Sized, O, I>(
            _cx: &C,
            _obj: O,
            _id: I,
            _found: *mut bool,
        ) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_HasPropertyById<C, O, I>(_cx: &C, obj: O, id: I, found: *mut bool) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            I: Into<jsapi::jsid>,
        {
            found.set_bool_out(crate::v8_glue::has_property_by_jsid(obj.into(), id.into()));
            true
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_HasOwnProperty<C: ?Sized, O, N>(
            _cx: &C,
            _obj: O,
            _name: N,
            _found: *mut bool,
        ) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_HasOwnProperty<C: ?Sized, O, N>(
            _cx: &C,
            obj: O,
            name: N,
            found: *mut bool,
        ) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            N: jsapi::ToBytePtr,
        {
            let name_str = unsafe { std::ffi::CStr::from_ptr(name.to_byte_ptr() as *const std::os::raw::c_char) }
                .to_string_lossy();
            let Some(result) = crate::v8_glue::has_own_property_by_name(obj.into(), &name_str) else {
                return false;
            };
            if !found.is_null() {
                unsafe { *found = result; }
            }
            true
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_ForwardGetPropertyTo<C: ?Sized, O, I, R, V>(
            _cx: &C,
            _obj: O,
            _id: I,
            _receiver: R,
            _vp: V,
        ) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_ForwardGetPropertyTo<C: ?Sized, O, I, R, V>(
            _cx: &C,
            obj: O,
            id: I,
            receiver: R,
            vp: V,
        ) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            I: Into<jsapi::jsid>,
            R: crate::jsapi::ToJsapiPropertyValue,
            V: SetPropertyOut,
        {
            match crate::bindings_bridge::get_property(
                obj.into(),
                id.into(),
                receiver.to_jsapi_property_value(),
            ) {
                Some(val) => {
                    vp.set_property_out(val);
                    true
                },
                None => false,
            }
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_DeletePropertyById<C: ?Sized, O, I, R>(
            _cx: &C,
            _obj: O,
            _id: I,
            _result: R,
        ) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_DeletePropertyById<C: ?Sized, O, I, R>(
            _cx: &C,
            obj: O,
            id: I,
            _result: R,
        ) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            I: Into<jsapi::jsid>,
        {
            let id = id.into();
            if id.is_string() {
                let name = crate::v8_glue::string_text(id.to_string());
                if let Some(name) = name {
                    crate::v8_glue::delete_property_ignoring_result(
                        std::ptr::null_mut(),
                        obj.into(),
                        name.as_ptr(),
                    );
                }
            }
            true
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_GetPendingException<C, V>(_cx: &C, _vp: V) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_GetPendingException<C, V>(_cx: &C, vp: V) -> bool
        where
            V: SetPropertyOut,
        {
            if let Some(val) = crate::v8_glue::get_pending_exception() {
                vp.set_property_out(val);
                true
            } else {
                false
            }
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_SetPendingException<C, V, B>(_cx: &C, _val: V, _behavior: B) {}
        #[cfg(feature = "v8")]
        pub unsafe fn JS_SetPendingException<C, V, B>(_cx: &C, val: V, _behavior: B)
        where
            V: Into<jsapi::JSVal>,
        {
            crate::v8_glue::set_pending_exception(val.into());
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_IdToValue<C, I, V>(_cx: &C, _id: I, _vp: V) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_IdToValue<C, I, V>(_cx: &C, id: I, vp: V) -> bool
        where
            I: Into<jsapi::jsid>,
            V: jsapi::SetJsapiValOut,
        {
            crate::v8_glue::id_to_value(id.into(), vp)
        }
        #[cfg(not(feature = "v8"))]
        pub fn ToJSON<C: ?Sized, V>(
            _cx: &C,
            _val: V,
        ) -> Result<Option<std::string::String>, ()> {
            Err(())
        }
        pub unsafe fn JS_GetOwnPropertyDescriptorById<C: ?Sized, O, I, D>(
            _cx: &C,
            _obj: O,
            _id: I,
            _desc: D,
            _found: *mut bool,
        ) -> bool {
            false
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn Construct1<C, F, A, R>(_cx: &C, _fun: F, _args: A, _rval: R) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn Construct1<C, F, A, R>(_cx: &C, fun: F, args: A, rval: R) -> bool
        where
            F: jsapi::ToFunctionObjectPtr,
            A: jsapi::ToCallArgs,
            R: jsapi::SetJsapiObjectOut,
        {
            let constructor = fun.to_function_object_ptr();
            // SAFETY: the caller keeps all argument values alive until construction returns.
            let Some(obj) = (unsafe { crate::v8_glue::construct(constructor, args.to_call_args()) }) else {
                return false;
            };
            rval.set_jsapi_object_out(obj);
            true
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn DetachArrayBuffer<C, O>(_cx: &C, _obj: O) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn DetachArrayBuffer<C, O>(_cx: &C, obj: O) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
        {
            crate::v8_glue::detach_array_buffer(obj.into())
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn GetArrayLength<C, O>(_cx: &C, _obj: O, _len: *mut u32) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn GetArrayLength<C, O>(_cx: &C, obj: O, len: *mut u32) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
        {
            if !len.is_null() {
                // SAFETY: non-null JSAPI out-param checked above.
                unsafe { *len = crate::v8_glue::array_length(obj.into()) };
            }
            true
        }
        pub unsafe fn GetBuiltinClass<C, O>(_cx: &C, obj: O, class: *mut jsapi::ESClass) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
        {
            if !class.is_null() {
                let obj = obj.into();
                // SAFETY: non-null JSAPI out-param checked above.
                unsafe {
                    *class = if crate::v8_glue::is_array_object(obj) {
                        jsapi::ESClass::Array
                    } else {
                        jsapi::ESClass::Object
                    };
                }
            }
            true
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn IsPromiseObject<O>(_obj: O) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn IsPromiseObject<O>(obj: O) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
        {
            crate::v8_glue::promises::is_promise(obj.into())
        }
        pub unsafe fn JS_CallFunctionName<C: ?Sized, O, N, A, R>(
            _cx: &C,
            _obj: O,
            _name: N,
            _args: A,
            _rval: R,
        ) -> bool {
            false
        }
        pub unsafe fn JS_ErrorFromException<C, V>(_cx: &C, _value: V) -> *mut jsapi::JSErrorReport {
            // No structured error reports in V8 glue path yet.
            ptr::null_mut()
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_GetPromiseResult<O, R>(_obj: O, rval: R)
        where
            O: Into<*mut jsapi::JSObject>,
            R: jsapi::SetJsapiValOut,
        {
            rval.set_jsapi_val_out(crate::v8_glue::promises::result(_obj.into()));
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_Stringify<
            C: ?Sized,
            V,
            R,
            S,
            W,
            D,
        >(
            _cx: &C,
            _value: V,
            _replacer: R,
            _space: S,
            _writer: W,
            _data: D,
        ) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_Stringify<
            C: ?Sized,
            V,
            R,
            S,
            W,
            D,
        >(
            _cx: &C,
            _value: V,
            _replacer: R,
            _space: S,
            _writer: W,
            _data: D,
        ) -> bool {
            false
        }
        pub enum JsonText<'a> {
            Latin1(&'a [u8]),
            Utf16(&'a [u16]),
        }
        #[cfg(not(feature = "v8"))]
        pub fn JS_ParseJSON<C: ?Sized>(
            _cx: &C,
            _text: JsonText<'_>,
            _out: jsapi::MutableHandleValue<'_>,
        ) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub use crate::v8_glue::json::{parse as JS_ParseJSON, to_json as ToJSON};
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_TransplantObject<C: ?Sized, O, T>(
            _cx: &C,
            _orig: O,
            _target: T,
        ) -> *mut jsapi::JSObject {
            ptr::null_mut()
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_TransplantObject<C: ?Sized, O, T>(
            _cx: &C,
            _orig: O,
            target: T,
        ) -> *mut jsapi::JSObject
        where
            T: Into<*mut jsapi::JSObject>,
        {
            target.into()
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_TypeOfValue<C, V>(_cx: &C, value: V) -> jsapi::JSType
        where
            V: Into<jsapi::JSVal>,
        {
            #[cfg(feature = "v8")]
            {
                return crate::v8_glue::js_type_of_value(value.into());
            }
            #[cfg(not(feature = "v8"))]
            {
                let _ = value;
                jsapi::JSType::JSTYPE_OBJECT
            }
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_ValueToSource<C, V>(_cx: &C, _value: V) -> *mut jsapi::JSString {
            ptr::null_mut()
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_ValueToSource<C, V>(_cx: &C, value: V) -> *mut jsapi::JSString
        where
            V: Into<jsapi::JSVal>,
        {
            crate::v8_glue::value_to_source(value.into())
        }
        pub unsafe fn NewWindowProxy<C: ?Sized, H, P>(
            cx: &C,
            window: H,
            handler: P,
        ) -> *mut jsapi::JSObject
        where
            C: ToJsContextPtr,
            H: Into<*mut jsapi::JSObject>,
            P: crate::glue::ToWrapperProxyHandlerPtr,
        {
            let window = window.into();
            let proxy = crate::v8_glue::new_proxy_object(
                cx.to_js_context_ptr(),
                handler.to_wrapper_proxy_handler_ptr(),
                window,
                false,
            );
            // The window is the proxy's private value, which its traps read.
            crate::v8_glue::set_proxy_private(proxy, crate::jsval::ObjectValue(window));
            proxy
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn SameValue<C, A, B>(_cx: &C, _a: A, _b: B, _same: *mut bool) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn SameValue<C, A, B>(_cx: &C, a: A, b: B, same: *mut bool) -> bool
        where
            A: Into<jsapi::JSVal>,
            B: Into<jsapi::JSVal>,
        {
            let Some(result) = crate::v8_glue::same_value(a.into(), b.into()) else {
                return false;
            };
            jsapi::SetJsapiBoolOut::set_jsapi_bool_out(same, result);
            true
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn SetWindowProxy<C, O, W>(_cx: &C, _obj: O, _window_proxy: W) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn SetWindowProxy<C, O, W>(_cx: &C, obj: O, window_proxy: W) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            W: Into<*mut jsapi::JSObject>,
        {
            crate::v8_glue::set_window_proxy(obj.into(), window_proxy.into())
        }
    }

    #[derive(Default)]
    pub struct Runtime {
        interrupt: ThreadSafeJSContext,
    }
    impl Runtime {
        pub fn new(_engine: JSEngineHandle) -> Self {
            Self::default()
        }
        pub unsafe fn create_with_parent(_parent: ParentRuntime) -> Self {
            Self::default()
        }
        pub fn prepare_for_new_child(&self) -> ParentRuntime {
            ParentRuntime
        }
        pub fn get() -> Option<std::ptr::NonNull<super::jsapi::JSContext>> {
            Some(std::ptr::NonNull::dangling())
        }
        pub fn cx(&self) -> crate::context::JSContext {
            unsafe { crate::context::JSContext::from_ptr(std::ptr::NonNull::dangling()) }
        }
        pub fn cx_no_gc(&self) -> crate::context::JSContext {
            unsafe { crate::context::JSContext::from_ptr(std::ptr::NonNull::dangling()) }
        }
        pub fn rt(&self) -> *mut super::jsapi::JSRuntime {
            ptr::null_mut()
        }
        pub fn thread_safe_js_context(&self) -> ThreadSafeJSContext {
            self.interrupt.clone()
        }
    }

    pub mod conversions {
        use super::super::conversions::ConversionResult;
        use super::super::jsapi;

        pub trait ToJSValConvertible {
            unsafe fn to_jsval(
                &self,
                _cx: *mut jsapi::JSContext,
                _rval: super::MutableHandleValue,
            ) {
            }

            fn safe_to_jsval(
                &self,
                cx: &mut crate::context::JSContext,
                rval: super::MutableHandleValue<'_>,
            ) {
                unsafe {
                    self.to_jsval(cx.raw_cx(), rval);
                }
            }
        }
        #[cfg(feature = "v8")]
        pub type NestedSequence<T, C> = unsafe fn(
            *mut jsapi::JSContext,
            crate::v8::Global<crate::v8::Object>,
            C,
        ) -> Result<ConversionResult<T>, ()>;

        pub trait FromJSValConvertible: Sized {
            type Config;
            /// Only nested sequences consume the iterable without exposing a JSVal handle.
            #[cfg(feature = "v8")]
            const FROM_SEQUENCE_ITERABLE: Option<NestedSequence<Self, Self::Config>> = None;
            /// Opt in when strings and object ToString results need no configuration.
            #[cfg(feature = "v8")]
            const FROM_SEQUENCE_STRING: Option<fn(crate::v8_glue::CallbackString) -> Self> = None;
            /// ByteString consumes the Latin-1 code units of the coerced value.
            #[cfg(feature = "v8")]
            const FROM_SEQUENCE_BYTES: Option<fn(Vec<u8>) -> Self> = None;
            /// Opt in only when ToNumber completes element conversion without validation.
            #[cfg(feature = "v8")]
            const FROM_SEQUENCE_NUMBER: Option<fn(f64) -> Self> = None;

            unsafe fn from_jsval(
                _cx: *mut jsapi::JSContext,
                _val: super::HandleValue,
                _option: Self::Config,
            ) -> Result<ConversionResult<Self>, ()>;
            fn safe_from_jsval(
                cx: &mut crate::context::JSContext,
                val: super::HandleValue,
                option: Self::Config,
            ) -> Result<ConversionResult<Self>, ()> {
                unsafe { Self::from_jsval(cx.raw_cx(), val, option) }
            }
        }
    }

    pub type Handle<'a, T> = super::jsapi::Handle<'a, T>;
    pub type HandleObject<'a> = super::jsapi::Handle<'a, *mut super::jsapi::JSObject>;
    pub type HandleValue<'a> = super::jsapi::Handle<'a, super::jsapi::JSVal>;
    pub type MutableHandle<'a, T> = super::jsapi::MutableHandle<'a, T>;
    pub type MutableHandleObject<'a> = super::jsapi::MutableHandle<'a, *mut super::jsapi::JSObject>;
    pub type MutableHandleValue<'a> = super::jsapi::MutableHandle<'a, super::jsapi::JSVal>;
    pub struct IdVector(Vec<super::jsapi::jsid>);
    impl IdVector {
        pub unsafe fn new<C: ?Sized>(_cx: &C) -> Self {
            Self(Vec::new())
        }
        pub fn handle_mut(&mut self) -> super::jsapi::MutableHandleIdVector {
            &mut self.0
        }
    }
    impl std::ops::Deref for IdVector {
        type Target = Vec<super::jsapi::jsid>;
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    pub type HandleId<'a> = super::jsapi::Handle<'a, super::jsapi::jsid>;
    pub fn is_dom_class(clasp: *const super::jsapi::JSClass) -> bool {
        !clasp.is_null()
            && unsafe { (*clasp).flags & super::jsapi::JSCLASS_IS_DOMJSCLASS != 0 }
    }
    pub fn is_dom_object(obj: *mut super::jsapi::JSObject) -> bool {
        is_dom_class(get_object_class(obj))
    }
    pub fn maybe_wrap_value<C, V>(_cx: &C, _vp: V) -> bool {
        false
    }
    pub fn maybe_wrap_object<C, O>(_cx: &C, _obj: O) -> bool {
        false
    }
    #[cfg(not(feature = "v8"))]
    pub fn define_methods<C: ?Sized, O>(
        _cx: &C,
        _obj: O,
        _methods: &[super::jsapi::JSFunctionSpec],
    ) -> Result<(), ()> {
        Ok(())
    }
    #[cfg(feature = "v8")]
    pub fn define_methods<C: ?Sized, O>(
        _cx: &C,
        obj: O,
        methods: &[super::jsapi::JSFunctionSpec],
    ) -> Result<(), ()>
    where
        O: Into<*mut super::jsapi::JSObject> + Copy,
    {
        crate::bindings_bridge::define_methods(obj.into(), methods)
    }
    #[cfg(not(feature = "v8"))]
    pub fn define_properties<C: ?Sized, O>(
        _cx: &C,
        _obj: O,
        _props: &[super::jsapi::JSPropertySpec],
    ) -> Result<(), ()> {
        Ok(())
    }
    #[cfg(feature = "v8")]
    pub fn define_properties<C: ?Sized, O>(
        _cx: &C,
        obj: O,
        props: &[super::jsapi::JSPropertySpec],
    ) -> Result<(), ()>
    where
        O: Into<*mut super::jsapi::JSObject> + Copy,
    {
        crate::bindings_bridge::define_properties(obj.into(), props)
    }

    pub unsafe trait CustomTrace {
        fn trace(&self, _trc: *mut super::jsapi::JSTracer) {}
    }
    unsafe impl<T: super::gc::Traceable> CustomTrace for T {
        fn trace(&self, trc: *mut super::jsapi::JSTracer) {
            unsafe {
                super::gc::Traceable::trace(self, trc);
            }
        }
    }

    pub fn typedarray_err_dummy() -> &'static mut () {
        static INIT: std::sync::Once = std::sync::Once::new();
        static mut PTR: *mut () = std::ptr::null_mut();
        INIT.call_once(|| {
            // SAFETY: runs exactly once during initialization.
            unsafe {
                PTR = Box::into_raw(Box::new(()));
            }
        });
        // SAFETY: initialized exactly once above; only used as an error sentinel.
        unsafe { &mut *PTR }
    }

    pub struct CustomAutoRooter<T> {
        data: T,
    }
    impl<T: CustomTrace> CustomAutoRooter<T> {
        pub fn new(data: T) -> Self {
            Self { data }
        }
        pub fn root<'a, C: ?Sized>(&'a mut self, cx: &C) -> CustomAutoRooterGuard<'a, T> {
            CustomAutoRooterGuard::new(cx, self)
        }
    }

    pub struct CustomAutoRooterGuard<'a, T: 'a + CustomTrace = ()> {
        rooter: Option<&'a mut CustomAutoRooter<T>>,
        owned: Option<T>,
    }
    impl<'a, T: CustomTrace> CustomAutoRooterGuard<'a, T> {
        pub fn new<C>(_cx: C, rooter: &'a mut CustomAutoRooter<T>) -> Self {
            Self {
                rooter: Some(rooter),
                owned: None,
            }
        }
        pub fn from_value(value: T) -> CustomAutoRooterGuard<'static, T> {
            CustomAutoRooterGuard {
                rooter: None,
                owned: Some(value),
            }
        }
        pub fn is_shared(&self) -> bool {
            false
        }
    }
    impl<'a, T> CustomAutoRooterGuard<'a, T>
    where
        T: super::typedarray::TypedArrayElement + CustomTrace,
    {
        pub fn underlying_object(&self) -> super::jsapi::Heap<*mut super::jsapi::JSObject> {
            super::jsapi::Heap::new(ptr::null_mut())
        }
        pub fn to_vec(&self) -> Vec<T::Element> {
            Vec::new()
        }
        pub fn as_slice(&self) -> &[T::Element] {
            &[]
        }
    }
    impl<'a, T> CustomAutoRooterGuard<'a, super::typedarray::TypedArray<T, *mut super::jsapi::JSObject>>
    where
        T: super::typedarray::TypedArrayElement + CustomTrace,
    {
        pub fn underlying_object(&self) -> &*mut super::jsapi::JSObject {
            std::ops::Deref::deref(self).object_ref()
        }
        pub fn to_vec(&self) -> Vec<T::Element> {
            std::ops::Deref::deref(self).to_vec()
        }
        pub fn as_slice(&self) -> &[T::Element] {
            std::ops::Deref::deref(self).as_slice()
        }
        pub fn as_mut_slice(&mut self) -> &mut [T::Element] {
            std::ops::DerefMut::deref_mut(self).as_mut_slice()
        }
    }
    impl<T: CustomTrace> From<T> for CustomAutoRooterGuard<'static, T> {
        fn from(value: T) -> Self {
            Self::from_value(value)
        }
    }
    impl<'a, T: CustomTrace> std::ops::Deref for CustomAutoRooterGuard<'a, T> {
        type Target = T;
        fn deref(&self) -> &T {
            match (&self.rooter, &self.owned) {
                (Some(rooter), None) => &rooter.data,
                (None, Some(value)) => value,
                _ => unreachable!("CustomAutoRooterGuard must be rooted or owned"),
            }
        }
    }
    impl<'a, T: CustomTrace> std::ops::DerefMut for CustomAutoRooterGuard<'a, T> {
        fn deref_mut(&mut self) -> &mut T {
            match (&mut self.rooter, &mut self.owned) {
                (Some(rooter), None) => &mut rooter.data,
                (None, Some(value)) => value,
                _ => unreachable!("CustomAutoRooterGuard must be rooted or owned"),
            }
        }
    }
    pub trait GCMethods {
        fn initial() -> Self
        where
            Self: Sized,
        {
            unimplemented!()
        }
        unsafe fn post_barrier(_v: *mut Self, _prev: Self, _next: Self)
        where
            Self: Sized,
        {
        }
    }
    impl<T> GCMethods for *mut T {
        fn initial() -> Self {
            ptr::null_mut()
        }
    }
    impl<T> GCMethods for *const T {
        fn initial() -> Self {
            ptr::null()
        }
    }
    impl GCMethods for super::jsapi::JSVal {
        fn initial() -> Self {
            super::jsapi::JSVal::default()
        }
    }
    pub fn get_context_realm<C: ?Sized>(_cx: &C) -> *mut super::jsapi::JSObject {
        ptr::null_mut()
    }
    #[cfg(not(feature = "v8"))]
    pub fn get_object_class(_obj: *mut super::jsapi::JSObject) -> *const super::jsapi::JSClass {
        ptr::null()
    }
    #[cfg(feature = "v8")]
    pub fn get_object_class(obj: *mut super::jsapi::JSObject) -> *const super::jsapi::JSClass {
        crate::v8_glue::get_object_class(obj)
    }
    pub fn get_object_realm(_obj: *mut super::jsapi::JSObject) -> *mut super::jsapi::JSObject {
        ptr::null_mut()
    }
    pub struct CapturedJSStack;
    impl CapturedJSStack {
        pub unsafe fn new<C, H>(_cx: &C, _stack: H, _max_frame_count: Option<u32>) -> Option<Self> {
            Some(Self)
        }
        pub fn for_each_stack_frame<F>(&self, _callback: F)
        where
            F: FnMut(super::jsapi::HandleObject<'_>),
        {
        }
    }
    pub struct CompileOptionsWrapper {
        pub ptr: *mut std::ffi::c_void,
    }
    impl CompileOptionsWrapper {
        pub fn new<C, F>(_cx: &C, _filename: F, _line: u32) -> Self {
            Self {
                ptr: std::ptr::null_mut(),
            }
        }
        pub unsafe fn new_raw<C, F>(_cx: &C, _filename: F, _line: u32) -> Self {
            Self {
                ptr: std::ptr::null_mut(),
            }
        }
        pub fn set_introduction_type<T>(&mut self, _introduction_type: T) {}
        pub fn set_muted_errors(&mut self, _muted_errors: bool) {}
        pub fn set_is_run_once(&mut self, _is_run_once: bool) {}
        pub fn set_no_script_rval(&mut self, _no_script_rval: bool) {}
    }

    pub struct JSEngine;
    pub struct JSEngineHandle;
    pub struct ParentRuntime;
    pub struct Stencil;
    #[derive(Clone, Default)]
    pub struct ThreadSafeJSContext {
        #[cfg(feature = "v8")]
        worker: std::sync::Arc<std::sync::OnceLock<rusty_v8::IsolateHandle>>,
    }
    impl ThreadSafeJSContext {
        /// The parent receives the handle before the worker's realm exists. Only
        /// arm it after WebIDL setup, when termination can unwind user script.
        #[cfg(feature = "v8")]
        pub fn enable_worker_termination(&self) {
            self.worker.get_or_init(|| {
                crate::v8_glue::with_scope(|scope| scope.thread_safe_handle())
            });
        }

        pub fn request_interrupt_callback(&self) {
            #[cfg(feature = "v8")]
            if let Some(worker) = self.worker.get() {
                worker.terminate_execution();
            }
        }
    }
    impl JSEngine {
        pub fn init() -> Result<Self, ()> {
            #[cfg(feature = "v8")]
            super::ensure_v8();
            Ok(Self)
        }
        pub fn handle(&self) -> JSEngineHandle {
            JSEngineHandle
        }
        pub fn can_shutdown(&self) -> bool {
            true
        }
    }
    impl Clone for JSEngineHandle {
        fn clone(&self) -> Self {
            Self
        }
    }
    pub fn ToNumber<C, V>(_cx: &C, _value: V) -> Result<f64, ()> {
        Ok(0.0)
    }
    #[derive(Default)]
    pub struct ScriptedCaller {
        pub filename: String,
        pub line: u32,
        pub col: u32,
    }
    #[derive(Default)]
    pub struct ExceptionStackInfo {
        pub message: String,
        pub filename: String,
        pub line: u32,
        pub col: u32,
    }
    #[derive(Clone, Copy, Debug)]
    pub enum ForOfIterationFailure<OtherError> {
        ValueIsNotIterable,
        JSFailed,
        Other(OtherError),
    }
    impl<OtherError> From<OtherError> for ForOfIterationFailure<OtherError> {
        fn from(value: OtherError) -> Self {
            Self::Other(value)
        }
    }
    pub fn for_of<Callback, OtherError>(
        _cx: *mut super::jsapi::JSContext,
        _iterable: super::jsapi::HandleValue<'_>,
        _callback: Callback,
    ) -> Result<(), ForOfIterationFailure<OtherError>>
    where
        Callback: FnMut(super::jsapi::HandleValue<'_>) -> Result<std::ops::ControlFlow<()>, ForOfIterationFailure<OtherError>>,
    {
        Ok(())
    }
    pub fn describe_scripted_caller<C: ?Sized>(_cx: &C) -> Result<ScriptedCaller, ()> {
        Err(())
    }
    #[cfg(not(feature = "v8"))]
    pub fn error_info_from_exception_stack<C: ?Sized>(
        _cx: &C,
        _value: super::jsapi::JSVal,
    ) -> Option<ExceptionStackInfo> {
        None
    }
    /// Takes the pending exception, which stops being pending, gives it to
    /// `value` and describes it.
    #[cfg(feature = "v8")]
    pub fn error_info_from_exception_stack<C: ?Sized>(
        _cx: &C,
        mut value: super::jsapi::MutableHandleValue<'_>,
    ) -> Option<ExceptionStackInfo> {
        let exception = crate::v8_glue::take_pending_exception()?;
        value.set(exception);
        crate::v8_glue::with_scope(|hs| {
            let exception = crate::bindings_bridge::jsval_to_v8(hs, exception)?;
            // Reading message or fileName on an arbitrary thrown object can itself throw.
            let report = rusty_v8::Exception::create_message(hs, exception);
            let filename = report.get_script_resource_name(hs)
                .filter(|name| name.is_string())
                .map(|name| name.to_rust_string_lossy(hs))
                .unwrap_or_default();
            let line = report.get_line_number(hs).unwrap_or_default() as u32;
            Some(ExceptionStackInfo {
                message: report.get(hs).to_rust_string_lossy(hs),
                filename,
                line,
                col: if line == 0 { 0 } else { report.get_start_column() as u32 + 1 },
            })
        })
    }

    pub trait SourceTextPtr {
        fn as_source_ptr(self) -> *const std::ffi::c_void;
    }

    impl SourceTextPtr for *const std::ffi::c_void {
        fn as_source_ptr(self) -> *const std::ffi::c_void {
            self
        }
    }

    impl SourceTextPtr for *mut std::ffi::c_void {
        fn as_source_ptr(self) -> *const std::ffi::c_void {
            self as *const std::ffi::c_void
        }
    }

    impl SourceTextPtr for &*const std::ffi::c_void {
        fn as_source_ptr(self) -> *const std::ffi::c_void {
            *self
        }
    }

    impl SourceTextPtr for &mut *const std::ffi::c_void {
        fn as_source_ptr(self) -> *const std::ffi::c_void {
            *self
        }
    }

    impl SourceTextPtr for &*mut std::ffi::c_void {
        fn as_source_ptr(self) -> *const std::ffi::c_void {
            *self as *const std::ffi::c_void
        }
    }

    impl SourceTextPtr for &mut *mut std::ffi::c_void {
        fn as_source_ptr(self) -> *const std::ffi::c_void {
            *self as *const std::ffi::c_void
        }
    }

    /// Stores the text of a script the engine gives as UTF-16, such as an
    /// event handler attribute, and returns the handle of the stored text.
    pub fn transform_u16_to_source_text<S>(source: S) -> *const std::ffi::c_void
    where
        S: AsRef<[u16]>,
    {
        #[cfg(feature = "v8")]
        {
            let text = String::from_utf16_lossy(source.as_ref());
            return crate::v8_glue::store_source_text(&text);
        }
        #[cfg(not(feature = "v8"))]
        {
            let _ = source;
            ptr::null()
        }
    }
    pub fn transform_str_to_source_text<S>(source: S) -> *const std::ffi::c_void
    where
        S: AsRef<str>,
    {
        #[cfg(feature = "v8")]
        {
            return crate::v8_glue::store_source_text(source.as_ref());
        }
        #[cfg(not(feature = "v8"))]
        {
            let _ = source;
            ptr::null()
        }
    }

    pub trait IntoJSScriptPtr {
        fn into_js_script_ptr(self) -> *mut super::jsapi::JSScript;
    }

    impl IntoJSScriptPtr for *mut super::jsapi::JSScript {
        fn into_js_script_ptr(self) -> *mut super::jsapi::JSScript {
            self
        }
    }

    impl IntoJSScriptPtr for *const super::jsapi::JSScript {
        fn into_js_script_ptr(self) -> *mut super::jsapi::JSScript {
            self as *mut super::jsapi::JSScript
        }
    }

    impl IntoJSScriptPtr for super::jsapi::Handle<'_, *mut super::jsapi::JSScript> {
        fn into_js_script_ptr(self) -> *mut super::jsapi::JSScript {
            self.get()
        }
    }
    #[cfg(feature = "v8")]
    fn is_array_object(obj: *mut super::jsapi::JSObject) -> bool {
        // Page-created arrays have V8 handles but no entry in the shim's array table.
        crate::v8_glue::is_array_object(obj)
            || crate::v8_glue::isolate_ready() && crate::v8_glue::with_scope(|scope| {
                crate::v8_glue::object_local(scope, obj).is_some_and(|object| object.is_array())
            })
    }

    pub mod wrappers2 {
        use super::super::jsapi;
        use std::ptr;

        pub use super::super::jsapi::{
            GetRealmObjectPrototype, JS_GetLatin1StringCharsAndLength,
            JS_GetTwoByteStringCharsAndLength, JS_NewPlainObject,
        };
        pub use super::wrappers::{
            AppendToIdVector,
            Construct1, SameValue,
            DetachArrayBuffer,
            GetBuiltinClass, GetPropertyKeys, IsPromiseObject,
            JS_AlreadyHasOwnPropertyById, JS_CallFunctionName, JS_CopyOwnPropertiesAndPrivateFields,
            JS_DefineProperty, JS_DefineProperty3, JS_DefineProperty4, JS_DefineProperty5,
            JS_DefinePropertyById2,
            JS_DefinePropertyById5, JS_DeletePropertyById,
            JS_ErrorFromException, JS_FireOnNewGlobalObject, JS_ForwardGetPropertyTo,
            JS_GetPromiseResult, JS_GetPrototype, JS_HasOwnProperty, JS_HasProperty,
            JS_HasPropertyById, JS_IdToValue, JS_InitializePropertiesFromCompatibleNativeObject,
            JS_NewFunction,
            JS_NewObjectWithoutMetadata, JS_SetImmutablePrototype,
            JS_SetProperty, JS_Stringify, JS_TransplantObject, JS_TypeOfValue, JS_ValueToSource,
            NewProxyObject, NewWindowProxy,
            RUST_SYMBOL_TO_JSID,
            SetDataPropertyDescriptor, SetWindowProxy, ToJSON,
            int_to_jsid,
        };
        pub use super::super::jsapi::{
            ArrayBufferClone, ArrayBufferCopyData, GetSavedFrameColumn,
            GetSavedFrameFunctionDisplayName, GetSavedFrameLine, GetSavedFrameSource,
            HasDefinedArrayBufferDetachKey, JS_GetArrayBufferViewBuffer,
            JS_GetFunctionDisplayId, JS_GetFunctionId, JS_NewBigInt64ArrayWithBuffer,
            JS_NewBigUint64ArrayWithBuffer, JS_NewDataView, JS_NewFloat16ArrayWithBuffer,
            JS_NewFloat32ArrayWithBuffer, JS_NewFloat64ArrayWithBuffer, JS_NewInt8ArrayWithBuffer,
            JS_NewInt16ArrayWithBuffer, JS_NewInt32ArrayWithBuffer, JS_NewUint8ArrayWithBuffer,
            JS_NewUint8ClampedArrayWithBuffer, JS_NewUint16ArrayWithBuffer,
            JS_NewUint32ArrayWithBuffer, JS_ValueToFunction, NewArrayBuffer,
            NewFunctionWithReserved,
        };
        pub use crate::glue::{CollectServoSizes, DispatchableRun};
        pub use super::super::jsapi::{
            AddRawValueRoot, GetObjectProto, GetRealmErrorPrototype, GetRealmFunctionPrototype,
            GetRealmIteratorPrototype, JS_DefinePropertyById, JS_GetPropertyDescriptorById,
            JS_SetTrustedPrincipals,
        };
        pub use crate::glue::{CallJitGetterOp, CallJitMethodOp, CallJitSetterOp, RUST_JSID_IS_VOID};

        pub unsafe fn JS_GetRuntime(_cx: *mut jsapi::JSContext) -> *mut std::ffi::c_void {
            ptr::null_mut()
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_IsExceptionPending<C: ?Sized>(_cx: &C) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_IsExceptionPending<C: ?Sized>(_cx: &C) -> bool {
            crate::v8_glue::is_exception_pending()
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_WrapObject<C, O>(_cx: &C, _obj: O) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_WrapObject<C, O>(_cx: &C, _obj: O) -> bool {
            let _ = _obj;
            true
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_GetProperty<C, O, N, V>(_cx: &C, _obj: O, _name: N, _vp: V) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_GetProperty<C, O, N, V>(_cx: &C, obj: O, name: N, vp: V) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            N: jsapi::ToBytePtr,
            V: super::wrappers::SetPropertyOut,
        {
            unsafe { super::wrappers::JS_GetProperty(_cx, obj, name, vp) }
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_ClearPendingException<C: ?Sized>(_cx: &C) {}
        #[cfg(feature = "v8")]
        pub unsafe fn JS_ClearPendingException<C: ?Sized>(_cx: &C) {
            crate::v8_glue::clear_pending_exception();
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_GetPendingException<C, V>(_cx: &C, _vp: V) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_GetPendingException<C, V>(_cx: &C, vp: V) -> bool
        where
            V: jsapi::SetJsapiValOut,
        {
            if let Some(val) = crate::v8_glue::get_pending_exception() {
                vp.set_jsapi_val_out(val);
                true
            } else {
                false
            }
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_SetPendingException<C, V, B>(_cx: &C, _val: V, _behavior: B)
        where
            V: Into<jsapi::JSVal>,
        {
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_SetPendingException<C, V, B>(_cx: &C, val: V, _behavior: B)
        where
            V: Into<jsapi::JSVal>,
        {
            crate::v8_glue::set_pending_exception(val.into());
        }
        pub use super::wrappers::{JS_ParseJSON, JsonText};
        #[cfg(feature = "v8")]
        pub unsafe fn GetFunctionRealm<C, F>(_cx: &C, _fun: F) -> *mut jsapi::JSObject
        where
            F: crate::realm::IntoJSObject,
        {
            let _ = _fun;
            crate::v8_glue::current_global_object()
        }
        pub unsafe fn GetWellKnownSymbol<C, W>(_cx: &C, _which: W) -> jsapi::JSVal {
            jsapi::JSVal::default()
        }
        pub unsafe fn RUST_INTERNED_STRING_TO_JSID<C: ?Sized>(
            _cx: &C,
            s: *mut jsapi::JSString,
            mut out: jsapi::MutableHandleId<'_>,
        ) -> jsapi::jsid {
            let id = jsapi::jsid::from_string(s);
            out.set(id);
            id
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_AtomizeAndPinString<C, S>(_cx: &C, _s: S) -> *mut jsapi::JSString {
            ptr::null_mut()
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_AtomizeAndPinString<C: ?Sized, S: jsapi::ToBytePtr>(
            _cx: &C,
            s: S,
        ) -> *mut jsapi::JSString {
            let bytes = s.to_byte_ptr();
            if bytes.is_null() {
                return ptr::null_mut();
            }
            // SAFETY: JSAPI string name inputs are null-terminated C strings.
            let len = unsafe { std::ffi::CStr::from_ptr(bytes as *const std::os::raw::c_char) }
                .to_bytes()
                .len();
            crate::v8_glue::atomize_string_n(ptr::null_mut(), bytes, len)
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_NewObjectWithGivenProto<C: ?Sized, P>(
            _cx: &C,
            _clasp: *const jsapi::JSClass,
            _proto: P,
        ) -> *mut jsapi::JSObject {
            ptr::null_mut()
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_NewObjectWithGivenProto<C: ?Sized, P>(
            _cx: &C,
            clasp: *const jsapi::JSClass,
            proto: P,
        ) -> *mut jsapi::JSObject
        where
            P: Into<*mut jsapi::JSObject>,
        {
            crate::v8_glue::js_new_object_with_proto(clasp, proto.into())
        }
        pub unsafe fn JS_DefineProperties<C: ?Sized, O>(
            _cx: &C,
            _obj: O,
            _props: *const jsapi::JSPropertySpec,
        ) -> bool {
            false
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_DefineFunctions<C: ?Sized, O>(
            _cx: &C,
            _obj: O,
            _funcs: *const jsapi::JSFunctionSpec,
        ) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_DefineFunctions<C: ?Sized, O>(
            cx: &C,
            obj: O,
            funcs: *const jsapi::JSFunctionSpec,
        ) -> bool
        where
            O: Into<*mut jsapi::JSObject> + Copy,
        {
            if funcs.is_null() {
                return true;
            }
            let mut len = 0usize;
            while !unsafe { (*funcs.add(len)).name.string_ }.is_null() {
                len += 1;
            }
            // SAFETY: JSFunctionSpec arrays are null-name terminated; len was found above.
            let specs = unsafe { std::slice::from_raw_parts(funcs, len) };
            super::define_methods(cx, obj, specs).is_ok()
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_SetPrototype<C, O, P>(_cx: &C, _obj: O, _proto: P) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_SetPrototype<C, O, P>(_cx: &C, obj: O, proto: P) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            P: Into<*mut jsapi::JSObject>,
        {
            !crate::v8_glue::set_prototype(obj.into(), proto.into()).is_null()
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn NewArrayObject<C, A>(_cx: &C, _args: A) -> *mut jsapi::JSObject {
            ptr::null_mut()
        }
        #[cfg(feature = "v8")]
        pub unsafe fn NewArrayObject<C, A>(_cx: &C, args: A) -> *mut jsapi::JSObject
        where
            A: jsapi::ToArrayObjectInit,
        {
            match args.to_array_values() {
                Some(values) => crate::v8_glue::new_array_object(values),
                None => ptr::null_mut(),
            }
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn GetArrayLength<C, O>(_cx: &C, _obj: O, _len: *mut u32) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn GetArrayLength<C, O>(_cx: &C, obj: O, len: *mut u32) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
        {
            if !len.is_null() {
                // SAFETY: non-null JSAPI out-param checked above.
                unsafe { *len = crate::v8_glue::array_length(obj.into()) };
            }
            true
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn IsArrayObject<C, O>(_cx: &C, _obj: O, _is_array: *mut bool) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn IsArrayObject<C, O>(_cx: &C, obj: O, is_array: *mut bool) -> bool
        where
            O: jsapi::ToFunctionObjectPtr,
        {
            if !is_array.is_null() {
                // SAFETY: non-null JSAPI out-param checked above.
                unsafe {
                    *is_array = super::is_array_object(obj.to_function_object_ptr())
                };
            }
            true
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_HasOwnPropertyById<C: ?Sized, O, I>(
            _cx: &C,
            _obj: O,
            _id: I,
            _found: *mut bool,
        ) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_HasOwnPropertyById<C: ?Sized, O, I>(
            _cx: &C,
            obj: O,
            id: I,
            found: *mut bool,
        ) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            I: Into<jsapi::jsid>,
        {
            if !found.is_null() {
                // SAFETY: non-null JSAPI out-param checked above.
                unsafe { *found = crate::v8_glue::has_property_by_jsid(obj.into(), id.into()) };
            }
            true
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_IndexToId<C, I, O>(_cx: &C, _index: I, _id: O) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_IndexToId<C, I, O>(_cx: &C, index: I, id: O) -> bool
        where
            I: Into<u32>,
            O: jsapi::SetJsapiIdOut,
        {
            id.set_jsapi_id_out(jsapi::jsid::from_int(index.into() as i32));
            true
        }
        pub unsafe fn JS_NewObject<C: ?Sized>(cx: &C, clasp: *const jsapi::JSClass) -> *mut jsapi::JSObject {
            jsapi::JS_NewObject(cx, clasp)
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_GetOwnPropertyDescriptorById<C: ?Sized, O, I, D>(
            _cx: &C,
            _obj: O,
            _id: I,
            _desc: D,
            _found: *mut bool,
        ) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            D: Into<*mut jsapi::PropertyDescriptor>,
        {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_GetOwnPropertyDescriptorById<C: ?Sized, O, I, D>(
            _cx: &C,
            obj: O,
            id: I,
            desc: D,
            is_none: *mut bool,
        ) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            I: Into<jsapi::jsid>,
            D: Into<*mut jsapi::PropertyDescriptor>,
        {
            crate::v8_glue::get_property_descriptor_by_jsid(
                obj.into(),
                id.into(),
                desc.into(),
                is_none,
            )
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn InvokeGetOwnPropertyDescriptor<H, C, P, I, D>(
            _handler: H,
            _cx: &C,
            _proxy: P,
            _id: I,
            _desc: D,
            _found: *mut bool,
        ) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn InvokeGetOwnPropertyDescriptor<H, C, P, I, D>(
            _handler: H,
            _cx: &C,
            proxy: P,
            id: I,
            desc: D,
            is_none: *mut bool,
        ) -> bool
        where
            P: Into<*mut jsapi::JSObject>,
            I: Into<jsapi::jsid>,
            D: Into<*mut jsapi::PropertyDescriptor>,
        {
            crate::v8_glue::get_property_descriptor_by_jsid(
                proxy.into(),
                id.into(),
                desc.into(),
                is_none,
            )
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn SetPropertyIgnoringNamedGetter<C: ?Sized, O, I, V, R, D, S>(
            _cx: &C,
            _obj: O,
            _id: I,
            _v: V,
            _receiver: R,
            _desc: D,
            _result: S,
        ) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        /// Sets `id` on `obj` with `v`. A property that a prototype of `obj`
        /// holds as an accessor is set by its setter with `receiver` as `this`.
        /// Any other property is stored on the object itself.
        pub unsafe fn SetPropertyIgnoringNamedGetter<C: ?Sized, O, I, V, R, D, S>(
            _cx: &C,
            obj: O,
            id: I,
            v: V,
            receiver: R,
            _desc: D,
            result: S,
        ) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            I: Into<jsapi::jsid>,
            V: jsapi::ToJsapiPropertyValue,
            R: Into<*const jsapi::JSVal>,
            S: jsapi::SetObjectOpResultOut,
        {
            let (obj, id) = (obj.into(), id.into());
            let value = v.to_jsapi_property_value();
            // SAFETY: the caller passes a handle to a value that lives for the call.
            let receiver = unsafe { *receiver.into() };
            let set = crate::bindings_bridge::set_property_through_accessor(obj, id, value, receiver);
            let ok = set
                .unwrap_or_else(|| crate::v8_glue::set_property_by_jsid(obj, id, value));
            if ok {
                result.set_object_op_success();
            }
            ok
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn Call<C, T, F, A, R>(_cx: &C, _this: T, _fun: F, _args: A, _rval: R) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn Call<C, T, F, A, R>(
            _cx: &C,
            this: T,
            fun: F,
            args: A,
            rval: R,
        ) -> bool
        where
            T: std::ops::Deref<Target = jsapi::JSVal>,
            F: jsapi::ToFunctionObjectPtr,
            A: jsapi::ToCallArgs,
            R: Into<*mut jsapi::JSVal>,
        {
            crate::v8_glue::call_function(
                ptr::null_mut(),
                *this,
                jsapi::JSVal::from_object(fun.to_function_object_ptr()),
                args.to_call_args(),
                rval.into(),
            )
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn EnterRealm<C, O>(_cx: &C, _realm: O) -> *mut std::ffi::c_void {
            ptr::null_mut()
        }
        #[cfg(feature = "v8")]
        pub unsafe fn EnterRealm<C, O>(_cx: &C, realm: O) -> Option<usize>
        where
            O: crate::realm::IntoJSObject,
        {
            crate::v8_glue::enter_realm(realm.into_js_object())
        }
        #[cfg(feature = "v8")]
        pub unsafe fn LeaveRealm<C>(_cx: &C, old_realm: Option<usize>) {
            crate::v8_glue::leave_realm(old_realm);
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn LeaveRealm<C, R>(_cx: &C, _old_realm: R) {}
        #[cfg(not(feature = "v8"))]
        pub unsafe fn Compile1<C, O, S>(_cx: &C, _options: O, _source: S) -> *mut jsapi::JSScript {
            ptr::null_mut()
        }
        #[cfg(feature = "v8")]
        pub unsafe fn Compile1<C, O, S>(_cx: &C, _options: O, source: S) -> *mut jsapi::JSScript
        where
            S: super::SourceTextPtr,
        {
            crate::v8_glue::compile_script_from_source_ptr(source.as_source_ptr())
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn CompileModule1<C: ?Sized, O, S>(
            _cx: &C,
            _options: O,
            _source: S,
        ) -> *mut jsapi::JSObject {
            ptr::null_mut()
        }
        #[cfg(feature = "v8")]
        pub unsafe fn CompileModule1<C: ?Sized, O, S>(
            _cx: &C,
            _options: O,
            _source: S,
        ) -> *mut jsapi::JSObject {
            crate::v8_glue::js_new_object()
        }
        pub unsafe fn ContextOptionsRef<C: ?Sized>(_cx: &C) -> *mut jsapi::ContextOptions {
            jsapi::context_options_ref()
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn DefineFunctionWithReserved<C: ?Sized, O, N>(
            _cx: &C,
            _obj: O,
            _name: N,
            _call: Option<jsapi::NativeCallback>,
            _nargs: u32,
            _attrs: u32,
        ) -> *mut jsapi::JSFunction {
            ptr::null_mut()
        }
        #[cfg(feature = "v8")]
        pub unsafe fn DefineFunctionWithReserved<C: ?Sized, O, N>(
            _cx: &C,
            obj: O,
            name: N,
            call: Option<jsapi::NativeCallback>,
            nargs: u32,
            attrs: u32,
        ) -> *mut jsapi::JSFunction
        where
            O: Into<*mut jsapi::JSObject>,
            N: jsapi::ToBytePtr,
        {
            let name_ptr = name.to_byte_ptr();
            let fun = crate::v8_glue::js_new_function(
                ptr::null_mut(),
                call,
                nargs,
                attrs,
                crate::v8_glue::property_name_from_raw(name_ptr),
            );
            let fun_obj = crate::v8_glue::get_function_object(fun);
            if fun_obj.is_null()
                || !crate::v8_glue::define_property_by_name(
                    obj.into(),
                    name_ptr,
                    jsapi::JSVal::from_object(fun_obj),
                    attrs,
                )
            {
                ptr::null_mut()
            } else {
                fun
            }
        }
        pub unsafe fn InitConsumeStreamCallback<C, F, E>(_cx: &C, _callback: F, _error: E) {}
        pub unsafe fn JS_AddExtraGCRootsTracer<C, F, D>(_cx: &C, _tracer: F, _data: D) {}
        pub unsafe fn JS_AddInterruptCallback<C, F>(_cx: &C, _callback: F) -> bool {
            false
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_DefineDebuggerObject<C, O>(_cx: &C, _obj: O) -> bool {
            true
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_DefineDebuggerObject<C, O>(_cx: &C, obj: O) -> bool
        where
            O: crate::realms::IntoJSObject,
        {
            crate::v8_glue::define_debugger_object(obj.into_js_object())
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_ExecuteScript<C, S, R>(_cx: &C, _script: S, _rval: R) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_ExecuteScript<C, S, R>(_cx: &C, script: S, rval: R) -> bool
        where
            S: crate::rust::IntoJSScriptPtr,
            R: jsapi::SetJsapiValOut,
        {
            match crate::v8_glue::execute_script_handle(script.into_js_script_ptr()) {
                Some(val) => {
                    rval.set_jsapi_val_out(val);
                    true
                }
                None => {
                    rval.set_jsapi_val_out(jsapi::JSVal::undefined());
                    false
                }
            }
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_GetModulePrivate<M>(_module: M) -> jsapi::JSVal {
            jsapi::JSVal::default()
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_GetModulePrivate<M>(_module: M) -> jsapi::JSVal
        where
            M: crate::realm::IntoJSObject,
        {
            crate::v8_glue::get_module_private(_module.into_js_object())
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_GetPropertyById<C, O, I, V>(_cx: &C, _obj: O, _id: I, _vp: V) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_GetPropertyById<C, O, I, V>(_cx: &C, obj: O, id: I, vp: V) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            I: Into<jsapi::jsid>,
            V: super::wrappers::SetPropertyOut,
        {
            let obj = obj.into();
            let value = crate::bindings_bridge::get_property(
                obj,
                id.into(),
                jsapi::JSVal::from_object(obj),
            )
            .unwrap_or_else(jsapi::JSVal::undefined);
            vp.set_property_out(value);
            true
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_GetScriptPrivate<S, V>(_script: S, _value: V) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_GetScriptPrivate<S, V>(_script: S, value: V) -> bool
        where
            S: crate::rust::IntoJSScriptPtr,
            V: jsapi::SetJsapiValOut,
        {
            value.set_jsapi_val_out(crate::v8_glue::get_script_private(
                _script.into_js_script_ptr(),
            ));
            true
        }
        pub unsafe fn JS_InitDestroyPrincipalsCallback<C, F>(_cx: &C, _callback: F) {}
        pub unsafe fn JS_InitReadPrincipalsCallback<C, F>(_cx: &C, _callback: F) {}
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_NewStringCopyN<C, S>(_cx: &C, _s: S, _len: usize) -> *mut jsapi::JSString {
            ptr::null_mut()
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_NewStringCopyN<C: ?Sized, S: jsapi::ToBytePtr>(
            _cx: &C,
            s: S,
            len: usize,
        ) -> *mut jsapi::JSString {
            crate::v8_glue::atomize_string_n(ptr::null_mut(), s.to_byte_ptr(), len)
        }
        pub unsafe fn JS_SetGCParameter<C, K, V>(_cx: &C, _key: K, _value: V) {}
        pub unsafe fn JS_SetGlobalJitCompilerOption<C, O, V>(_cx: &C, _option: O, _value: V) {}
        pub unsafe fn JS_SetOffthreadIonCompilationEnabled<C>(_cx: &C, _enabled: bool) {}
        pub unsafe fn JS_SetSecurityCallbacks<C, S>(_cx: &C, _callbacks: S) {}
        pub unsafe fn SetDOMCallbacks<C, D>(_cx: &C, _callbacks: D) {}
        pub unsafe fn SetPreserveWrapperCallbacks<C, A, B>(_cx: &C, _preserve: A, _has_released: B) {
        }
        pub unsafe fn SetPromiseRejectionTrackerCallback<C, F, D>(_cx: &C, _callback: F, _data: D) {}
        pub unsafe fn SetUpEventLoopDispatch<C, F, D>(_cx: &C, _callback: F, _data: D) {}
        pub unsafe fn SetWindowProxyClass<C, O>(_cx: &C, _class: O) {}
        #[cfg(not(feature = "v8"))]
        pub unsafe fn ThrowOnModuleEvaluationFailure<C: ?Sized, P, B>(
            _cx: &C,
            _promise: P,
            _behavior: B,
        ) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn ThrowOnModuleEvaluationFailure<C: ?Sized, P, B>(
            _cx: &C,
            _promise: P,
            _behavior: B,
        ) -> bool {
            true
        }
        #[cfg(not(feature = "v8"))]
        pub unsafe fn JS_GetElement<C, O, I, V>(_cx: &C, _obj: O, _index: I, _vp: V) -> bool {
            false
        }
        #[cfg(feature = "v8")]
        pub unsafe fn JS_GetElement<C, O, I, V>(_cx: &C, obj: O, index: I, vp: V) -> bool
        where
            O: Into<*mut jsapi::JSObject>,
            I: crate::jsval::ToArrayIndex,
            V: jsapi::SetJsapiValOut,
        {
            let idx = crate::jsval::index_to_u32(index);
            let val = crate::v8_glue::get_array_element(obj.into(), idx);
            vp.set_jsapi_val_out(val.unwrap_or_else(jsapi::JSVal::undefined));
            true
        }
        pub unsafe fn MapEntries<C, O, V>(_cx: &C, _obj: O, _iterator: V) -> bool {
            false
        }
        pub unsafe fn MapSize<C, O>(_cx: &C, _obj: O) -> u32 {
            0
        }
    }

    #[cfg(not(feature = "v8"))]
    pub unsafe fn ToString<C: ?Sized, V>(_cx: &C, _val: V) -> *mut super::jsapi::JSString {
        std::ptr::null_mut()
    }
    #[cfg(feature = "v8")]
    pub unsafe fn ToString<C: ?Sized, V>(
        _cx: &C,
        val: V,
    ) -> *mut super::jsapi::JSString
    where
        V: super::jsapi::ToJsapiPropertyValue,
    {
        let value = val.to_jsapi_property_value();
        if value.is_string() {
            return value.to_string();
        }
        // Convert anything else through V8's own ToString.
        if !crate::v8_glue::isolate_ready() {
            return std::ptr::null_mut();
        }
        crate::v8_glue::with_scope(|hs| {
            rusty_v8::tc_scope!(hs, hs);
            let Some(v) = crate::bindings_bridge::jsval_to_v8(hs, value) else {
                return std::ptr::null_mut();
            };
            let Some(s) = v.to_string(hs) else {
                if let Some(error) = hs.exception() {
                    crate::v8_glue::set_pending_exception(crate::bindings_bridge::v8_to_jsval(hs, error));
                }
                return std::ptr::null_mut();
            };
            crate::v8_glue::store_string(hs, s)
        })
    }
    pub unsafe trait Trace {
        unsafe fn trace(&self, _tracer: *mut super::jsapi::JSTracer) {}
    }
    unsafe impl<T: super::gc::Traceable + ?Sized> Trace for std::rc::Rc<T> {
        unsafe fn trace(&self, tr: *mut super::jsapi::JSTracer) {
            unsafe { <T as super::gc::Traceable>::trace(self, tr); }
        }
    }

    pub trait IntoHandle {
        type Target;
        fn into_handle(self) -> Self::Target;
    }
} // end pub mod rust

// ── GC ──────────────────────────────────────────────────────────────────────

pub mod gc {
    use super::jsapi;

    pub use crate::rust::CustomAutoRooterGuard;
    pub use super::jsapi::MutableHandle;

    pub unsafe trait Traceable {
        unsafe fn trace(&self, _tracer: *mut super::jsapi::JSTracer) {}
    }
    pub trait Rootable {}
    pub trait Initialize {
        unsafe fn initial() -> Option<Self>
        where
            Self: Sized,
        {
            None
        }
    }
    pub trait RootedTraceableSet {}

    pub struct RootedGuard<'a, T> {
        value: T,
        _phantom: std::marker::PhantomData<&'a T>,
    }
    impl<'a, T> RootedGuard<'a, T> {
        pub unsafe fn new<C>(_cx: C, _root: &'a mut std::mem::MaybeUninit<T>, val: T) -> Self {
            Self {
                value: val,
                _phantom: std::marker::PhantomData,
            }
        }
        pub fn handle(&self) -> jsapi::Handle<'_, T> {
            unsafe { jsapi::Handle::from_raw(&self.value as *const T) }
        }
        pub fn handle_mut(&mut self) -> jsapi::MutableHandle<'_, T> {
            unsafe { jsapi::MutableHandle::from_raw(&mut self.value as *mut T) }
        }
        pub fn get(&self) -> T
        where
            T: Copy,
        {
            self.value
        }
        pub fn set(&mut self, val: T) {
            self.value = val;
        }
    }
    impl<'a> RootedGuard<'a, Vec<jsapi::JSVal>> {
        pub fn handle_mut_at(&mut self, index: usize) -> jsapi::MutableHandle<'_, jsapi::JSVal> {
            unsafe { jsapi::MutableHandle::from_raw(&mut self.value[index] as *mut jsapi::JSVal) }
        }
        pub fn set_index(&mut self, index: usize, value: jsapi::JSVal) {
            if index >= self.value.len() {
                self.value.resize(index + 1, jsapi::JSVal::default());
            }
            self.value[index] = value;
        }
    }
    impl<'a> RootedGuard<'a, jsapi::JSVal> {
        pub fn to_int32(&self) -> i32 {
            self.value.to_int32()
        }
    }
    impl<'a, T> std::ops::Deref for RootedGuard<'a, T> {
        type Target = T;
        fn deref(&self) -> &T {
            &self.value
        }
    }
    impl<'a, T> std::ops::DerefMut for RootedGuard<'a, T> {
        fn deref_mut(&mut self) -> &mut T {
            &mut self.value
        }
    }
    impl<'a, T> RootedGuard<'a, T> {
        pub fn take(self) -> T {
            self.value
        }
    }

    impl<'a> RootedGuard<'a, *mut std::ffi::c_void> {
        pub fn is_undefined(&self) -> bool {
            false
        }
        pub fn is_object(&self) -> bool {
            false
        }
        pub fn is_null_or_undefined(&self) -> bool {
            true
        }
        pub fn to_object(&self) -> *mut std::ffi::c_void {
            std::ptr::null_mut()
        }
    }
    impl<'a> RootedGuard<'a, jsapi::JSVal> {
        pub fn is_undefined(&self) -> bool {
            self.value.is_undefined()
        }
        pub fn is_object(&self) -> bool {
            self.value.is_object()
        }
        pub fn is_null_or_undefined(&self) -> bool {
            self.value.is_null_or_undefined()
        }
        pub fn to_object(&self) -> *mut jsapi::JSObject {
            self.value.to_object()
        }
        pub fn to_string(&self) -> *mut jsapi::JSString {
            self.value.to_string()
        }
    }
    impl<'a> std::fmt::Display for RootedGuard<'a, jsapi::JSVal> {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "")
        }
    }
    impl<'a, T> RootedGuard<'a, *mut T> {
        pub fn is_null(&self) -> bool {
            self.value.is_null()
        }
    }

    pub unsafe fn add_associated_memory(_obj: *const jsapi::JSObject, _sz: usize) {}
    pub unsafe fn remove_associated_memory(_obj: *const jsapi::JSObject, _sz: usize) {}
    pub fn add_root(_obj: &dyn Traceable) {}
    pub fn remove_root(_obj: &dyn Traceable) {}

    unsafe impl Traceable for super::jsapi::JSVal {}
    unsafe impl Traceable for () {}
    unsafe impl Traceable for u8 {}
    unsafe impl Traceable for u16 {}
    unsafe impl Traceable for u32 {}
    unsafe impl Traceable for u64 {}
    unsafe impl Traceable for usize {}
    unsafe impl Traceable for i8 {}
    unsafe impl Traceable for i16 {}
    unsafe impl Traceable for i32 {}
    unsafe impl Traceable for i64 {}
    unsafe impl Traceable for f32 {}
    unsafe impl Traceable for f64 {}
    unsafe impl Traceable for bool {}
    unsafe impl<T> Traceable for super::jsapi::Heap<T> {}
    unsafe impl Traceable for crate::rust::Runtime {}
    unsafe impl<T> Traceable for *mut T {}
    unsafe impl<T> Traceable for *const T {}
    unsafe impl<T: Traceable> Traceable for &T {}
    unsafe impl<T: Traceable> Traceable for Option<T> {}
    unsafe impl<T: Traceable> Traceable for Vec<T> {}
    unsafe impl<T: Traceable> Traceable for [T] {}

    unsafe impl<T: Traceable> Traceable for std::collections::VecDeque<T> {}
    unsafe impl<T: Traceable, E: Traceable> Traceable for Result<T, E> {}
    unsafe impl<T: Traceable + ?Sized> Traceable for Box<T> {}
    unsafe impl<T: Traceable + ?Sized> Traceable for std::rc::Rc<T> {}
    unsafe impl<T: Traceable + ?Sized> Traceable for std::sync::Arc<T> {}
    unsafe impl Traceable for std::sync::atomic::AtomicBool {}
    unsafe impl<A: Traceable, B: Traceable> Traceable for (A, B) {}
    unsafe impl<A: Traceable, B: Traceable, C: Traceable, D: Traceable> Traceable for (A, B, C, D) {}
    unsafe impl<K: Traceable, V: Traceable, S> Traceable for std::collections::HashMap<K, V, S> {}
    unsafe impl<T: Traceable, S> Traceable for std::collections::HashSet<T, S> {}

    unsafe impl<T: Traceable, const N: usize> Traceable for [T; N] {}
    unsafe impl<T: Traceable> Traceable for std::thread::JoinHandle<T> {}
    unsafe impl<T: Traceable> Traceable for std::cell::OnceCell<T> {}
    unsafe impl<T> Traceable for std::ops::Range<T> {}
    unsafe impl Traceable for std::sync::atomic::AtomicUsize {}
    unsafe impl<T> Traceable for std::marker::PhantomData<T> {}
    unsafe impl<T: Traceable + Copy> Traceable for std::cell::Cell<T> {
        unsafe fn trace(&self, trc: *mut super::jsapi::JSTracer) {
            unsafe { Traceable::trace(&self.get(), trc) }
        }
    }
    unsafe impl<T: Traceable> Traceable for std::cell::RefCell<T> {
        unsafe fn trace(&self, trc: *mut super::jsapi::JSTracer) {
            unsafe { Traceable::trace(&*self.borrow(), trc) }
        }
    }
    unsafe impl<T> Traceable for std::cell::UnsafeCell<T> {}
    unsafe impl Traceable for String {}
    unsafe impl Traceable for std::time::Instant {}
    unsafe impl Traceable for std::time::Duration {}
    unsafe impl Traceable for std::time::SystemTime {}
    unsafe impl Traceable for std::num::NonZero<u16> {}
    unsafe impl<T: Traceable, S: std::hash::BuildHasher> Traceable for indexmap::IndexSet<T, S> {}
    unsafe impl<T> Traceable for crossbeam_channel::Sender<T> {}
    unsafe impl Traceable for crate::rust::Stencil {}
    unsafe impl<T: super::typedarray::TypedArrayElement, O> Traceable
        for super::typedarray::TypedArray<T, O>
    {
    }
    unsafe impl<T: super::typedarray::TypedArrayElement, O> crate::rust::Trace
        for super::typedarray::TypedArray<T, O>
    {
    }

    pub type HandleValue<'a> = super::jsapi::Handle<'a, super::jsapi::JSVal>;
    pub type MutableHandleValue<'a> = super::jsapi::MutableHandle<'a, super::jsapi::JSVal>;
    pub type HandleObject<'a> = super::jsapi::Handle<'a, *mut super::jsapi::JSObject>;
    pub type MutableHandleObject<'a> =
        super::jsapi::MutableHandle<'a, *mut super::jsapi::JSObject>;
    pub type Handle<'a, T> = super::jsapi::Handle<'a, T>;
    pub struct RootableVec<T: Traceable> {
        v: Vec<T>,
    }
    impl<T: Traceable> RootableVec<T> {
        pub fn new_unrooted() -> Self {
            Self { v: Vec::new() }
        }
    }
    unsafe impl<T: Traceable> Traceable for RootableVec<T> {}

    pub struct RootedVec<'a, T: Traceable + 'static> {
        root: &'a mut RootableVec<T>,
    }
    impl<'a, T: Traceable + 'static> RootedVec<'a, T> {
        pub fn new(root: &'a mut RootableVec<T>) -> Self {
            Self { root }
        }
        pub fn from_iter<I>(root: &'a mut RootableVec<T>, iter: I) -> Self
        where
            I: Iterator<Item = T>,
        {
            root.v.extend(iter);
            Self { root }
        }
    }
    impl<'a, T: Traceable> std::ops::Deref for RootedVec<'a, T> {
        type Target = Vec<T>;
        fn deref(&self) -> &Vec<T> {
            &self.root.v
        }
    }
    impl<'a, T: Traceable> std::ops::DerefMut for RootedVec<'a, T> {
        fn deref_mut(&mut self) -> &mut Vec<T> {
            &mut self.root.v
        }
    }

    pub type StackGCVector<T> = Vec<T>;

    pub struct RootedTraceableBox<T>(*mut T);
    impl<T> RootedTraceableBox<T> {
        pub fn new(val: T) -> Self {
            Self(Box::into_raw(Box::new(val)))
        }
        pub fn from_box(val: Box<T>) -> Self {
            Self(Box::into_raw(val))
        }
        pub fn handle(&self) -> super::jsapi::Handle<'_, T> {
            unsafe { super::jsapi::Handle::from_raw(self.ptr() as *const T) }
        }
        pub fn ptr(&self) -> *mut T {
            self.0
        }
        pub fn into_box(self) -> Box<T> {
            let ptr = self.0;
            std::mem::forget(self);
            unsafe { Box::from_raw(ptr) }
        }
        pub unsafe fn trace(&self, _tracer: *mut super::jsapi::JSTracer) {}
    }
    impl<T> Drop for RootedTraceableBox<T> {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    drop(Box::from_raw(self.0));
                }
            }
        }
    }
    impl<T> std::ops::Deref for RootedTraceableBox<T> {
        type Target = T;
        fn deref(&self) -> &T {
            unsafe { &*self.ptr() }
        }
    }
    impl<T> std::ops::DerefMut for RootedTraceableBox<T> {
        fn deref_mut(&mut self) -> &mut T {
            unsafe { &mut *self.ptr() }
        }
    }

    pub struct CoreGcTypes;

    pub trait GCMethods {
        fn initial() -> Self
        where
            Self: Sized;
        unsafe fn post_barrier(_v: *mut Self, _prev: Self, _next: Self)
        where
            Self: Sized,
        {
        }
    }
    impl<T> GCMethods for *mut T {
        fn initial() -> Self {
            std::ptr::null_mut()
        }
    }
    impl<T> GCMethods for *const T {
        fn initial() -> Self {
            std::ptr::null()
        }
    }
    impl GCMethods for u64 {
        fn initial() -> Self {
            0
        }
    }
    impl GCMethods for u32 {
        fn initial() -> Self {
            0
        }
    }
    impl GCMethods for bool {
        fn initial() -> Self {
            false
        }
    }
    impl GCMethods for jsapi::JSVal {
        fn initial() -> Self {
            jsapi::JSVal::default()
        }
    }
}

// ── Context / Rooting ───────────────────────────────────────────────────────

pub mod context {
    use super::jsapi;

    pub use super::jsapi::JSContext as RawJSContext;

    #[derive(Debug, Copy, Clone)]
    #[repr(transparent)]
    pub struct JSContext {
        ptr: std::ptr::NonNull<RawJSContext>,
    }
    pub type SafeJSContext = JSContext;
    pub struct NoGC(());

    pub type CallArgs = jsapi::CallArgs;

    pub struct AutoCheckRequest;
    impl AutoCheckRequest {
        pub unsafe fn new(_cx: *mut jsapi::JSContext) -> Self {
            Self
        }
        pub unsafe fn new_unchecked(_cx: *mut jsapi::JSContext) -> Self {
            Self
        }
    }

    impl JSContext {
        pub unsafe fn from_ptr(ptr: std::ptr::NonNull<RawJSContext>) -> Self {
            Self { ptr }
        }
        pub unsafe fn from_raw_ptr(ptr: *mut RawJSContext) -> Self {
            unsafe { Self::from_ptr(std::ptr::NonNull::new(ptr).expect("null JSContext")) }
        }
        pub unsafe fn get_from_thread() -> Option<Self> {
            #[cfg(feature = "v8")]
            {
                crate::v8_glue::thread_js_context()
            }
            #[cfg(not(feature = "v8"))]
            {
                Some(unsafe { Self::from_ptr(std::ptr::NonNull::dangling()) })
            }
        }
        pub unsafe fn raw_cx(&mut self) -> *mut RawJSContext {
            self.ptr.as_ptr()
        }
        pub unsafe fn raw_cx_no_gc(&self) -> *mut RawJSContext {
            self.ptr.as_ptr()
        }
        pub fn no_gc(&self) -> &NoGC {
            static NO_GC: NoGC = NoGC(());
            &NO_GC
        }
    }

    impl std::ops::Deref for JSContext {
        type Target = NoGC;
        fn deref(&self) -> &NoGC {
            self.no_gc()
        }
    }
    impl std::ops::DerefMut for JSContext {
        fn deref_mut(&mut self) -> &mut NoGC {
            Box::leak(Box::new(NoGC(())))
        }
    }

    impl std::convert::AsMut<JSContext> for JSContext {
        fn as_mut(&mut self) -> &mut JSContext {
            self
        }
    }

    impl From<&mut JSContext> for JSContext {
        fn from(cx: &mut JSContext) -> Self {
            unsafe { JSContext::from_raw_ptr(cx.raw_cx()) }
        }
    }

    impl From<&JSContext> for JSContext {
        fn from(cx: &JSContext) -> Self {
            unsafe { JSContext::from_raw_ptr(cx.raw_cx_no_gc()) }
        }
    }

    pub unsafe fn from_ptr(p: std::ptr::NonNull<RawJSContext>) -> JSContext {
        JSContext { ptr: p }
    }
}

// ── Realm management ────────────────────────────────────────────────────────

#[expect(non_snake_case, reason = "Servo uses JSAPI realm entry points")]
pub mod realms {
    use super::jsapi;
    use std::ptr;

    pub trait IntoJSObject {
        fn into_js_object(self) -> *mut jsapi::JSObject;
    }
    impl IntoJSObject for *mut jsapi::JSObject {
        fn into_js_object(self) -> *mut jsapi::JSObject {
            self
        }
    }
    impl IntoJSObject for ptr::NonNull<jsapi::JSObject> {
        fn into_js_object(self) -> *mut jsapi::JSObject {
            self.as_ptr()
        }
    }
    impl<'a> IntoJSObject for jsapi::Handle<'a, *mut jsapi::JSObject> {
        fn into_js_object(self) -> *mut jsapi::JSObject {
            self.get()
        }
    }

    pub fn AlreadyInRealm(_cx: *mut jsapi::JSContext) -> bool {
        true
    }

    /// Evaluates `script` in the world of the host of the page whose global
    /// object is `page`. The script uses the objects of the page, and the
    /// variables it stores are invisible to the page's own scripts. Returns
    /// `None` when the script failed, with its exception pending.
    #[cfg(not(feature = "v8"))]
    pub fn evaluate_in_host_world(_page: *mut jsapi::JSObject, _script: &str) -> Option<jsapi::JSVal> {
        None
    }
    #[cfg(feature = "v8")]
    pub fn evaluate_in_host_world(
        page: *mut jsapi::JSObject,
        script: &str,
    ) -> Option<jsapi::JSVal> {
        crate::v8_glue::evaluate_in_host_world(page, script)
    }

    #[cfg(not(feature = "v8"))]
    pub fn EnterRealm(_cx: *mut jsapi::JSContext, _obj: *mut jsapi::JSObject) {}
    #[cfg(feature = "v8")]
    pub fn EnterRealm(_cx: *mut jsapi::JSContext, obj: *mut jsapi::JSObject) {
        crate::v8_glue::switch_realm_object(obj);
    }
    #[cfg(not(feature = "v8"))]
    pub fn LeaveRealm(_cx: *mut jsapi::JSContext) {}
    #[cfg(feature = "v8")]
    pub fn LeaveRealm(_cx: *mut jsapi::JSContext) {}

    fn context_token() -> crate::context::JSContext {
        // The stub uses this pointer only as a non-null token, never as storage.
        unsafe { crate::context::JSContext::from_ptr(ptr::NonNull::dangling()) }
    }

    pub struct AutoRealm<'a> {
        cx: crate::context::JSContext,
        _marker: std::marker::PhantomData<&'a ()>,
        #[cfg(feature = "v8")]
        previous_global: Option<usize>,
    }
    impl<'a> AutoRealm<'a> {
        pub fn new<C, O>(_cx: C, obj: O) -> Self
        where
            O: IntoJSObject,
        {
            #[cfg(feature = "v8")]
            let previous_global = crate::v8_glue::enter_realm(obj.into_js_object());
            Self {
                cx: context_token(),
                _marker: std::marker::PhantomData,
                #[cfg(feature = "v8")]
                previous_global,
            }
        }
        pub unsafe fn new_from_handle<T, O>(_cx: T, obj: O) -> Self
        where
            O: IntoJSObject,
        {
            Self::new(_cx, obj)
        }
        pub fn current_realm(&mut self) -> CurrentRealm<'_> {
            CurrentRealm(self.cx, std::marker::PhantomData)
        }
        pub unsafe fn raw_cx(&mut self) -> *mut jsapi::JSContext {
            ptr::null_mut()
        }
        pub fn global_and_reborrow(
            &mut self,
        ) -> (jsapi::HandleObject<'_>, &mut crate::context::JSContext) {
            #[cfg(feature = "v8")]
            let global = crate::v8_glue::current_global_handle();
            #[cfg(not(feature = "v8"))]
            let global = jsapi::HandleObject::null();
            (global, &mut self.cx)
        }
    }
    impl<'a> std::ops::Deref for AutoRealm<'a> {
        type Target = crate::context::JSContext;
        fn deref(&self) -> &crate::context::JSContext {
            &self.cx
        }
    }
    impl<'a> std::ops::DerefMut for AutoRealm<'a> {
        fn deref_mut(&mut self) -> &mut crate::context::JSContext {
            &mut self.cx
        }
    }

    pub struct CurrentRealm<'a>(crate::context::JSContext, std::marker::PhantomData<&'a ()>);
    impl<'a> CurrentRealm<'a> {
        pub unsafe fn new(_cx: *mut jsapi::JSContext) -> Self {
            Self(context_token(), std::marker::PhantomData)
        }
        pub fn assert<T>(_: T) -> Self {
            Self(context_token(), std::marker::PhantomData)
        }
        pub unsafe fn raw_cx(&mut self) -> *mut jsapi::JSContext {
            ptr::null_mut()
        }
        pub unsafe fn raw_cx_no_gc(&self) -> *mut jsapi::JSContext {
            ptr::null_mut()
        }
        pub fn realm(&self) -> std::ptr::NonNull<std::ffi::c_void> {
            #[cfg(feature = "v8")]
            return std::ptr::NonNull::new(crate::v8_glue::current_global_object().cast())
                .expect("CurrentRealm requires an entered global");
            #[cfg(not(feature = "v8"))]
            std::ptr::NonNull::dangling()
        }
        pub fn global(&self) -> jsapi::HandleObject<'static> {
            #[cfg(feature = "v8")]
            {
                crate::v8_glue::current_global_handle()
            }
            #[cfg(not(feature = "v8"))]
            {
                jsapi::HandleObject::null()
            }
        }
    }
    impl<'a> Drop for AutoRealm<'a> {
        fn drop(&mut self) {
            #[cfg(feature = "v8")]
            crate::v8_glue::leave_realm(self.previous_global);
        }
    }
    impl<'a> std::ops::Deref for CurrentRealm<'a> {
        type Target = crate::context::JSContext;
        fn deref(&self) -> &crate::context::JSContext {
            &self.0
        }
    }
    impl<'a> std::ops::DerefMut for CurrentRealm<'a> {
        fn deref_mut(&mut self) -> &mut crate::context::JSContext {
            &mut self.0
        }
    }
    impl<'a> std::convert::AsMut<crate::context::JSContext> for CurrentRealm<'a> {
        fn as_mut(&mut self) -> &mut crate::context::JSContext {
            std::ops::DerefMut::deref_mut(self)
        }
    }
    impl<'a> std::convert::AsMut<crate::context::JSContext> for AutoRealm<'a> {
        fn as_mut(&mut self) -> &mut crate::context::JSContext {
            std::ops::DerefMut::deref_mut(self)
        }
    }

    impl<'a> From<&mut CurrentRealm<'a>> for crate::context::JSContext {
        fn from(realm: &mut CurrentRealm<'a>) -> Self {
            unsafe { crate::context::JSContext::from_raw_ptr(realm.raw_cx()) }
        }
    }

    impl<'a> From<&mut AutoRealm<'a>> for crate::context::JSContext {
        fn from(realm: &mut AutoRealm<'a>) -> Self {
            unsafe { crate::context::JSContext::from_raw_ptr(realm.raw_cx()) }
        }
    }
}

// ── Error handling ──────────────────────────────────────────────────────────

pub mod error {
    use std::borrow::Cow;
    use std::ffi::{CStr, CString};

    /// What `throw_type_error` and `throw_range_error` accept as a message.
    pub trait ErrorMessage {
        fn error_message(&self) -> String;
    }

    impl ErrorMessage for str {
        fn error_message(&self) -> String {
            self.to_string()
        }
    }

    impl ErrorMessage for String {
        fn error_message(&self) -> String {
            self.clone()
        }
    }

    impl ErrorMessage for CStr {
        fn error_message(&self) -> String {
            self.to_string_lossy().into_owned()
        }
    }

    impl ErrorMessage for CString {
        fn error_message(&self) -> String {
            self.to_string_lossy().into_owned()
        }
    }

    impl ErrorMessage for Cow<'_, CStr> {
        fn error_message(&self) -> String {
            self.to_string_lossy().into_owned()
        }
    }

    impl ErrorMessage for Cow<'_, str> {
        fn error_message(&self) -> String {
            self.to_string()
        }
    }

    impl<T: ErrorMessage + ?Sized> ErrorMessage for &T {
        fn error_message(&self) -> String {
            (**self).error_message()
        }
    }

    /// Makes a `RangeError` with the message the pending exception.
    pub fn throw_range_error<C, M>(_cx: C, msg: M)
    where
        M: ErrorMessage,
    {
        crate::v8_glue::throw_error(true, &msg.error_message());
    }

    /// Makes a `TypeError` with the message the pending exception.
    pub fn throw_type_error<C, M>(_cx: C, msg: M)
    where
        M: ErrorMessage,
    {
        crate::v8_glue::throw_error(false, &msg.error_message());
    }
}

// ── Panic ───────────────────────────────────────────────────────────────────

pub mod panic {
    pub fn maybe_resume_unwind() {}
    pub fn wrap_panic(f: &mut dyn FnMut()) {
        f();
    }
}

// ── Conversions ─────────────────────────────────────────────────────────────

pub mod conversions {
    use super::jsapi;

    pub use super::rust::conversions::{FromJSValConvertible, ToJSValConvertible};

    #[derive(Clone, Copy)]
    pub enum ConversionBehavior {
        Default,
        EnforceRange,
        Clamp,
    }
    impl Default for ConversionBehavior {
        fn default() -> Self {
            Self::Default
        }
    }
    pub enum ConversionResult<T> {
        Success(T),
        Failure(std::borrow::Cow<'static, std::ffi::CStr>),
    }
    impl<T> ConversionResult<T> {
        pub fn get_success_value(self) -> Option<T> {
            match self {
                Self::Success(value) => Some(value),
                Self::Failure(_) => None,
            }
        }
    }

    /// A script string handle in any of the forms callers pass.
    pub trait ToJsStringPtr {
        fn to_js_string_ptr(self) -> *mut jsapi::JSString;
    }
    impl ToJsStringPtr for *mut jsapi::JSString {
        fn to_js_string_ptr(self) -> *mut jsapi::JSString {
            self
        }
    }
    impl ToJsStringPtr for *const jsapi::JSString {
        fn to_js_string_ptr(self) -> *mut jsapi::JSString {
            self as *mut jsapi::JSString
        }
    }
    impl ToJsStringPtr for std::ptr::NonNull<jsapi::JSString> {
        fn to_js_string_ptr(self) -> *mut jsapi::JSString {
            self.as_ptr()
        }
    }

    #[cfg(not(feature = "v8"))]
    pub fn jsstr_to_string<C, S>(_cx: C, _s: S) -> String {
        String::new()
    }
    #[cfg(feature = "v8")]
    pub fn jsstr_to_string<C, S: ToJsStringPtr>(_cx: C, s: S) -> String {
        crate::v8_glue::string_text(s.to_js_string_ptr()).unwrap_or_default()
    }
    #[cfg(not(feature = "v8"))]
    pub fn latin1_to_string<C, S>(_cx: C, _s: S) -> String {
        String::new()
    }
    #[cfg(feature = "v8")]
    pub fn latin1_to_string<C, S: ToJsStringPtr>(_cx: C, s: S) -> String {
        crate::v8_glue::string_text(s.to_js_string_ptr()).unwrap_or_default()
    }
    pub struct Utf8Chars {
        ptr: *const u8,
        len: usize,
    }
    impl Utf8Chars {
        pub fn from<S>(_s: S) -> Self {
            Self {
                ptr: std::ptr::null(),
                len: 0,
            }
        }
        pub fn as_ptr(&self) -> *const u8 {
            self.ptr
        }
        pub fn len(&self) -> usize {
            self.len
        }
    }
    #[cfg(not(feature = "v8"))]
    pub unsafe fn ToString(_cx: *mut jsapi::JSContext, _val: jsapi::JSVal) -> String {
        String::new()
    }
    #[cfg(feature = "v8")]
    #[expect(non_snake_case, reason = "Servo calls this conversion by its JSAPI name")]
    pub unsafe fn ToString(_cx: *mut jsapi::JSContext, val: jsapi::JSVal) -> String {
        // SAFETY: the caller supplies a live JS value for the active isolate.
        let string = unsafe { crate::rust::ToString(&(), val) };
        crate::v8_glue::string_text(string).unwrap_or_default()
    }

    pub trait FromJSValConvertibleRc: Sized {
        unsafe fn from_jsval(
            _cx: *mut jsapi::JSContext,
            _value: jsapi::HandleValue,
        ) -> Result<ConversionResult<std::rc::Rc<Self>>, ()>;

        fn safe_from_jsval(
            cx: &mut crate::context::JSContext,
            value: jsapi::HandleValue,
        ) -> Result<ConversionResult<std::rc::Rc<Self>>, ()> {
            unsafe { Self::from_jsval(cx.raw_cx(), value) }
        }
    }

    #[cfg(not(feature = "v8"))]
    macro_rules! primitive_to_jsval {
        ($($ty:ty),* $(,)?) => {
            $( impl ToJSValConvertible for $ty {
                unsafe fn to_jsval(&self, _cx: *mut jsapi::JSContext, mut rval: jsapi::MutableHandleValue) {
                    rval.set(jsapi::JSVal::default());
                }
            } )*
        };
    }
    #[cfg(not(feature = "v8"))]
    primitive_to_jsval!(
        (), bool, f32, f64, i8, i16, i32, i64, isize, u8, u16, u32, u64, usize, String
    );

    #[cfg(not(feature = "v8"))]
    macro_rules! primitive_from_jsval {
        ($($ty:ty => $config:ty),* $(,)?) => {
            $(
                impl FromJSValConvertible for $ty {
                    type Config = $config;
                    unsafe fn from_jsval(_cx: *mut jsapi::JSContext, _val: jsapi::HandleValue, _option: Self::Config) -> Result<ConversionResult<Self>, ()> {
                        Ok(ConversionResult::Success(Default::default()))
                    }
                }
            )*
        };
    }
    #[cfg(not(feature = "v8"))]
    primitive_from_jsval!(
        bool => (),
        f32 => (),
        f64 => (),
        i8 => ConversionBehavior,
        i16 => ConversionBehavior,
        i32 => ConversionBehavior,
        i64 => ConversionBehavior,
        isize => ConversionBehavior,
        u8 => ConversionBehavior,
        u16 => ConversionBehavior,
        u32 => ConversionBehavior,
        u64 => ConversionBehavior,
        usize => ConversionBehavior,
        String => (),
    );

    #[cfg(feature = "v8")]
    mod v8_primitives {
        //! Numbers, booleans and strings converted between Rust and script.
        //! Until these existed, every primitive a DOM getter returned was
        //! `undefined`, and every number or boolean argument arrived as zero or
        //! false.
        use super::jsapi;
        use crate::conversions::{ConversionBehavior, ConversionResult};
        use super::{FromJSValConvertible, ToJSValConvertible};
        use crate::v8_glue;

        fn signed(value: i64) -> jsapi::JSVal {
            match i32::try_from(value) {
                Ok(small) => jsapi::JSVal::from_int32(small),
                Err(_) => crate::jsval::NumberValue(value as f64),
            }
        }

        fn unsigned(value: u64) -> jsapi::JSVal {
            match i32::try_from(value) {
                Ok(small) => jsapi::JSVal::from_int32(small),
                Err(_) => match u32::try_from(value) {
                    Ok(medium) => jsapi::JSVal::from_uint32(medium),
                    Err(_) => crate::jsval::NumberValue(value as f64),
                },
            }
        }

        impl ToJSValConvertible for () {
            unsafe fn to_jsval(
                &self,
                _cx: *mut jsapi::JSContext,
                mut rval: jsapi::MutableHandleValue,
            ) {
                rval.set(jsapi::JSVal::undefined());
            }
        }

        macro_rules! to_jsval_with {
            ($($ty:ty => $convert:expr),* $(,)?) => {
                $(impl ToJSValConvertible for $ty {
                    unsafe fn to_jsval(
                        &self,
                        _cx: *mut jsapi::JSContext,
                        mut rval: jsapi::MutableHandleValue,
                    ) {
                    #[allow(clippy::redundant_closure_call)]
                    rval.set($convert(*self));
                    }
                })*
            };
        }
        impl ToJSValConvertible for f64 {
            unsafe fn to_jsval(&self, _: *mut jsapi::JSContext, mut rval: jsapi::MutableHandleValue) {
                if self.to_bits() != 0 && jsapi::JSVal::needs_double_box(*self)
                    && v8_glue::set_return_double(rval, *self)
                {
                    rval.set(jsapi::JSVal::RETURN_DOUBLE);
                } else {
                    rval.set(crate::jsval::NumberValue(*self));
                }
            }
        }

        to_jsval_with!(
            bool => |value: bool| jsapi::JSVal::from_bool(value),
            f32 => |value: f32| crate::jsval::NumberValue(value as f64),
            i8 => |value: i8| jsapi::JSVal::from_int32(value as i32),
            i16 => |value: i16| jsapi::JSVal::from_int32(value as i32),
            i32 => |value: i32| jsapi::JSVal::from_int32(value),
            i64 => |value: i64| signed(value),
            isize => |value: isize| signed(value as i64),
            u8 => |value: u8| jsapi::JSVal::from_int32(value as i32),
            u16 => |value: u16| jsapi::JSVal::from_int32(value as i32),
            u32 => |value: u32| unsigned(value as u64),
            u64 => |value: u64| unsigned(value),
            usize => |value: usize| unsigned(value as u64),
        );

        impl ToJSValConvertible for String {
            unsafe fn to_jsval(
                &self,
                _cx: *mut jsapi::JSContext,
                rval: jsapi::MutableHandleValue,
            ) {
                v8_glue::set_string(rval, self);
            }
        }

    impl ToJSValConvertible for &str {
            unsafe fn to_jsval(
                &self,
                _cx: *mut jsapi::JSContext,
                rval: jsapi::MutableHandleValue,
            ) {
                v8_glue::set_string(rval, *self);
            }
        }

        /// A script value as a boolean, following ToBoolean.
        fn to_boolean(value: jsapi::HandleValue<'_>) -> bool {
            let value = value.get();
            if value.is_undefined() || value.is_null() {
                return false;
            }
            if value.is_boolean() {
                return value.to_boolean();
            }
            if value.is_number() {
                let number = value.to_number();
                return number != 0.0 && !number.is_nan();
            }
            if value.is_string() {
                return v8_glue::string_len(value.to_string()) != 0;
            }
            if value.native_primitive_index().is_some() {
                // Keep BigInts at full precision: only 0n is falsy. Symbols are always truthy.
                return v8_glue::with_scope(|scope| {
                    crate::bindings_bridge::jsval_to_v8(scope, value)
                        .is_none_or(|primitive| primitive.boolean_value(scope))
                });
            }
            if value.is_object() && v8_glue::isolate_ready() {
                return v8_glue::with_scope(|scope| {
                    v8_glue::object_local(scope, value.to_object())
                        .is_none_or(|object| object.boolean_value(scope))
                });
            }
            true
        }

        /// WebIDL's integer conversion, for each of the three conversion
        /// behaviours. Returns the value as a wide integer, or an error when
        /// `EnforceRange` rejects it.
        fn to_integer(value: f64, behavior: ConversionBehavior, bits: u32, signed_type: bool) -> Result<i128, ()> {
            let span = 1i128 << bits;
            // Clamp and EnforceRange use the ECMAScript safe range for 64-bit types.
            let limit = (1i128 << 53) - 1;
            let min = if signed_type { -(span >> 1).min(limit) } else { 0 };
            let max = if signed_type { (span >> 1) - 1 } else { span - 1 }.min(limit);
            if value.is_nan() {
                return match behavior {
                    ConversionBehavior::EnforceRange => Err(()),
                    _ => Ok(0),
                };
            }
            match behavior {
                ConversionBehavior::EnforceRange => {
                    let truncated = value.trunc();
                    if truncated < min as f64 || truncated > max as f64 {
                        Err(())
                    } else {
                        Ok(truncated as i128)
                    }
                },
                ConversionBehavior::Clamp => Ok(value.clamp(min as f64, max as f64).round_ties_even() as i128),
                ConversionBehavior::Default => {
                    if !value.is_finite() {
                        return Ok(0);
                    }
                    // The final narrowing cast wraps the low bits. Reduce large values
                    // before casting so a saturating float conversion cannot change them.
                    let reduced = if value.abs() < span as f64 { value } else { value % span as f64 };
                    Ok(reduced as i128)
                },
            }
        }

        macro_rules! from_jsval_integer {
            ($($ty:ty),* $(,)?) => {
                $(impl FromJSValConvertible for $ty {
                    type Config = ConversionBehavior;

                    unsafe fn from_jsval(
                        _cx: *mut jsapi::JSContext,
                        value: jsapi::HandleValue,
                        option: Self::Config,
                    ) -> Result<ConversionResult<Self>, ()> {
                        let number = v8_glue::to_number(value.get())?;
                        to_integer(number, option, <$ty>::BITS, <$ty>::MIN != 0)
                            .map(|integer| ConversionResult::Success(integer as $ty))
                            .map_err(|()| v8_glue::throw_error(false, "Integer outside the allowed range"))
                    }
                })*
            };
        }
        from_jsval_integer!(i8, i16, i32, i64, isize, u8, u16, u32, u64, usize);

        impl FromJSValConvertible for f64 {
            type Config = ();
            const FROM_SEQUENCE_NUMBER: Option<fn(f64) -> Self> = Some(std::convert::identity);

            unsafe fn from_jsval(
                _cx: *mut jsapi::JSContext,
                value: jsapi::HandleValue,
                _option: Self::Config,
            ) -> Result<ConversionResult<Self>, ()> {
                Ok(ConversionResult::Success(v8_glue::to_number(value.get())?))
            }
        }

        impl FromJSValConvertible for f32 {
            type Config = ();

            unsafe fn from_jsval(
                _cx: *mut jsapi::JSContext,
                value: jsapi::HandleValue,
                _option: Self::Config,
            ) -> Result<ConversionResult<Self>, ()> {
                Ok(ConversionResult::Success(v8_glue::to_number(value.get())? as f32))
            }
        }

        impl FromJSValConvertible for bool {
            type Config = ();

            unsafe fn from_jsval(
                _cx: *mut jsapi::JSContext,
                value: jsapi::HandleValue,
                _option: Self::Config,
            ) -> Result<ConversionResult<Self>, ()> {
                Ok(ConversionResult::Success(to_boolean(value)))
            }
        }

        impl FromJSValConvertible for String {
            type Config = ();

            unsafe fn from_jsval(
                _cx: *mut jsapi::JSContext,
                value: jsapi::HandleValue,
                _option: Self::Config,
            ) -> Result<ConversionResult<Self>, ()> {
                // SAFETY: the caller keeps the handle live during conversion.
                let string = unsafe { crate::rust::ToString(&(), value) };
                if string.is_null() {
                    return Err(());
                }
                Ok(ConversionResult::Success(
                    v8_glue::string_text(string).unwrap_or_default(),
                ))
            }
        }
    }

    #[cfg(not(feature = "v8"))]
    impl ToJSValConvertible for &str {
        unsafe fn to_jsval(&self, _cx: *mut jsapi::JSContext, mut rval: jsapi::MutableHandleValue) {
            rval.set(jsapi::JSVal::default());
        }
    }

    impl ToJSValConvertible for *mut jsapi::JSObject {
        unsafe fn to_jsval(&self, _cx: *mut jsapi::JSContext, mut rval: jsapi::MutableHandleValue) {
            rval.set(crate::jsval::ObjectOrNullValue(*self));
        }
    }

    impl ToJSValConvertible for jsapi::JSVal {
        unsafe fn to_jsval(&self, _cx: *mut jsapi::JSContext, mut rval: jsapi::MutableHandleValue) {
            rval.set(*self);
        }
    }

    impl ToJSValConvertible for std::ptr::NonNull<jsapi::JSObject> {
        unsafe fn to_jsval(&self, _cx: *mut jsapi::JSContext, mut rval: jsapi::MutableHandleValue) {
            rval.set(jsapi::JSVal::from_object(self.as_ptr()));
        }
    }

    impl ToJSValConvertible for jsapi::Handle<'_, *mut jsapi::JSObject> {
        unsafe fn to_jsval(&self, _cx: *mut jsapi::JSContext, mut rval: jsapi::MutableHandleValue) {
            rval.set(jsapi::JSVal::from_object(self.get()));
        }
    }
    impl ToJSValConvertible for jsapi::Handle<'_, jsapi::JSVal> {
        unsafe fn to_jsval(&self, _cx: *mut jsapi::JSContext, mut rval: jsapi::MutableHandleValue) {
            rval.set(self.get());
        }
    }
    impl<T: ToJSValConvertible> ToJSValConvertible for [T] {
        unsafe fn to_jsval(&self, cx: *mut jsapi::JSContext, rval: jsapi::MutableHandleValue) {
            crate::v8_glue::set_sequence(rval, self.iter(), |item, slot| {
                // SAFETY: forward the caller's context and the exclusive member slot.
                unsafe { item.to_jsval(cx, jsapi::MutableHandle::from_raw(&raw mut *slot)) }
            });
        }
    }
    impl<T: ToJSValConvertible> ToJSValConvertible for Vec<T> {
        unsafe fn to_jsval(&self, cx: *mut jsapi::JSContext, rval: jsapi::MutableHandleValue) {
            unsafe { <[T]>::to_jsval(self, cx, rval) }
        }
    }
    impl<T: ToJSValConvertible> ToJSValConvertible for Box<T> {
        unsafe fn to_jsval(&self, cx: *mut jsapi::JSContext, rval: jsapi::MutableHandleValue) {
            unsafe { (**self).to_jsval(cx, rval) }
        }
    }

    impl<T: ToJSValConvertible> ToJSValConvertible for Option<T> {
        unsafe fn to_jsval(&self, cx: *mut jsapi::JSContext, mut rval: jsapi::MutableHandleValue) {
            match self {
                Some(value) => unsafe { value.to_jsval(cx, rval) },
                None => rval.set(jsapi::JSVal::null()),
            }
        }
    }
    impl<T: ToJSValConvertible> ToJSValConvertible for &T {
        unsafe fn to_jsval(&self, cx: *mut jsapi::JSContext, rval: jsapi::MutableHandleValue) {
            unsafe { (*self).to_jsval(cx, rval) }
        }
    }
    impl<T: ToJSValConvertible> ToJSValConvertible for std::rc::Rc<T> {
        unsafe fn to_jsval(&self, cx: *mut jsapi::JSContext, rval: jsapi::MutableHandleValue) {
            unsafe { self.as_ref().to_jsval(cx, rval) }
        }
    }
    impl<T: ToJSValConvertible> ToJSValConvertible for crate::gc::RootedGuard<'_, T> {
        unsafe fn to_jsval(&self, cx: *mut jsapi::JSContext, rval: jsapi::MutableHandleValue) {
            unsafe { std::ops::Deref::deref(self).to_jsval(cx, rval) }
        }
    }
    #[cfg(not(feature = "v8"))]
    impl<T> FromJSValConvertible for Vec<T>
    where
        T: FromJSValConvertible,
    {
        type Config = T::Config;
        unsafe fn from_jsval(
            _cx: *mut jsapi::JSContext,
            _val: jsapi::HandleValue,
            _option: Self::Config,
        ) -> Result<ConversionResult<Self>, ()> {
            Ok(ConversionResult::Failure(c"Sequence conversion requires V8".into()))
        }
    }
    impl<T> FromJSValConvertible for Option<T>
    where
        T: FromJSValConvertible,
    {
        type Config = T::Config;
        unsafe fn from_jsval(
            cx: *mut jsapi::JSContext,
            val: jsapi::HandleValue,
            option: Self::Config,
        ) -> Result<ConversionResult<Self>, ()> {
            if val.get().is_null_or_undefined() {
                return Ok(ConversionResult::Success(None));
            }
            match unsafe { T::from_jsval(cx, val, option) }? {
                ConversionResult::Success(value) => Ok(ConversionResult::Success(Some(value))),
                ConversionResult::Failure(message) => Ok(ConversionResult::Failure(message)),
            }
        }
    }
    impl<T: FromJSValConvertibleRc> FromJSValConvertible for std::rc::Rc<T> {
        type Config = ();
        unsafe fn from_jsval(
            _cx: *mut jsapi::JSContext,
            _val: jsapi::HandleValue,
            _option: Self::Config,
        ) -> Result<ConversionResult<Self>, ()> {
            unsafe { T::from_jsval(_cx, _val) }
        }
    }
    impl FromJSValConvertible for jsapi::JSVal {
        type Config = ();
        unsafe fn from_jsval(
            _cx: *mut jsapi::JSContext,
            val: jsapi::HandleValue,
            _option: Self::Config,
        ) -> Result<ConversionResult<Self>, ()> {
            Ok(ConversionResult::Success(val.get()))
        }
    }
    impl ToJSValConvertible for jsapi::Heap<jsapi::JSVal> {
        unsafe fn to_jsval(&self, _cx: *mut jsapi::JSContext, mut rval: jsapi::MutableHandleValue) {
            rval.set(self.get());
        }
    }
    impl ToJSValConvertible for jsapi::Heap<*mut jsapi::JSObject> {
        unsafe fn to_jsval(&self, _cx: *mut jsapi::JSContext, mut rval: jsapi::MutableHandleValue) {
            let object = self.get();
            rval.set(if object.is_null() { jsapi::JSVal::null() } else { jsapi::JSVal::from_object(object) });
        }
    }
    impl FromJSValConvertible for *mut jsapi::JSObject {
        type Config = ();
        unsafe fn from_jsval(
            _cx: *mut jsapi::JSContext,
            val: jsapi::HandleValue,
            _option: (),
        ) -> Result<ConversionResult<Self>, ()> {
            let value = val.get();
            Ok(if value.is_object() {
                ConversionResult::Success(value.to_object())
            } else {
                ConversionResult::Failure(c"Expected an object".into())
            })
        }
    }
    impl<T, O> FromJSValConvertible for super::typedarray::TypedArray<T, O>
    where
        T: super::typedarray::TypedArrayElement,
    {
        type Config = ();
        unsafe fn from_jsval(
            _cx: *mut jsapi::JSContext,
            val: jsapi::HandleValue,
            _option: (),
        ) -> Result<ConversionResult<Self>, ()> {
            Ok(match Self::from(val.get().to_object()) {
                Ok(array) => ConversionResult::Success(array),
                Err(()) => ConversionResult::Failure(c"Expected a typed array".into()),
            })
        }
    }
}

// ── JSVal ───────────────────────────────────────────────────────────────────

#[expect(non_snake_case, non_upper_case_globals, reason = "Match generated JS value constructors and constants")]
pub mod jsval {
    pub use super::conversions;

    pub type JSVal = super::jsapi::JSVal;

    pub const UndefinedValue: fn() -> JSVal = || JSVal::undefined();
    pub const NullValue: fn() -> JSVal = || JSVal::null();
    pub const TrueValue: fn() -> JSVal = || JSVal::from_bool(true);
    pub const FalseValue: fn() -> JSVal = || JSVal::from_bool(false);
    pub fn ObjectValue(obj: *const super::jsapi::JSObject) -> JSVal {
        JSVal::from_object(obj)
    }
    pub fn ObjectOrNullValue(obj: *const super::jsapi::JSObject) -> JSVal {
        if obj.is_null() {
            JSVal::null()
        } else {
            JSVal::from_object(obj)
        }
    }
    pub fn PrivateValue(p: *const std::ffi::c_void) -> JSVal {
        JSVal::from_private(p)
    }
    pub fn BooleanValue(b: bool) -> JSVal {
        JSVal::from_bool(b)
    }
    thread_local! {
        static BOXED_DOUBLES: std::cell::RefCell<indexmap::IndexSet<u64>> =
            std::cell::RefCell::new(indexmap::IndexSet::new());
    }

    pub(crate) fn box_double(bits: u64) -> usize {
        BOXED_DOUBLES.with_borrow_mut(|pool| pool.insert_full(bits).0)
    }

    pub(crate) fn unbox_double(index: usize) -> f64 {
        BOXED_DOUBLES.with_borrow(|pool| f64::from_bits(pool[index]))
    }

    #[cfg(feature = "v8")]
    #[test]
    fn native_double_results_do_not_intern_return_values() {
        use crate::{bindings_bridge, conversions::ToJSValConvertible, jsapi, v8_glue};
        use std::ptr;

        const VALUES: [f64; 10] = [
            f64::from_bits(1), f64::from_bits(0x0aff_ffff_ffff_ffff), f64::MIN_POSITIVE,
            -0.0, 0.0, -2.5, 42.0, f64::NEG_INFINITY, f64::INFINITY, f64::NAN,
        ];
        unsafe extern "C" fn numbers(cx: *mut jsapi::JSContext, argc: u32, vp: *mut JSVal) -> bool {
            unsafe {
                let out = jsapi::MutableHandle::from_raw(vp);
                if argc == 0 {
                    VALUES.to_jsval(cx, out);
                } else {
                    VALUES[(*vp.add(2)).to_int32() as usize].to_jsval(cx, out);
                }
            }
            true
        }
        let global = v8_glue::create_dom_global(ptr::null_mut(), ptr::null_mut(), ptr::null_mut());
        let function = v8_glue::with_scope(|scope| {
            bindings_bridge::create_function(scope, "numbers", numbers, None, 0, false).unwrap()
        });
        assert!(v8_glue::set_property(global, "numbers", JSVal::from_object(function)));
        let before = BOXED_DOUBLES.with_borrow(|pool| pool.len());
        let result = v8_glue::evaluate_to_string(r#"(() => {
            const a = numbers(), b = numbers();
            const expected = [Number.MIN_VALUE, (2 - Number.EPSILON) * 2**-848, 2**-1022,
                              -0, 0, -2.5, 42, -Infinity, Infinity, NaN];
            return Array.isArray(a) && a !== b && a.length === expected.length &&
                expected.every((x, i) => Object.is(x, a[i]) && Object.is(x, numbers(i)));
        })()"#);
        assert_eq!(result.as_deref(), Some("true"));
        assert_eq!(BOXED_DOUBLES.with_borrow(|pool| pool.len()), before);

        let mut outer = JSVal::undefined();
        let mut saved = JSVal::undefined();
        v8_glue::with_return_slot(&raw mut outer, || unsafe {
            VALUES[0].to_jsval(ptr::null_mut(), jsapi::MutableHandle::from_raw(&raw mut saved));
            VALUES[1].to_jsval(ptr::null_mut(), jsapi::MutableHandle::from_raw(&raw mut outer));
            let nested = v8_glue::evaluate_to_string("numbers()[0] === Number.MIN_VALUE");
            assert_eq!(nested.as_deref(), Some("true"));
            assert_eq!(outer.to_number(), VALUES[1]);
        });
        assert_eq!(saved.to_number(), VALUES[0]);
        assert_eq!(BOXED_DOUBLES.with_borrow(|pool| pool.len()), before + 1);
    }

    pub fn DoubleValue(d: f64) -> JSVal {
        if d.to_bits() != (-0.0f64).to_bits() && d == (d as i32 as f64)
        {
            JSVal::from_int32(d as i32)
        } else {
            JSVal::from_double(d)
        }
    }

    #[test]
    fn doubles_preserve_bits_across_every_tag_and_do_not_alias_pointers() {
        for tag in 0..=255_u64 {
            for bits in [tag << 56, (tag << 56) | 1, (tag << 56) | 0x00ff_ffff_ffff_ffff] {
                let value = DoubleValue(f64::from_bits(bits));
                assert!(value.is_number());
                assert_eq!(value.to_number().to_bits(), bits);
                assert!(value.to_private().is_null());
            }
        }
        assert!(!PrivateValue(std::ptr::null()).is_number());
        let before = BOXED_DOUBLES.with_borrow(|pool| pool.len());
        for i in 0..10000 {
            assert_eq!(DoubleValue(i as f64 + 0.25).to_number(), i as f64 + 0.25);
        }
        assert_eq!(BOXED_DOUBLES.with_borrow(|pool| pool.len()), before);
    }
    pub fn Int32Value(i: i32) -> JSVal {
        JSVal::from_int32(i)
    }
    pub fn UInt32Value(u: u32) -> JSVal {
        JSVal::from_uint32(u)
    }
    pub trait ToStringPtr {
        fn to_string_ptr(self) -> *mut super::jsapi::JSString;
    }

    impl ToStringPtr for *mut super::jsapi::JSString {
        fn to_string_ptr(self) -> *mut super::jsapi::JSString {
            self
        }
    }

    impl ToStringPtr for *const super::jsapi::JSString {
        fn to_string_ptr(self) -> *mut super::jsapi::JSString {
            self as *mut super::jsapi::JSString
        }
    }

    impl ToStringPtr for &super::jsapi::JSString {
        fn to_string_ptr(self) -> *mut super::jsapi::JSString {
            self as *const super::jsapi::JSString as *mut super::jsapi::JSString
        }
    }

    pub fn StringValue<S: ToStringPtr>(s: S) -> JSVal {
        JSVal::from_string(s.to_string_ptr())
    }
    /// Convert any integer-like index to u32 for JS_GetElement etc.
    /// Uses a trait object approach since i32/u32/usize don't share a common Into<u32>.
    pub trait ToArrayIndex {
        fn to_array_index(self) -> u32;
    }
    impl ToArrayIndex for i32 {
        fn to_array_index(self) -> u32 {
            self as u32
        }
    }
    impl ToArrayIndex for u32 {
        fn to_array_index(self) -> u32 {
            self
        }
    }
    impl ToArrayIndex for usize {
        fn to_array_index(self) -> u32 {
            self as u32
        }
    }
    pub fn index_to_u32<I: ToArrayIndex>(index: I) -> u32 {
        index.to_array_index()
    }

    pub fn NumberValue(n: f64) -> JSVal {
        DoubleValue(n)
    }

    pub mod glue {
        pub fn IsWrapper(_obj: *mut super::super::jsapi::JSObject) -> bool {
            false
        }
    }
}

// ── Typed arrays ────────────────────────────────────────────────────────────

pub mod typedarray {
    use super::conversions::ToJSValConvertible;
    use super::jsapi;
    use std::marker::PhantomData;

    #[cfg(feature = "v8")]
    mod bytes;
    #[cfg(feature = "v8")]
    pub use bytes::AllowSharedUint8Array;

    fn elements_to_bytes<T: Copy>(values: &[T]) -> &[u8] {
        let len = std::mem::size_of_val(values);
        // SAFETY: a slice of Copy primitives may be viewed as its initialized byte representation.
        unsafe { std::slice::from_raw_parts(values.as_ptr() as *const u8, len) }
    }

    fn bytes_to_elements<T: Copy>(bytes: &[u8]) -> Vec<T> {
        let size = std::mem::size_of::<T>();
        if size == 0 || bytes.len() % size != 0 {
            return Vec::new();
        }
        bytes
            .chunks_exact(size)
            .map(|chunk| {
                // SAFETY: chunk has exactly size_of::<T>() bytes; read_unaligned accepts unaligned input.
                unsafe { std::ptr::read_unaligned(chunk.as_ptr() as *const T) }
            })
            .collect()
    }

    macro_rules! typed_array_element {
        ($t:ident, $element:ty, $array_type:expr) => {
            pub struct $t;
            impl TypedArrayElement for $t {
                type Element = $element;
                fn array_type() -> jsapi::Type {
                    $array_type
                }
            }
            impl TypedArrayElementCreator for $t {}
            unsafe impl super::gc::Traceable for $t {}
        };
    }

    typed_array_element!(Uint8, u8, jsapi::Type::Uint8);
    typed_array_element!(Uint16, u16, jsapi::Type::Uint16);
    typed_array_element!(Uint32, u32, jsapi::Type::Uint32);
    typed_array_element!(Int8, i8, jsapi::Type::Int8);
    typed_array_element!(Int16, i16, jsapi::Type::Int16);
    typed_array_element!(Int32, i32, jsapi::Type::Int32);
    typed_array_element!(Float32, f32, jsapi::Type::Float32);
    typed_array_element!(Float64, f64, jsapi::Type::Float64);
    typed_array_element!(ClampedU8, u8, jsapi::Type::Uint8Clamped);
    pub struct ArrayBufferU8;
    impl TypedArrayElement for ArrayBufferU8 {
        type Element = u8;
        const IS_BUFFER: bool = true;
        fn array_type() -> jsapi::Type { jsapi::Type::Uint8 }
    }
    impl TypedArrayElementCreator for ArrayBufferU8 {}
    unsafe impl super::gc::Traceable for ArrayBufferU8 {}
    typed_array_element!(ArrayBufferViewU8, u8, jsapi::Type::Uint8);

    macro_rules! array_alias {
        ($arr:ident, $heap_arr:ident, $elem:ty) => {
            pub type $arr = TypedArray<$elem, *mut jsapi::JSObject>;
            pub type $heap_arr = TypedArray<$elem, Box<jsapi::Heap<*mut jsapi::JSObject>>>;
        };
    }

    array_alias!(Uint8ClampedArray, HeapUint8ClampedArray, ClampedU8);
    array_alias!(Uint8Array, HeapUint8Array, Uint8);
    array_alias!(Int8Array, HeapInt8Array, Int8);
    array_alias!(Uint16Array, HeapUint16Array, Uint16);
    array_alias!(Int16Array, HeapInt16Array, Int16);
    array_alias!(Uint32Array, HeapUint32Array, Uint32);
    array_alias!(Int32Array, HeapInt32Array, Int32);
    array_alias!(Float32Array, HeapFloat32Array, Float32);
    array_alias!(Float64Array, HeapFloat64Array, Float64);
    array_alias!(ArrayBuffer, HeapArrayBuffer, ArrayBufferU8);
    array_alias!(ArrayBufferView, HeapArrayBufferView, ArrayBufferViewU8);
    impl jsapi::Type {
        pub fn byte_size(&self) -> Option<usize> {
            match self {
                jsapi::Type::Int8 | jsapi::Type::Uint8 | jsapi::Type::Uint8Clamped => Some(1),
                jsapi::Type::Int16 | jsapi::Type::Uint16 | jsapi::Type::Float16 => Some(2),
                jsapi::Type::Int32 | jsapi::Type::Uint32 | jsapi::Type::Float32 => Some(4),
                jsapi::Type::Float64 | jsapi::Type::BigInt64 | jsapi::Type::BigUint64 => Some(8),
                jsapi::Type::Int64 | jsapi::Type::Simd128 | jsapi::Type::MaxTypedArrayViewType => {
                    None
                },
            }
        }
    }
    pub struct TypedArray<T: TypedArrayElement, O = *mut jsapi::JSObject> {
        object: *mut jsapi::JSObject,
        data: Vec<T::Element>,
        _phantom: PhantomData<O>,
    }
    impl<T: TypedArrayElement, O> TypedArray<T, O> {
        pub fn from(obj: *mut jsapi::JSObject) -> Result<Self, ()> {
            #[cfg(feature = "v8")]
            let data = if T::array_type() == jsapi::Type::Uint8Clamped {
                bytes::clamped_length(obj).ok_or(())?;
                Vec::new()
            } else {
                bytes_to_elements(&crate::v8_glue::array_view_bytes(obj))
            };
            #[cfg(not(feature = "v8"))]
            let data = Vec::new();
            Ok(Self {
                object: obj,
                data,
                _phantom: PhantomData,
            })
        }
        pub fn create<C, R>(_cx: C, with: CreateWith<'_, T::Element>, rval: R) -> Result<(), ()>
        where
            R: jsapi::SetJsapiObjectOut,
        {
            #[cfg(feature = "v8")]
            {
                if T::IS_BUFFER {
                    let object = match with {
                        CreateWith::Slice(values) => crate::v8_glue::new_array_buffer_with_bytes(elements_to_bytes(values)),
                        CreateWith::Length(len) => crate::v8_glue::new_array_buffer(len),
                    };
                    if object.is_null() { return Err(()); }
                    rval.set_jsapi_object_out(object);
                    return Ok(());
                }
                if T::array_type() == jsapi::Type::Uint8Clamped {
                    let object = match with {
                        CreateWith::Slice(values) => bytes::new_clamped(values.len(), Some(elements_to_bytes(values)))?,
                        CreateWith::Length(len) => bytes::new_clamped(len, None)?,
                    };
                    rval.set_jsapi_object_out(object);
                    return Ok(());
                }
                let obj = match with {
                    CreateWith::Slice(values) => crate::v8_glue::new_typed_array_from_bytes(
                        elements_to_bytes(values),
                        T::array_type(),
                    ),
                    CreateWith::Length(len) => {
                        let byte_len = len.saturating_mul(std::mem::size_of::<T::Element>());
                        crate::v8_glue::new_typed_array_from_bytes(
                            &vec![0; byte_len],
                            T::array_type(),
                        )
                    },
                };
                if obj.is_null() {
                    Err(())
                } else {
                    rval.set_jsapi_object_out(obj);
                    Ok(())
                }
            }
            #[cfg(not(feature = "v8"))]
            {
                let _ = (with, &rval);
                Ok(())
            }
        }
        pub fn underlying_object(&self) -> *const *mut jsapi::JSObject {
            &self.object
        }
        pub fn object_ref(&self) -> &*mut jsapi::JSObject {
            &self.object
        }
        pub fn object(&self) -> *mut jsapi::JSObject {
            self.object
        }
        pub fn len(&self) -> usize {
            #[cfg(feature = "v8")]
            if T::array_type() == jsapi::Type::Uint8Clamped {
                return bytes::clamped_length(self.object).unwrap_or(0);
            }
            self.data.len()
        }
        pub fn as_slice(&self) -> &[T::Element] {
            &self.data
        }
        pub fn as_mut_slice(&mut self) -> &mut [T::Element] {
            &mut self.data
        }
        pub fn update(&mut self, value: &[T::Element]) {
            self.data.clear();
            self.data.extend_from_slice(value);
        }
        pub fn to_vec(&self) -> Vec<T::Element>
        where
            T::Element: Clone,
        {
            self.data.clone()
        }
        pub fn get_array_type(&self) -> jsapi::Type {
            T::array_type()
        }
    }
    impl<T: TypedArrayElement, O> ToJSValConvertible for TypedArray<T, O> {
        unsafe fn to_jsval(&self, _cx: *mut jsapi::JSContext, mut rval: jsapi::MutableHandleValue) {
            rval.set(jsapi::JSVal::from_object(self.object));
        }
    }
    pub trait TypedArrayElement {
        type Element: Copy;
        const IS_BUFFER: bool = false;
        fn array_type() -> jsapi::Type;
    }
    pub trait TypedArrayElementCreator: TypedArrayElement {}
    pub enum CreateWith<'a, T> {
        Slice(&'a [T]),
        Length(usize),
    }
}

// ── Misc modules ────────────────────────────────────────────────────────────

#[expect(non_snake_case, reason = "Match JSAPI property ID fields and constructors")]
pub mod jsid {
    #[derive(Copy, Clone)]
    pub struct SymbolId {
        pub asBits_: u64,
    }
    #[derive(Copy, Clone)]
    pub struct StringId {
        pub ptr: *mut super::jsapi::JSString,
    }

    pub trait ToStringIdPtr {
        fn to_string_id_ptr(self) -> *mut super::jsapi::JSString;
    }

    impl ToStringIdPtr for *mut super::jsapi::JSString {
        fn to_string_id_ptr(self) -> *mut super::jsapi::JSString {
            self
        }
    }

    impl ToStringIdPtr for *const super::jsapi::JSString {
        fn to_string_id_ptr(self) -> *mut super::jsapi::JSString {
            self as *mut super::jsapi::JSString
        }
    }

    pub fn SymbolId(_value: super::jsapi::JSVal) -> super::jsapi::jsid {
        super::jsapi::jsid(0)
    }
    pub fn StringId<S: ToStringIdPtr>(value: S) -> StringId {
        StringId {
            ptr: value.to_string_id_ptr(),
        }
    }
}
impl<'a> From<jsapi::Handle<'a, jsid::StringId>> for jsapi::jsid {
    fn from(handle: jsapi::Handle<'a, jsid::StringId>) -> Self {
        jsapi::jsid::from_string(handle.get().ptr)
    }
}

pub mod realm {
    pub use super::realms::*;
}

pub mod record {
    pub struct JsRecord;
}
pub mod guard {
    pub struct CustomAutoRooter;
}
pub mod finalize {
    use super::jsapi;
    pub type FinalizationRegistryObject = *mut jsapi::JSObject;
}
pub mod weakref {
    use super::jsapi;
    pub type WeakRefObject = *mut jsapi::JSObject;
}
pub mod interface {
    pub struct JsInterface;
}
pub mod constructor {
    pub struct JsConstructor;
}

pub const JSCLASS_GLOBAL_SLOT_COUNT: u32 = 4;
pub const JSCLASS_IS_DOMJSCLASS: u32 = 1 << 4;
pub const JSCLASS_IS_GLOBAL: u32 = 1 << 5;
pub const JSCLASS_IS_PROXY: u32 = 1 << 3;
pub const JSCLASS_RESERVED_SLOTS_MASK: u32 = 0xff << 8;
pub const JSCLASS_USERBIT1: u32 = 1 << 14;
#[cfg(not(feature = "v8"))]
pub fn JS_CALLEE<C>(_cx: C, _vp: *mut jsapi::JSVal) -> jsapi::JSVal {
    jsapi::JSVal::default()
}
#[cfg(feature = "v8")]
#[expect(non_snake_case, reason = "Generated callbacks use JS_CALLEE")]
pub fn JS_CALLEE<C>(_cx: C, vp: *mut jsapi::JSVal) -> jsapi::JSVal {
    // vp[0] holds the callee while a native runs.
    unsafe { *vp }
}

pub mod js {
    pub use crate::{
        JS_CALLEE, JSCLASS_IS_DOMJSCLASS, JSCLASS_IS_GLOBAL, JSCLASS_RESERVED_SLOTS_MASK,
    };
}
