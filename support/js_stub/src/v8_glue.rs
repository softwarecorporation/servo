//! Real V8-backed implementations for glue stubs and wrappers.
//!
//! Opaque handles index thread-local object and string stores. Zero means none.

#![cfg(feature = "v8")]

use crate::jsapi;
use rustc_hash::FxHashMap;
use rusty_v8 as v8;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ptr;
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Mutex, OnceLock};

mod indexed;
pub mod observable;
mod strings;
pub mod unscopables;
pub mod window_properties;
pub use strings::{
    byte_string, has_latin1_chars, intern_utf16, latin1_chars_and_len, linear_string_char_at,
    string_len, string_text, two_byte_chars_and_len,
};
pub(crate) use strings::{store_string, string_value};

fn proxy_handler_extras() -> &'static Mutex<HashMap<usize, usize>> {
    static EXTRAS: OnceLock<Mutex<HashMap<usize, usize>>> = OnceLock::new();
    EXTRAS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Proxy object handle pointer → its handler's extra, which for a DOM proxy is
/// its `DOMClass`. Object handles are never reused, so one table serves every
/// thread: the style and layout threads read a `Document`'s class, and a
/// `Document` is a proxy.
fn proxy_object_extras() -> &'static Mutex<HashMap<usize, usize>> {
    static EXTRAS: OnceLock<Mutex<HashMap<usize, usize>>> = OnceLock::new();
    EXTRAS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn last_proxy_handler_extra() -> &'static Mutex<Option<usize>> {
    static EXTRA: OnceLock<Mutex<Option<usize>>> = OnceLock::new();
    EXTRA.get_or_init(|| Mutex::new(None))
}

mod buffers;
pub use buffers::*;
pub mod frozen;
pub mod iterator;
pub mod record;
pub mod stream_buffers;
pub mod json;
pub mod promises;

// ── Thread-local handle stores ─────────────────────────────────────────────

const INLINE_SLOT_COUNT: usize = 2;

struct ObjectRecord {
    // Native-only nodes need a stable identity and slots, but no JS heap object
    // until a binding actually returns the node to script.
    object: Option<v8::Global<v8::Object>>,
    realm: *mut jsapi::JSObject,
    prototype: *mut jsapi::JSObject,
    // DOM wrappers use slot zero for the native object and one for weak references.
    slots: [jsapi::JSVal; INLINE_SLOT_COUNT],
}

// Only the identities and their static classes outlive a script thread. Layout
// can read a class on another thread, but V8 roots stay on their owning thread.
type ClassSlot = AtomicPtr<jsapi::JSClass>;
const SLOTS: usize = 4096 / size_of::<ClassSlot>();

#[repr(C, align(4096))]
struct Identities([ClassSlot; SLOTS]);

fn class_pages() -> &'static Mutex<FxHashMap<usize, &'static Identities>> {
    static PAGES: OnceLock<Mutex<FxHashMap<usize, &'static Identities>>> = OnceLock::new();
    PAGES.get_or_init(Default::default)
}

impl Identities {
    fn new() -> &'static Self {
        let page = Box::leak(Box::new(Self([const {
            AtomicPtr::new(ptr::from_ref(&jsapi::ProxyClass).cast_mut())
        }; SLOTS])));
        class_pages().lock().unwrap().insert(page.key(), page);
        page
    }

    fn key(&self) -> usize {
        self.0.as_ptr().addr() / size_of::<Self>()
    }

    fn index(address: usize) -> Option<usize> {
        address.is_multiple_of(size_of::<ClassSlot>())
            .then_some(address % size_of::<Self>() / size_of::<ClassSlot>())
    }

    // A handle can also be a stack result or an unknown pointer. Resolve the
    // containing page first and never dereference the supplied address.
    fn slot(obj: *mut jsapi::JSObject) -> Option<&'static ClassSlot> {
        thread_local! {
            static RECENT: std::cell::Cell<[Option<&'static Identities>; 2]> =
                const { std::cell::Cell::new([None; 2]) };
        }
        let address = ptr::NonNull::new(obj)?.addr().get();
        let index = Self::index(address)?;
        let key = address / size_of::<Self>();
        let [last, previous] = RECENT.get();
        let page = if let Some(page) = last.filter(|p| p.key() == key) {
            page
        } else if let Some(page) = previous.filter(|p| p.key() == key) {
            page
        } else {
            let page = *class_pages().lock().ok()?.get(&key)?;
            RECENT.set([Some(page), last]);
            page
        };
        page.0.get(index)
    }
}

fn register_class(obj: *mut jsapi::JSObject, class: *const jsapi::JSClass) {
    Identities::slot(obj)
        .expect("class registration requires a permanent handle")
        .store(class.cast_mut(), Ordering::Release);
}

#[derive(Default)]
struct ObjectRecords {
    unused: &'static [ClassSlot],
    pages: FxHashMap<usize, Vec<ObjectRecord>>,
    // Native calls use their stack return slot as a temporary identity.
    temporary: FxHashMap<usize, ObjectRecord>,
}

impl ObjectRecords {
    fn push(&mut self, record: ObjectRecord, class: *const jsapi::JSClass) -> *mut jsapi::JSObject {
        if self.unused.is_empty() {
            let page = Identities::new();
            self.unused = &page.0;
            self.pages.insert(page.key(), Vec::with_capacity(SLOTS));
        }
        let (slot, rest) = self.unused.split_first().unwrap();
        self.unused = rest;
        let handle = ptr::from_ref(slot);
        let key = handle.addr() / size_of::<Identities>();
        let page = self.pages.get_mut(&key).unwrap();
        page.push(record);
        if !class.is_null() {
            slot.store(class.cast_mut(), Ordering::Release);
        }
        handle.cast_mut().cast()
    }

    fn get(&self, key: &usize) -> Option<&ObjectRecord> {
        if let Some(page) = self.pages.get(&(key / size_of::<Identities>())) {
            page.get(Identities::index(*key)?)
        } else {
            self.temporary.get(key)
        }
    }

    fn get_mut(&mut self, key: &usize) -> Option<&mut ObjectRecord> {
        if let Some(page) = self.pages.get_mut(&(key / size_of::<Identities>())) {
            page.get_mut(Identities::index(*key)?)
        } else {
            self.temporary.get_mut(key)
        }
    }
}

thread_local! {
    /// Current realm's V8 context ID (index into super::V8_CONTEXTS).
    pub(crate) static GLOBAL_ID: RefCell<Option<usize>> = const { RefCell::new(None) };

    pub(crate) static CURRENT_GLOBAL_HANDLE: RefCell<Option<usize>> = const { RefCell::new(None) };

    /// Stable `*mut JSObject` slot for `HandleObject` construction from the current realm.
    pub(crate) static CURRENT_GLOBAL_PTR: RefCell<*mut jsapi::JSObject> =
        const { RefCell::new(ptr::null_mut()) };

    /// Native metadata is available even before the first JavaScript access.
    static OBJECT_MAP: RefCell<ObjectRecords> = RefCell::default();

    /// (V8 identity hash, collision index) → canonical handle. Only permanent,
    /// rooted objects are registered, so a missing index ends the probe.
    static HANDLE_BY_V8_OBJECT: RefCell<FxHashMap<(i32, u32), *mut jsapi::JSObject>> = RefCell::default();

    /// Each realm, by the handle of its global.
    pub(crate) static REALMS: RefCell<HashMap<usize, Realm>> = RefCell::new(HashMap::new());

    /// The realm that is entered, by its key.
    pub(crate) static CURRENT_REALM: RefCell<Option<usize>> = const { RefCell::new(None) };

    /// What each `enter_realm` that has not been left saves, by the number it
    /// returns: the global handle and the realm that were current before it.
    static SAVED_REALMS: RefCell<Vec<(Option<usize>, Option<usize>)>> = RefCell::new(Vec::new());


    /// Function handle pointer → backing function object handle.
    pub(crate) static FUNCTION_OBJECTS: RefCell<HashMap<usize, usize>> = RefCell::new(HashMap::new());

    /// Function object handle pointer → native JSAPI callback.
    pub(crate) static FUNCTION_NATIVES: RefCell<HashMap<usize, jsapi::NativeCallback>> =
        RefCell::new(HashMap::new());

    /// Function object handle pointer → creation JSContext for callback dispatch.
    pub(crate) static FUNCTION_CONTEXTS: RefCell<HashMap<usize, usize>> = RefCell::new(HashMap::new());

    /// Owned opaque function handle allocations. Pointers are valid, non-null, aligned.
    pub(crate) static FUNCTION_HANDLES: RefCell<HashSet<usize>> = RefCell::new(HashSet::new());

    /// The expando object of each DOM proxy that has one, by proxy handle.
    /// An expando holds the properties that were defined on the proxy itself,
    /// such as the `href` of a `location`.
    pub(crate) static PROXY_PRIVATE: RefCell<HashMap<usize, jsapi::JSVal>> =
        RefCell::new(HashMap::new());

    static EXTRA_SLOTS: RefCell<HashMap<(usize, u32), jsapi::JSVal>> =
        RefCell::new(HashMap::new());

    /// Object handle pointer → private native pointer.
    pub(crate) static PRIVATE_DATA: RefCell<HashMap<usize, *mut std::ffi::c_void>> =
        RefCell::new(HashMap::new());

    pub(crate) static REALM_OBJECT_PROTOTYPE: RefCell<Option<usize>> = const { RefCell::new(None) };

    pub(crate) static REALM_FUNCTION_PROTOTYPE: RefCell<Option<usize>> = const { RefCell::new(None) };

    pub(crate) static REALM_ERROR_PROTOTYPE: RefCell<Option<usize>> = const { RefCell::new(None) };

    pub(crate) static REALM_ITERATOR_PROTOTYPE: RefCell<Option<usize>> = const { RefCell::new(None) };

    /// Window global handle → WindowProxy handle (see `set_window_proxy`).
    pub(crate) static WINDOW_TO_PROXY: RefCell<HashMap<usize, usize>> = RefCell::new(HashMap::new());

    /// WindowProxy handle → Window global handle.
    pub(crate) static PROXY_TO_WINDOW: RefCell<FxHashMap<usize, usize>> = RefCell::default();

    /// (object handle pointer, property name) → JS value.
    pub(crate) static PROPERTIES: RefCell<HashMap<(usize, String), jsapi::JSVal>> =
        RefCell::new(HashMap::new());

    /// Array object handle pointer → elements.
    pub(crate) static ARRAYS: RefCell<HashMap<usize, Vec<jsapi::JSVal>>> = RefCell::new(HashMap::new());

    pub(crate) static PENDING_EXCEPTION: RefCell<Option<jsapi::JSVal>> = const { RefCell::new(None) };

    /// SourceText pointer ids → script source text.
    pub(crate) static SOURCE_TEXTS: RefCell<HashMap<usize, String>> = RefCell::new(HashMap::new());

    static SCRIPTS: RefCell<HashMap<usize, CompiledScript>> = RefCell::new(HashMap::new());

    /// Module object handle → private JS value.
    pub(crate) static MODULE_PRIVATES: RefCell<HashMap<usize, jsapi::JSVal>> =
        RefCell::new(HashMap::new());

    /// Monotonically increasing handle ID counter (1-based; 0 = null).
    pub(crate) static NEXT_HANDLE: RefCell<usize> = const { RefCell::new(1) };
}

// ── Handle helpers ─────────────────────────────────────────────────────────

fn next_handle() -> usize {
    NEXT_HANDLE.with(|n| {
        let mut n = n.borrow_mut();
        let id = *n;
        *n = n.checked_add(1).expect("V8 JS handle ID overflow");
        id
    })
}

fn allocate_function_handle() -> *mut jsapi::JSFunction {
    let raw = Box::into_raw(Box::new(0_u8)) as *mut jsapi::JSFunction;
    FUNCTION_HANDLES.with(|handles| {
        handles.borrow_mut().insert(raw as usize);
    });
    raw
}

/// V8 hashes survive GC but aren't unique. Compare the actual rooted object.
fn matches_object(handle: *mut jsapi::JSObject, obj: v8::Local<v8::Object>) -> bool {
    OBJECT_MAP.with_borrow(|map| {
        map.get(&(handle as usize)).unwrap().object.as_ref().is_some_and(|root| root == &obj)
    })
}

/// The shim handle a wrapper keeps in its first internal field. A field that
/// holds anything else is left alone.
fn field_handle(
    scope: &v8::PinScope,
    obj: v8::Local<v8::Object>,
) -> Option<*mut jsapi::JSObject> {
    let data = obj.get_internal_field(scope, 0)?;
    v8::Local::<v8::External>::try_from(data).ok().map(|data| data.value().cast())
}

/// A wrapper made from a canonical template keeps its shim handle in its own
/// first internal field. Finding it again costs neither an identity hash nor a
/// place in a table that only grows.
fn keep_handle_in_field(
    scope: &v8::PinScope,
    obj: v8::Local<v8::Object>,
    handle: *mut jsapi::JSObject,
) {
    let data = v8::External::new(scope, handle.cast());
    assert!(obj.set_internal_field(0, data.into()));
}

/// A wrapper with a handle in an internal field is found through that field
/// alone. The table is read only for objects without one.
pub(crate) fn object_handle(
    scope: &v8::PinScope,
    obj: v8::Local<v8::Object>,
) -> Option<*mut jsapi::JSObject> {
    if let Some(handle) = field_handle(scope, obj) {
        return Some(handle);
    }
    let hash = obj.get_identity_hash().get();
    HANDLE_BY_V8_OBJECT.with_borrow(|handles| {
        let mut index = 0;
        loop {
            let handle = *handles.get(&(hash, index))?;
            if matches_object(handle, obj) {
                return Some(handle);
            }
            index += 1;
        }
    })
}

/// Property tables use the lowest registered address for duplicate handles.
/// An object that keeps its handle in an internal field never enters the table.
fn remember_object(
    scope: &v8::PinScope,
    obj: v8::Local<v8::Object>,
    handle: *mut jsapi::JSObject,
) {
    use std::collections::hash_map::Entry;
    if let Some(known) = field_handle(scope, obj) {
        if handle < known {
            HOT_RECEIVERS.set([None, None]);
            keep_handle_in_field(scope, obj, handle);
        }
        return;
    }
    let hash = obj.get_identity_hash().get();
    HANDLE_BY_V8_OBJECT.with_borrow_mut(|handles| {
        let mut index = 0;
        loop {
            match handles.entry((hash, index)) {
                Entry::Vacant(entry) => {
                    entry.insert(handle);
                    return;
                }
                Entry::Occupied(mut entry) => {
                    let known = *entry.get();
                    if matches_object(known, obj) {
                        if handle < known {
                            entry.insert(handle);
                            HOT_RECEIVERS.set([None, None]);
                        }
                        return;
                    }
                    index += 1;
                }
            }
        }
    });
}

type HotReceiver = (v8::Global<v8::Object>, *mut jsapi::JSObject);

thread_local! {
    static HOT_RECEIVERS: RefCell<[Option<HotReceiver>; 2]> = const { RefCell::new([None, None]) };
    static RECENT_RECEIVERS: std::cell::Cell<[*mut jsapi::JSObject; 3]> =
        const { std::cell::Cell::new([ptr::null_mut(); 3]) };
}

/// Track repeated misses (AAA or ABAB), not a single write/read pair or a
/// collection walk. Only a V8 identity match can skip the map.
pub(crate) fn native_receiver(
    scope: &v8::PinScope,
    object: v8::Local<v8::Object>,
) -> Option<*mut jsapi::JSObject> {
    if let Some(handle) = HOT_RECEIVERS.with_borrow(|cached| {
        let (root, handle) = cached[0].as_ref()?;
        if *root == object {
            return Some(*handle);
        }
        let (root, handle) = cached[1].as_ref()?;
        (*root == object).then_some(*handle)
    }) {
        return Some(handle);
    }
    let handle = crate::bindings_bridge::handle_for_object(scope, object)?;
    let receiver = resolve_window_proxy(handle);
    let [a, b, c] = RECENT_RECEIVERS.get();
    RECENT_RECEIVERS.set([b, c, handle]);
    if b == handle && (c == handle || a == c) && receiver == handle {
        let root = v8::Global::new(scope, object);
        HOT_RECEIVERS.with_borrow_mut(|cached| {
            cached[1] = cached[0].take();
            cached[0] = Some((root, handle));
        });
    }
    Some(receiver)
}

pub enum CallbackString {
    Utf8(String),
    Utf16(Vec<u16>),
}

pub(crate) enum StringArgument {
    Dom(CallbackString),
    Deferred(v8::Global<v8::Value>),
    Variadic(std::vec::IntoIter<(usize, StringArgument)>),
    Bytes(Option<Vec<u8>>),
}

struct ReturnSlot {
    ptr: *mut jsapi::JSVal,
    double: f64,
    rooted_object: bool,
    argument: Option<(u8, StringArgument)>,
    result: Option<CallbackString>,
}

impl ReturnSlot {
    const fn new(ptr: *mut jsapi::JSVal) -> Self {
        Self { ptr, double: 0.0, rooted_object: false, argument: None, result: None }
    }
}

thread_local! {
    // Alternating getters reuse slot zero. Clear both on a write or temporary handle removal.
    static RECEIVER_SLOTS: std::cell::Cell<[Option<(ptr::NonNull<jsapi::JSObject>, jsapi::JSVal)>; 2]> =
        const { std::cell::Cell::new([None; 2]) };

    // The native's return slot is unique and live through finish_native, even
    // when an argument getter re-enters a different native on this thread.
    static RETURN_SLOT: RefCell<ReturnSlot> = const { RefCell::new(ReturnSlot::new(ptr::null_mut())) };
}

pub(crate) fn with_return_slot<R>(slot: *mut jsapi::JSVal, f: impl FnOnce() -> R) -> R {
    struct Restore<'a>(&'a RefCell<ReturnSlot>, ReturnSlot);
    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            std::mem::swap(&mut *self.0.borrow_mut(), &mut self.1);
            if self.1.rooted_object {
                RECEIVER_SLOTS.set([None; 2]);
                OBJECT_MAP.with_borrow_mut(|map| map.temporary.remove(&(self.1.ptr as usize)));
            }
        }
    }
    RETURN_SLOT.with(|current| {
        let _restore = Restore(current, current.replace(ReturnSlot::new(slot)));
        f()
    })
}

pub(crate) fn set_setter_string(index: u8, value: StringArgument) {
    RETURN_SLOT.with_borrow_mut(|slot| slot.argument = Some((index, value)));
}

pub fn take_setter_string(value: jsapi::HandleValue) -> Result<Option<CallbackString>, ()> {
    // Release the slot borrow before ToString can reenter this binding.
    let Some(argument) = take_argument(value) else { return Ok(None) };
    match argument {
        StringArgument::Dom(text) => Ok(Some(text)),
        StringArgument::Deferred(root) => with_scope(|hs| {
            v8::tc_scope!(scope, hs);
            let local = v8::Local::new(scope, &root);
            let Some(s) = local.to_string(scope) else {
                if let Some(error) = scope.exception() {
                    set_pending_exception(crate::bindings_bridge::v8_to_jsval(scope, error));
                }
                return Err(());
            };
            Ok(Some(crate::bindings_bridge::owned_string(scope, s)))
        }),
        _ => unreachable!("expected DOMString argument"),
    }
}

pub fn take_byte_string(value: jsapi::HandleValue) -> Option<Option<Vec<u8>>> {
    match take_argument(value)? {
        StringArgument::Bytes(bytes) => Some(bytes),
        _ => unreachable!("expected ByteString argument"),
    }
}

fn take_argument(value: jsapi::HandleValue) -> Option<StringArgument> {
    RETURN_SLOT.with_borrow_mut(|slot| {
        // The generated variadic loop converts slots in order. Non-strings
        // still run normal coercion, which may enter another native call.
        let base = slot.ptr;
        if let Some((_, StringArgument::Variadic(strings))) = slot.argument.as_mut() {
            let index = strings.as_slice().first()?.0;
            if base.wrapping_add(2 + index).cast_const() != value.ptr {
                return None;
            }
            return strings.next().map(|(_, argument)| argument);
        }
        let offset = 2 + usize::from(slot.argument.as_ref()?.0);
        if slot.ptr.is_null() || slot.ptr.wrapping_add(offset).cast_const() != value.ptr {
            return None;
        }
        slot.argument.take().map(|(_, value)| value)
    })
}

/// Generated bindings write their final result directly to the callback's slot.
/// Only that slot can use handle zero: other JSVals may outlive this call.
pub fn is_return_slot(rval: jsapi::MutableHandleValue) -> bool {
    !rval.ptr.is_null() && RETURN_SLOT.with_borrow(|slot| slot.ptr == rval.ptr)
}

pub fn set_string<'a>(
    mut rval: jsapi::MutableHandleValue,
    text: impl Into<std::borrow::Cow<'a, str>>,
) {
    let text = text.into();
    if is_return_slot(rval) {
        RETURN_SLOT.with_borrow_mut(|slot| slot.result = Some(CallbackString::Utf8(text.into_owned())));
        rval.set(jsapi::JSVal::from_string(ptr::null()));
    } else {
        rval.set(string_to_jsval(&text));
    }
}

pub fn set_utf16_string<'a>(
    mut rval: jsapi::MutableHandleValue,
    units: impl Into<std::borrow::Cow<'a, [u16]>>,
) {
    let units = units.into();
    if is_return_slot(rval) {
        RETURN_SLOT.with_borrow_mut(|slot| slot.result = Some(CallbackString::Utf16(units.into_owned())));
        rval.set(jsapi::JSVal::from_string(ptr::null()));
    } else {
        rval.set(jsapi::JSVal::from_string(intern_utf16(&units).as_ptr()));
    }
}

pub(crate) fn set_return_double(rval: jsapi::MutableHandleValue, number: f64) -> bool {
    RETURN_SLOT.with_borrow_mut(|slot| {
        if rval.ptr.is_null() || rval.ptr != slot.ptr {
            return false;
        }
        slot.double = number;
        true
    })
}

pub(crate) fn return_double() -> f64 {
    RETURN_SLOT.with_borrow(|slot| slot.double)
}

pub(crate) fn take_return_string() -> Option<CallbackString> {
    RETURN_SLOT.with_borrow_mut(|slot| slot.result.take())
}

/// An output-only object needs a root until V8 takes the return value, not a
/// permanent identity entry. If script passes it back it gets a normal handle.
pub(crate) fn store_return_object(
    scope: &v8::PinScope,
    obj: v8::Local<v8::Object>,
) -> *mut jsapi::JSObject {
    let Some(slot) = RETURN_SLOT.with_borrow_mut(|current| {
        if current.ptr.is_null() || current.rooted_object {
            return None;
        }
        current.rooted_object = true;
        Some(current.ptr)
    }) else {
        return store_object(scope, obj);
    };
    OBJECT_MAP.with_borrow_mut(|map| {
        map.temporary.insert(slot as usize, ObjectRecord {
            object: Some(v8::Global::new(scope, obj)),
            realm: ptr::null_mut(),
            prototype: ptr::null_mut(),
            slots: Default::default(),
        });
    });
    slot.cast()
}

pub fn new_dictionary(rval: jsapi::MutableHandleValue) -> *mut jsapi::JSObject {
    if RETURN_SLOT.with_borrow(|slot| rval.ptr != slot.ptr) {
        return js_new_object();
    }
    with_scope(|scope| store_return_object(scope, v8::Object::new(scope)))
}

pub(crate) fn store_object(
    scope: &v8::PinScope,
    obj: v8::Local<v8::Object>,
) -> *mut jsapi::JSObject {
    root_object(scope, obj, ptr::null_mut(), ptr::null(), Default::default(), false)
}

/// `field` is set only for an object that `canonical_object` made, which is the
/// only kind that has an internal field for its handle.
fn root_object(
    scope: &v8::PinScope,
    obj: v8::Local<v8::Object>,
    prototype: *mut jsapi::JSObject,
    class: *const jsapi::JSClass,
    slots: [jsapi::JSVal; INLINE_SLOT_COUNT],
    field: bool,
) -> *mut jsapi::JSObject {
    let handle = new_record(Some(v8::Global::new(scope, obj)), prototype, class, slots);
    if field {
        keep_handle_in_field(scope, obj, handle);
    } else {
        remember_object(scope, obj, handle);
    }
    handle
}

fn new_record(
    object: Option<v8::Global<v8::Object>>,
    prototype: *mut jsapi::JSObject,
    class: *const jsapi::JSClass,
    slots: [jsapi::JSVal; INLINE_SLOT_COUNT],
) -> *mut jsapi::JSObject {
    let realm = current_global_object();
    OBJECT_MAP.with_borrow_mut(|map| {
        let realm = if realm.is_null() {
            map.get(&(prototype as usize)).map_or(realm, |p| p.realm)
        } else {
            realm
        };
        map.push(ObjectRecord { object, realm, prototype, slots }, class)
    })
}

/// A DOM object with the binding's own canonical prototype and no V8 object yet.
/// The object is made the first time a scope looks the handle up.
pub fn new_native_node(
    class: &'static jsapi::JSClass,
    prototype: *mut jsapi::JSObject,
    slots: [jsapi::JSVal; INLINE_SLOT_COUNT],
) -> *mut jsapi::JSObject {
    new_record(None, prototype, class, slots)
}

pub(crate) fn object_local<'s>(
    scope: &v8::PinScope<'s, '_>,
    handle: *mut jsapi::JSObject,
) -> Option<v8::Local<'s, v8::Object>> {
    let key = handle as usize;
    let state = OBJECT_MAP.with_borrow(|map| {
        let record = map.get(&key)?;
        Some(match &record.object {
            Some(object) => Ok(v8::Local::new(scope, object)),
            None => Err((record.realm, record.prototype)),
        })
    })?;
    let (realm, prototype) = match state {
        Ok(object) => return Some(object),
        Err(pending) => pending,
    };
    // Never hold a borrow of the object table while allocating in V8. A node
    // may first become visible after adoption into another document. Allocate
    // it in its original realm, without consulting page-modifiable globals.
    let (mut object, canonical) = if let Some(object) = canonical_object(scope, prototype) {
        (object, true)
    } else {
        let parent = object_local(scope, prototype)?;
        let object = if parent.get_creation_context(scope)? == scope.get_current_context() {
            v8::Object::new(scope)
        } else {
            let ctor = REALMS.with_borrow(|realms| realms.get(&(realm as usize)).map(|r| r.object_ctor))?;
            let constructor = object_local(scope, ctor as *mut jsapi::JSObject)?
                .try_cast::<v8::Function>().ok()?;
            constructor.new_instance(scope, &[])?
        };
        if object.set_prototype(scope, parent.into()) != Some(true) {
            return None;
        }
        (object, false)
    };
    // A call into V8 can drain microtasks before returning. Keep the wrapper
    // a nested lookup already exposed instead of replacing its identity.
    let root = v8::Global::new(scope, object);
    object = OBJECT_MAP.with_borrow_mut(|map| {
        let slot = &mut map.get_mut(&key)?.object;
        Some(v8::Local::new(scope, &*slot.get_or_insert(root)))
    })?;
    if canonical {
        keep_handle_in_field(scope, object, handle);
    } else {
        remember_object(scope, object, handle);
    }
    Some(object)
}

thread_local! {
    /// Set once `create_dom_global` has made the thread's V8 isolate and context.
    static V8_READY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };

    /// How many `with_scope` calls are active on this thread. The isolate cell
    /// is borrowed for the whole of the outermost one.
    static SCOPE_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };

    /// The handle scope of the V8 callback that is running on this thread, when
    /// shim calls arrive from inside a callback.
    static CALLER_SCOPE: std::cell::Cell<*mut v8::PinScope<'static, 'static>> =
        const { std::cell::Cell::new(std::ptr::null_mut()) };
}

/// The V8 context the shim is currently using, as a local in `hs`.
fn current_context<'s>(hs: &v8::PinScope<'s, '_, ()>) -> v8::Local<'s, v8::Context> {
    let ctx_id = GLOBAL_ID.with(|g| g.borrow().expect("no global context set"));
    crate::V8_CONTEXTS.with(|m| {
        let contexts = m.borrow();
        let context = contexts
            .get(&ctx_id)
            .expect("global context ID not in context map");
        v8::Local::new(hs, context)
    })
}

/// Runs `f` with `scope` as the scope that re-entered shim calls nest in.
pub(crate) fn in_caller_scope<R>(scope: *mut v8::PinScope<'_, '_>, f: impl FnOnce() -> R) -> R {
    struct Restore(*mut v8::PinScope<'static, 'static>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CALLER_SCOPE.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(CALLER_SCOPE.with(|c| c.replace(scope.cast())));
    f()
}

/// A job can resume in another realm before the resolving callback returns.
/// Outside a checkpoint, keep Servo's explicit callback settings when present.
pub fn caller_global(has_settings: bool) -> Option<*mut jsapi::JSObject> {
    // SAFETY: in_caller_scope installs this pointer only for a live callback.
    let scope = unsafe { CALLER_SCOPE.get().as_ref()? };
    let context = scope.get_entered_or_microtask_context();
    if has_settings && !context.get_microtask_queue()?.is_running_microtasks() {
        return None;
    }
    object_handle(scope, context.global(scope))
}

/// Releases one `with_scope` level, also when the closure panics.
struct ScopeDepthGuard;

impl Drop for ScopeDepthGuard {
    fn drop(&mut self) {
        SCOPE_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    }
}

pub(crate) fn isolate_ready() -> bool {
    V8_READY.with(|ready| ready.get())
}

thread_local! {
    static GC_OBSERVER: std::cell::Cell<Option<fn(bool)>> = const { std::cell::Cell::new(None) };
}

/// Register the script thread's begin/end observer before creating its first realm.
pub fn set_gc_observer(observer: fn(bool)) {
    GC_OBSERVER.set(Some(observer));
}

extern "C" fn notify_gc<const BEGIN: bool>(
    _: v8::UnsafeRawIsolatePtr,
    _: v8::GCType,
    _: v8::GCCallbackFlags,
    _: *mut std::ffi::c_void,
) {
    if let Some(observer) = GC_OBSERVER.get() {
        observer(BEGIN);
    }
}

/// An agent has no heap to collect until its first global is created.
pub fn collect_garbage() {
    if isolate_ready() {
        with_scope(|scope| scope.low_memory_notification());
    }
}

pub fn used_heap_size() -> usize {
    if !isolate_ready() {
        return 0;
    }
    with_scope(|scope| scope.get_heap_statistics().used_heap_size())
}

/// Store a value in the shim's property table only.
pub(crate) fn set_property_side_table(
    obj: *mut jsapi::JSObject,
    name: &str,
    val: jsapi::JSVal,
) -> bool {
    if obj.is_null() {
        return false;
    }
    PROPERTIES.with(|props| {
        props
            .borrow_mut()
            .insert((obj as usize, name.to_string()), val);
    });
    true
}

/// A new object returned by page code can belong to another realm.
pub(crate) fn store_object_in_context(
    scope: &v8::PinScope,
    obj: v8::Local<v8::Object>,
) -> *mut jsapi::JSObject {
    let handle = store_object(scope, obj);
    if let Some(context) = obj.get_creation_context(scope) {
        if context != scope.get_current_context() {
            if let Some(global) = object_handle(scope, context.global(scope)) {
                OBJECT_MAP.with_borrow_mut(|map| {
                    map.get_mut(&(handle as usize)).unwrap().realm = global;
                });
            }
        }
    }
    handle
}

/// ECMAScript Number::toString without calling a page-overridable method.
pub fn number_to_string(value: f64) -> String {
    let integer = value as i32;
    if f64::from(integer) == value {
        return integer.to_string();
    }
    if !isolate_ready() {
        return value.to_string();
    }
    with_scope(|scope| {
        v8::Number::new(scope, value)
            .to_string(scope)
            .map(|text| text.to_rust_string_lossy(scope))
            .unwrap_or_else(|| value.to_string())
    })
}

/// A Rust string as a script string value. Undefined when no page context exists.
pub fn string_to_jsval(text: &str) -> jsapi::JSVal {
    if !isolate_ready() {
        return jsapi::JSVal::undefined();
    }
    jsapi::JSVal::from_string(strings::from_str(text))
}

// ── Global object / context ────────────────────────────────────────────────

/// Create a DOM global — the first V8 context for this thread.  Must be called
/// before any other V8-backed operation.
pub fn create_dom_global(
    _cx: *mut jsapi::JSContext,
    clasp: *const jsapi::JSClass,
    principal: *mut std::ffi::c_void,
) -> *mut jsapi::JSObject {
    create_agent_global(clasp, principal, false, true)
}

pub fn create_agent_global(
    clasp: *const jsapi::JSClass,
    principal: *mut std::ffi::c_void,
    can_block: bool,
    is_window: bool,
) -> *mut jsapi::JSObject {
    crate::ensure_v8();

    let create = |hs: &mut v8::PinScope<'_, '_, ()>| {
        // V8 creates the visible prototype from the global constructor's template.
        fn illegal_constructor(
            scope: &mut v8::PinScope,
            _: v8::FunctionCallbackArguments,
            _: v8::ReturnValue,
        ) {
            let message = v8::String::new(scope, "Illegal constructor").unwrap();
            let error = v8::Exception::type_error(scope, message);
            scope.throw_exception(error);
        }
        let constructor = v8::FunctionTemplate::new(hs, illegal_constructor);
        // Only Window has an immutable named-properties chain and indexed frames.
        let names = is_window.then(|| {
            let event_target = v8::FunctionTemplate::new(hs, illegal_constructor);
            event_target.prototype_template(hs).set_immutable_proto();
            let names = v8::FunctionTemplate::new(hs, illegal_constructor);
            names.inherit(event_target);
            let named_proto = names.prototype_template(hs);
            named_proto.set_immutable_proto();
            window_properties::install_names(named_proto);
            constructor.inherit(names);
            constructor.prototype_template(hs).set_immutable_proto();
            names
        });
        let global_template = constructor.instance_template(hs);
        if is_window {
            window_properties::install_frames(global_template);
        }
        global_template.set_immutable_proto();
        let context = v8::Context::new(
            hs,
            v8::ContextOptions {
                global_template: Some(global_template),
                ..Default::default()
            },
        );
        let ctx_id = next_handle();
        let ctx_global = v8::Global::new(hs, context);
        crate::V8_CONTEXTS.with(|m| {
            m.borrow_mut().insert(ctx_id, ctx_global);
        });
        GLOBAL_ID.with(|g| *g.borrow_mut() = Some(ctx_id));

        let cs = &mut v8::ContextScope::new(hs, context);
        let global_obj = context.global(cs);
        if let Some(names) = names {
            let key = v8::String::new(cs, "prototype").unwrap();
            let named_proto = names
                .get_function(cs)
                .unwrap()
                .get(cs, key.into())
                .unwrap()
                .cast::<v8::Object>();
            let key = v8::String::new(cs, "constructor").unwrap();
            named_proto.delete(cs, key.into()).unwrap();
        }
        let global = store_object(cs, global_obj);
        CURRENT_GLOBAL_HANDLE.with(|current| {
            *current.borrow_mut() = Some(global as usize);
        });
        CURRENT_GLOBAL_PTR.with(|current| {
            *current.borrow_mut() = global;
        });
        OBJECT_MAP.with_borrow_mut(|map| {
            map.get_mut(&(global as usize)).unwrap().realm = global;
        });
        // Capture the realm's intrinsics before page code can replace the globals.
        let prototype = |name: &str| {
            let key = v8::String::new(cs, name).unwrap();
            let constructor = global_obj.get(cs, key.into()).unwrap().to_object(cs).unwrap();
            let key = v8::String::new(cs, "prototype").unwrap();
            let value = constructor.get(cs, key.into()).unwrap().to_object(cs).unwrap();
            store_object(cs, value)
        };
        let object_key = v8::String::new(cs, "Object").unwrap();
        let object_ctor = store_object(cs, global_obj.get(cs, object_key.into()).unwrap().to_object(cs).unwrap());
        let object_proto = prototype("Object");
        let function_proto = prototype("Function");
        let error_proto = prototype("Error");
        let iterator_proto = prototype("Iterator");
        // WebIDL installs value iterables lazily, after script may have changed Array.prototype.
        let array = v8::Array::new(cs, 0).get_prototype(cs).unwrap().to_object(cs).unwrap();
        let array_methods = ARRAY_METHODS.map(|name| {
            let key = v8::String::new(cs, name).unwrap();
            let method = array.get(cs, key.into()).unwrap().to_object(cs).unwrap();
            store_object(cs, method) as usize
        });
        let error_prototype = object_local(cs, error_proto).unwrap();
        install_error_stack(cs, error_prototype);
        let reflect_get = store_object(cs, reflect_function(cs, "get").unwrap().into());
        let reflect_set = store_object(cs, reflect_function(cs, "set").unwrap().into());
        let reflect_define = store_object(cs, reflect_function(cs, "defineProperty").unwrap().into());
        let reflect_set_proto = store_object(cs, reflect_function(cs, "setPrototypeOf").unwrap().into());
        REALM_OBJECT_PROTOTYPE.with(|prototype| {
            *prototype.borrow_mut() = Some(object_proto as usize);
        });
        REALM_FUNCTION_PROTOTYPE.with(|prototype| {
            *prototype.borrow_mut() = Some(function_proto as usize);
        });
        REALM_ERROR_PROTOTYPE.with(|prototype| {
            *prototype.borrow_mut() = Some(error_proto as usize);
        });
        REALM_ITERATOR_PROTOTYPE.with(|prototype| {
            *prototype.borrow_mut() = Some(iterator_proto as usize);
        });
        register_class(global, clasp);
        REALMS.with(|realms| {
            realms.borrow_mut().insert(
                global as usize,
                Realm {
                    context: ctx_id,
                    object_ctor: object_ctor as usize,
                    object_proto: object_proto as usize,
                    function_proto: function_proto as usize,
                    error_proto: error_proto as usize,
                    iterator_proto: iterator_proto as usize,
                    array_methods,
                    reflect_get: reflect_get as usize,
                    reflect_set: reflect_set as usize,
                    reflect_define: reflect_define as usize,
                    reflect_set_proto: reflect_set_proto as usize,
                    principals: principal as usize,
                },
            );
        });
        global
    };
    let global = if isolate_ready() {
        // An iframe can create a realm inside a native DOM callback. Reuse
        // the callback's open scope instead of borrowing the isolate again.
        with_scope(|scope| create(scope))
    } else {
        crate::V8_ISOLATE.with(|cell| {
            let mut borrow = cell.borrow_mut();
            let isolate = borrow.get_or_insert_with(|| {
                let mut isolate = v8::Isolate::new(Default::default());
                isolate.set_host_import_module_dynamically_callback(modules::dynamic_import);
                isolate
                    .set_host_initialize_import_meta_object_callback(modules::initialize_import_meta);
                if GC_OBSERVER.get().is_some() {
                    let all = v8::GCType::kGCTypeAll;
                    isolate.add_gc_prologue_callback(notify_gc::<true>, ptr::null_mut(), all);
                    isolate.add_gc_epilogue_callback(notify_gc::<false>, ptr::null_mut(), all);
                }
                isolate
            });
            // All realms on this script thread share the same agent.
            isolate.set_allow_atomics_wait(can_block);
            v8::scope!(hs, isolate);
            create(hs)
        })
    };
    // The realm of the new global is the one the thread is in until another is entered.
    switch_realm(global as usize);
    V8_READY.with(|ready| ready.set(true));
    global
}

// ── Object construction ────────────────────────────────────────────────────

pub fn js_new_object() -> *mut jsapi::JSObject {
    with_scope(|hs| {
        let obj = v8::Object::new(hs);
        store_object(hs, obj)
    })
}

pub fn callback_interface(name: &std::ffi::CStr, call: jsapi::NativeCallback) -> *mut jsapi::JSObject {
    with_scope(|scope| {
        crate::bindings_bridge::create_function(scope, name.to_str().ok()?, call, None, 0, false)
    })
    .expect("create WebIDL callback interface")
}

pub fn define_interface(global: *mut jsapi::JSObject, name: &std::ffi::CStr, obj: *mut jsapi::JSObject) {
    // Replace the lazy accessor on the global itself. A property on Window.prototype
    // would remain visible after the page deletes its own constructor.
    with_scope(|scope| {
        let target = object_local(scope, global)?;
        let value = object_local(scope, obj)?;
        let name = name.to_str().ok()?;
        let key = v8::String::new(scope, name)?;
        // Defining over a native accessor can invoke it again before the
        // generated callback interface has registered its constructor.
        target.delete(scope, key.into())?.then_some(())?;
        target
            .define_own_property(scope, key.into(), value.into(), v8::PropertyAttribute::DONT_ENUM)?
            .then_some(())?;
        Some(set_property_side_table(global, name, jsapi::JSVal::from_object(obj)))
    });
}

pub fn interface_constructor(
    class: Option<&'static jsapi::JSClass>,
    call: jsapi::NativeCallback,
    construct: jsapi::NativeCallback,
    name: &std::ffi::CStr,
    prototype: *mut jsapi::JSObject,
    length: i32,
    html_constructor: bool,
) -> *mut jsapi::JSObject {
    let handle = with_scope(|scope| {
        use v8::PropertyAttribute as Attr;
        let handle = crate::bindings_bridge::create_function(
            scope, name.to_str().ok()?, call, Some(construct), length, html_constructor,
        )?;
        let ctor = object_local(scope, handle)?;
        let proto = object_local(scope, prototype)?;
        let key = v8::String::new(scope, "prototype")?;
        let attrs = Attr::DONT_ENUM | Attr::DONT_DELETE | Attr::READ_ONLY;
        if !ctor.define_own_property(scope, key.into(), proto.into(), attrs)? {
            return None;
        }
        // Legacy factories share the interface prototype without replacing its constructor.
        if class.is_none() {
            return Some(handle);
        }
        let key = v8::String::new(scope, "constructor")?;
        proto.define_own_property(scope, key.into(), ctor.into(), Attr::DONT_ENUM)?
            .then_some(handle)
    })
    .expect("create WebIDL constructor");
    if let Some(class) = class {
        register_class(handle, class);
    }
    handle
}

pub fn js_new_object_with_class(class: *const jsapi::JSClass) -> *mut jsapi::JSObject {
    js_new_object_with_proto(class, ptr::null_mut())
}

pub fn js_new_object_with_proto(
    class: *const jsapi::JSClass,
    proto: *mut jsapi::JSObject,
) -> *mut jsapi::JSObject {
    new_dom_wrapper(class, proto, None, Default::default())
}

fn set_stack(scope: &mut v8::PinScope, args: v8::FunctionCallbackArguments, _: v8::ReturnValue) {
    let receiver = args.this();
    if receiver.strict_equals(args.data()) {
        return;
    }
    let key = v8::String::new(scope, "stack").unwrap();
    if receiver.create_data_property(scope, key.into(), args.get(0)) == Some(false) {
        let message = v8::String::new(scope, "Cannot define stack").unwrap();
        let error = v8::Exception::type_error(scope, message);
        scope.throw_exception(error);
    }
}

// V8 keeps captured frames in a private slot. Share its lazy getter instead
// of formatting a stack at construction or consulting page-owned functions.
fn install_error_stack(scope: &mut v8::PinScope, prototype: v8::Local<v8::Object>) {
    let key = v8::String::new(scope, "stack").unwrap();
    if prototype.has_own_property(scope, key.into()) == Some(true) {
        return;
    }
    let sample = v8::Exception::error(scope, v8::String::empty(scope));
    let sample = sample.to_object(scope).unwrap();
    let descriptor = sample.get_own_property_descriptor(scope, key.into()).unwrap();
    let get = v8::String::new(scope, "get").unwrap();
    let getter = descriptor.to_object(scope).unwrap().get(scope, get.into()).unwrap();
    let setter = v8::Function::builder(set_stack)
        .data(prototype.into())
        .constructor_behavior(v8::ConstructorBehavior::Throw)
        .length(1)
        .build(scope)
        .unwrap();
    setter.set_name(v8::String::new(scope, "set stack").unwrap());
    let mut stack = v8::PropertyDescriptor::new_from_get_set(getter, setter.into());
    stack.set_configurable(true);
    stack.set_enumerable(false);
    assert_eq!(prototype.define_property(scope, key.into(), &stack), Some(true));
}

#[derive(Default)]
struct DomTemplates(RefCell<FxHashMap<usize, v8::Global<v8::ObjectTemplate>>>);

/// Bind a private constructor to the prototype once, instead of transitioning
/// each new wrapper from Object.prototype. Never use a caller's new.target.
fn canonical_object<'s>(
    scope: &v8::PinScope<'s, '_>,
    proto: *mut jsapi::JSObject,
) -> Option<v8::Local<'s, v8::Object>> {
    if proto.is_null() || current_global_object().is_null() || scope.is_execution_terminating() {
        return None;
    }
    let context = scope.get_current_context();
    let templates = context.get_slot::<DomTemplates>().unwrap_or_else(|| {
        let templates = std::rc::Rc::new(DomTemplates::default());
        context.set_slot(templates.clone());
        templates
    });
    // These are permanent shim handles, never movable V8 addresses. Release
    // the cache borrow before V8 can run a nested callback.
    let key = proto as usize;
    let hit = templates.0.borrow().get(&key).map(|t| v8::Local::new(scope, t));
    if let Some(template) = hit {
        return template.new_instance(scope);
    }
    let parent = object_local(scope, proto)?;
    if parent.is_proxy() || parent.get_creation_context(scope)? != context {
        return None;
    }
    let factory = v8::FunctionTemplate::new_without_callback(scope);
    let template = factory.instance_template(scope);
    // The wrapper keeps its shim handle here.
    assert!(template.set_internal_field_count(1));
    let constructor = factory.get_function(scope)?;
    let name = v8::String::new(scope, "prototype")?;
    use v8::PropertyAttribute as Attr;
    let attrs = Attr::DONT_ENUM | Attr::DONT_DELETE | Attr::READ_ONLY;
    if !constructor.define_own_property(scope, name.into(), parent.into(), attrs)? {
        return None;
    }
    let first = template.new_instance(scope)?;
    if first.get_creation_context(scope)? != context || first.get_prototype(scope)? != parent {
        return None;
    }
    let template = v8::Global::new(scope, template);
    templates.0.borrow_mut().insert(key, template);
    Some(first)
}

pub fn new_canonical_wrapper(
    class: &'static jsapi::JSClass,
    proto: *mut jsapi::JSObject,
    slots: [jsapi::JSVal; INLINE_SLOT_COUNT],
) -> *mut jsapi::JSObject {
    with_scope(|scope| {
        let object = canonical_object(scope, proto)?;
        Some(root_object(scope, object, proto, class, slots, true))
    }).unwrap_or_else(|| new_dom_wrapper(class, proto, None, slots))
}

pub fn new_dom_wrapper(
    class: *const jsapi::JSClass,
    proto: *mut jsapi::JSObject,
    exception_message: Option<&str>,
    slots: [jsapi::JSVal; INLINE_SLOT_COUNT],
) -> *mut jsapi::JSObject {
    with_scope(|scope| {
        let object = if let Some(message) = exception_message {
            let message = v8::String::new(scope, message).unwrap();
            let error = v8::Exception::error(scope, message).to_object(scope).unwrap();
            // Both properties are inherited on DOM exceptions.
            for name in ["message", "stack"] {
                let key = v8::String::new(scope, name).unwrap();
                assert_eq!(error.delete(scope, key.into()), Some(true));
            }
            error
        } else {
            // Start from V8's shared fast shape, not a dictionary object.
            v8::Object::new(scope)
        };
        if let Some(parent) = object_local(scope, proto) {
            let _ = object.set_prototype(scope, parent.into());
        }
        root_object(scope, object, proto, class, slots, false)
    })
}

pub fn get_realm_object_prototype() -> *mut jsapi::JSObject {
    REALM_OBJECT_PROTOTYPE.with(|prototype| {
        prototype
            .borrow()
            .map(|prototype| prototype as *mut jsapi::JSObject)
            .unwrap_or(ptr::null_mut())
    })
}

pub fn get_realm_function_prototype() -> *mut jsapi::JSObject {
    REALM_FUNCTION_PROTOTYPE.with(|prototype| {
        prototype
            .borrow()
            .map(|prototype| prototype as *mut jsapi::JSObject)
            .unwrap_or(ptr::null_mut())
    })
}

pub fn get_realm_error_prototype() -> *mut jsapi::JSObject {
    REALM_ERROR_PROTOTYPE.with(|prototype| {
        prototype
            .borrow()
            .map(|prototype| prototype as *mut jsapi::JSObject)
            .unwrap_or(ptr::null_mut())
    })
}

pub fn define_iterator_alias(prototype: *mut jsapi::JSObject, method: jsapi::JSVal, asynchronous: bool) -> bool {
    with_scope(|scope| {
        let Some(object) = object_local(scope, prototype) else { return false };
        let Some(value) = crate::bindings_bridge::jsval_to_v8(scope, method) else { return false };
        let key = if asynchronous {
            v8::Symbol::get_async_iterator(scope)
        } else {
            v8::Symbol::get_iterator(scope)
        };
        object.define_own_property(scope, key.into(), value, v8::PropertyAttribute::DONT_ENUM)
            == Some(true)
    })
}

pub fn get_realm_iterator_prototype() -> *mut jsapi::JSObject {
    REALM_ITERATOR_PROTOTYPE.with(|prototype| {
        prototype
            .borrow()
            .map(|prototype| prototype as *mut jsapi::JSObject)
            .unwrap_or(ptr::null_mut())
    })
}

pub fn current_global_object() -> *mut jsapi::JSObject {
    CURRENT_GLOBAL_PTR.with(|current| *current.borrow())
}

/// Makes the realm of `obj` the one the thread is in: the V8 context its
/// scripts run in, the prototypes its objects take and its principals. Nothing
/// changes when the realm of `obj` is not known, such as on a thread that runs
/// no script.
fn switch_realm(obj: usize) -> bool {
    if CURRENT_REALM.with_borrow(|current| *current == Some(obj)) {
        return true;
    }
    let Some(realm) = REALMS.with(|realms| realms.borrow().get(&obj).copied()) else {
        return false;
    };
    GLOBAL_ID.with(|g| *g.borrow_mut() = Some(realm.context));
    REALM_OBJECT_PROTOTYPE.with(|p| *p.borrow_mut() = Some(realm.object_proto));
    REALM_FUNCTION_PROTOTYPE.with(|p| *p.borrow_mut() = Some(realm.function_proto));
    REALM_ERROR_PROTOTYPE.with(|p| *p.borrow_mut() = Some(realm.error_proto));
    REALM_ITERATOR_PROTOTYPE.with(|p| *p.borrow_mut() = Some(realm.iterator_proto));
    CURRENT_REALM.with(|c| *c.borrow_mut() = Some(obj));
    true
}

/// Enters the realm of `global`, which may be any object of that realm, for a
/// caller that leaves no realm.
pub fn switch_realm_object(global: *mut jsapi::JSObject) {
    let global = resolve_object_global(global);
    if !global.is_null() && switch_realm(global as usize) {
        CURRENT_GLOBAL_HANDLE.with(|current| *current.borrow_mut() = Some(global as usize));
        CURRENT_GLOBAL_PTR.with(|ptr| *ptr.borrow_mut() = global);
    }
}

/// Enters the realm of `global`, which may be any object of that realm.
/// Returns what `leave_realm` takes to restore what was entered before.
pub fn enter_realm(global: *mut jsapi::JSObject) -> Option<usize> {
    let saved_handle = CURRENT_GLOBAL_HANDLE.with(|current| *current.borrow());
    let saved_realm = CURRENT_REALM.with(|current| *current.borrow());
    switch_realm_object(global);
    SAVED_REALMS.with(|saved| {
        let mut saved = saved.borrow_mut();
        saved.push((saved_handle, saved_realm));
        Some(saved.len() - 1)
    })
}

pub fn realm_principals(global: *mut jsapi::JSObject) -> *mut jsapi::JSPrincipals {
    REALMS.with_borrow(|realms| {
        realms.get(&(global as usize)).map_or(ptr::null_mut(), |realm| {
            realm.principals as *mut jsapi::JSPrincipals
        })
    })
}

/// Only resolved, unrelaxed HTTP(S) tuple origins share a token. Every other
/// context keeps V8's unique default, including on a later origin transition.
pub fn set_window_origin(global: *mut jsapi::JSObject, tuple: Option<&str>) {
    with_scope(|scope| {
        let id = REALMS.with_borrow(|realms| realms[&(global as usize)].context);
        let context = crate::V8_CONTEXTS.with_borrow(|contexts| v8::Local::new(scope, &contexts[&id]));
        if let Some(token) = tuple.and_then(|s| {
            v8::String::new_from_one_byte(scope, s.as_bytes(), v8::NewStringType::Internalized)
        }) {
            context.set_security_token(token.into());
        } else {
            context.use_default_security_token();
        }
    });
}

pub fn leave_realm(previous: Option<usize>) {
    let saved = previous.and_then(|index| {
        SAVED_REALMS.with(|saved| {
            let mut saved = saved.borrow_mut();
            if index == saved.len().checked_sub(1)? {
                saved.pop()
            } else {
                saved.get(index).copied()
            }
        })
    });
    let (handle, realm) = match saved {
        Some(saved) => saved,
        // A caller that saved nothing leaves the thread with no realm entered.
        None => (None, None),
    };
    CURRENT_GLOBAL_HANDLE.with(|current| *current.borrow_mut() = handle);
    CURRENT_GLOBAL_PTR.with(|global_ptr| {
        *global_ptr.borrow_mut() = handle
            .map(|g| g as *mut jsapi::JSObject)
            .unwrap_or(std::ptr::null_mut());
    });
    if realm.is_none() {
        CURRENT_REALM.with(|current| *current.borrow_mut() = None);
    } else if let Some(key) = realm {
        switch_realm(key);
    }
}

/// Evaluates `script` in the world of the host of the page whose global is
/// `page`, in the context of the page itself. The script runs with a `window`
/// of the world's own and inside a scope that holds the variables of the host,
/// so the page cannot see what it stores. Every other name is found on the
/// page. Returns `None` when the script failed, with its exception pending.
pub fn evaluate_in_host_world(page: *mut jsapi::JSObject, script: &str) -> Option<jsapi::JSVal> {
    run_in_host_world(page, script, crate::bindings_bridge::v8_to_jsval)
}

pub fn evaluate_in_host_world_for_embedder<'a>(
    page: *mut jsapi::JSObject,
    script: &str,
    rval: jsapi::MutableHandleValue<'a>,
) -> Option<ScriptReply<'a>> {
    run_in_host_world(page, script, |scope, value| {
        ScriptReply::capture(scope, value, rval)
    })
}

fn run_in_host_world<T>(
    page: *mut jsapi::JSObject,
    script: &str,
    finish: impl FnOnce(&v8::PinScope, v8::Local<v8::Value>) -> T,
) -> Option<T> {
    if !REALMS.with(|realms| realms.borrow().contains_key(&(page as usize))) {
        return None;
    }
    with_scope(|hs| {
        v8::tc_scope!(try_catch, hs);
        let run = (|| {
            let (scope, window) = host_world(try_catch, page)?;
            let source = v8::String::new(try_catch, HOST_WRAPPER)?;
            let wrapper = v8::Script::compile(try_catch, source, None)?.run(try_catch)?;
            let wrapper = v8::Local::<v8::Function>::try_from(wrapper).ok()?;
            let script = v8::String::new(try_catch, script)?;
            // The script sees the window of its world as `this`.
            wrapper.call(try_catch, window.into(), &[scope.into(), script.into()])
        })();
        // A script that failed leaves its exception for the caller to report.
        let exception = if run.is_some() {
            None
        } else {
            try_catch.exception()
        };
        let scope = try_catch;
        let Some(value) = run else {
            if let Some(exception) = exception {
                set_pending_exception(crate::bindings_bridge::v8_to_jsval(scope, exception));
            }
            return None;
        };
        Some(finish(scope, value))
    })
}

/// The function a script of the host runs in. Its two names start with
/// `__rv8_`, which the scope of the host leaves alone.
const HOST_WRAPPER: &str =
    "(function (__rv8_host, __rv8_script) { with (__rv8_host) { return eval(__rv8_script); } })";

/// Makes the world of the host of a page from the variables of the host and
/// the page itself.
///
/// `window` is the window of the world. It holds what the host stores on it
/// and the members of the window of the page, and it hides what the page
/// stored on its own window.
///
/// `scope` is what a script of the host runs inside. A name the host stored is
/// found there, and every other name on the page, except `eval` and names that
/// start with `__rv8_`.
///
/// Expose accessors and methods from the global and its WebIDL prototypes,
/// skipping named DOM elements on WindowProperties.
const HOST_WORLD: &str = r#"(function (store) {
  var page = globalThis;
  var pageWindow = window;
  var windowProto = Object.getPrototypeOf(page);
  var eventTargetProto = Object.getPrototypeOf(Object.getPrototypeOf(windowProto));
  var own = ['window', 'self', 'globalThis', 'top', 'parent', 'frames'];
  var isMember = function (key) {
    var d = Object.getOwnPropertyDescriptor(page, key) ??
      Object.getOwnPropertyDescriptor(windowProto, key) ??
      Object.getOwnPropertyDescriptor(eventTargetProto, key);
    return d !== undefined && (d.get !== undefined || d.set !== undefined ||
      typeof d.value === 'function');
  };
  var storeIt = function (target, key, value) { target[key] = value; return true; };
  var host = new Proxy(store, {
    get: function (target, key, receiver) {
      if (key in target) return target[key];
      if (own.indexOf(key) >= 0) return host;
      if (isMember(key)) return Reflect.get(pageWindow, key, receiver);
      return undefined;
    },
    set: storeIt,
    has: function (target, key) { return key !== Symbol.unscopables; }
  });
  var scope = new Proxy(store, {
    get: function (target, key) {
      if (key in target) return target[key];
      if (own.indexOf(key) >= 0) return host;
      return pageWindow[key];
    },
    set: storeIt,
    has: function (target, key) {
      return key !== Symbol.unscopables && key !== 'eval' &&
        !(typeof key === 'string' && key.indexOf('__rv8_') === 0);
    }
  });
  return [scope, host];
})"#;

thread_local! {
    /// The scope a script of the host runs inside and the window of that
    /// world, for each page by the handle of its global. Both hold the
    /// variables of the host, which page script has no way to reach.
    static HOST_WORLDS: RefCell<HashMap<usize, (v8::Global<v8::Object>, v8::Global<v8::Object>)>> =
        RefCell::new(HashMap::new());
    // A callback in a surviving realm may still use an escaped host receiver.
    static RETIRED_HOST_RECEIVERS: RefCell<Vec<(usize, v8::Weak<v8::Object>)>> =
        const { RefCell::new(Vec::new()) };
}

/// Only after the pipeline leaves ScriptThread's documents map: the embedder
/// can no longer evaluate host scripts there. History suspension is not exit.
pub fn retire_host_world(page: *mut jsapi::JSObject) {
    let Some((scope, window)) = HOST_WORLDS.with_borrow_mut(|worlds| worlds.remove(&(page as usize))) else {
        return;
    };
    with_scope(|hs| {
        RETIRED_HOST_RECEIVERS.with_borrow_mut(|receivers| {
            receivers.retain(|(_, receiver)| !receiver.is_empty());
            receivers.push((page as usize, v8::Weak::new(hs, &scope)));
            receivers.push((page as usize, v8::Weak::new(hs, &window)));
        });
    });
}

/// The scope a script of the host of `page` runs inside, and the window of
/// that world.
fn host_world<'s>(
    hs: &v8::PinScope<'s, '_>,
    page: *mut jsapi::JSObject,
) -> Option<(v8::Local<'s, v8::Object>, v8::Local<'s, v8::Object>)> {
    if let Some((scope, window)) =
        HOST_WORLDS.with(|worlds| worlds.borrow().get(&(page as usize)).cloned())
    {
        return Some((v8::Local::new(hs, scope), v8::Local::new(hs, window)));
    }
    let store = v8::Object::new(hs);
    let source = v8::String::new(hs, HOST_WORLD)?;
    let make = v8::Script::compile(hs, source, None)?.run(hs)?;
    let make = v8::Local::<v8::Function>::try_from(make).ok()?;
    let undefined = v8::undefined(hs).into();
    let made = make.call(hs, undefined, &[store.into()])?;
    let made = v8::Local::<v8::Array>::try_from(made).ok()?;
    let scope = made.get_index(hs, 0u32)?;
    let window = made.get_index(hs, 1u32)?;
    let (Ok(scope), Ok(window)) = (
        v8::Local::<v8::Object>::try_from(scope),
        v8::Local::<v8::Object>::try_from(window),
    ) else {
        return None;
    };
    HOST_WORLDS.with(|worlds| {
        worlds.borrow_mut().insert(
            page as usize,
            (v8::Global::new(hs, scope), v8::Global::new(hs, window)),
        );
    });
    Some((scope, window))
}

/// The page whose world of the host has `object` as its window or as the scope
/// a script of the host runs inside, when it is either. A bare call in a
/// script of the host receives the scope as `this`.
pub(crate) fn host_window_page(
    scope: &v8::PinScope,
    object: v8::Local<v8::Object>,
) -> Option<usize> {
    HOST_WORLDS.with(|worlds| {
        worlds
            .borrow()
            .iter()
            .find(|(_, (scope_object, window))| {
                v8::Local::new(scope, scope_object) == object
                    || v8::Local::new(scope, window) == object
            })
            .map(|(page, _)| *page)
    }).or_else(|| {
        RETIRED_HOST_RECEIVERS.with_borrow(|receivers| {
            receivers.iter().find_map(|(page, receiver)| (receiver == &object).then_some(*page))
        })
    })
}

/// Whether any world of the host has been made.
pub(crate) fn has_host_world() -> bool {
    HOST_WORLDS.with(|worlds| !worlds.borrow().is_empty()) ||
        RETIRED_HOST_RECEIVERS.with_borrow(|receivers| !receivers.is_empty())
}

const ARRAY_METHODS: [&str; 4] = ["values", "keys", "entries", "forEach"];

/// A realm: the V8 context its scripts run in, the prototypes its objects
/// take and its principals.
#[derive(Clone, Copy)]
struct Realm {
    context: usize,
    object_ctor: usize,
    object_proto: usize,
    function_proto: usize,
    error_proto: usize,
    iterator_proto: usize,
    array_methods: [usize; ARRAY_METHODS.len()],
    reflect_get: usize,
    reflect_set: usize,
    reflect_define: usize,
    reflect_set_proto: usize,
    principals: usize,
}

pub fn current_global_handle<'a>() -> jsapi::Handle<'a, *mut jsapi::JSObject> {
    CURRENT_GLOBAL_PTR.with(|current| {
        // SAFETY: `CURRENT_GLOBAL_PTR` outlives the returned handle for the active realm.
        unsafe { jsapi::Handle::from_raw(current.as_ptr() as *const *mut jsapi::JSObject) }
    })
}

pub fn set_window_proxy(window: *mut jsapi::JSObject, proxy: *mut jsapi::JSObject) -> bool {
    if window.is_null() || proxy.is_null() {
        return false;
    }
    HOT_RECEIVERS.set([None, None]);
    WINDOW_TO_PROXY.with(|windows| {
        windows.borrow_mut().insert(window as usize, proxy as usize);
    });
    PROXY_TO_WINDOW.with(|proxies| {
        proxies.borrow_mut().insert(proxy as usize, window as usize);
    });
    true
}

pub fn is_window_proxy(obj: *mut jsapi::JSObject) -> bool {
    !obj.is_null() && PROXY_TO_WINDOW.with(|proxies| proxies.borrow().contains_key(&(obj as usize)))
}

/// The window that `obj` stands for when it is a window proxy, else `obj`.
pub(crate) fn resolve_window_proxy(obj: *mut jsapi::JSObject) -> *mut jsapi::JSObject {
    if obj.is_null() {
        return obj;
    }
    PROXY_TO_WINDOW
        .with(|proxies| proxies.borrow().get(&(obj as usize)).copied())
        .map(|window| window as *mut jsapi::JSObject)
        .unwrap_or(obj)
}

/// V8 uses direct references across contexts. Check the destination window's
/// current origin before exposing it and never peel a script-created Proxy.
pub(crate) fn accessible_object(obj: *mut jsapi::JSObject, stop_at_window_proxy: bool) -> *mut jsapi::JSObject {
    if obj.is_null() || !isolate_ready() {
        return ptr::null_mut();
    }
    let target = resolve_window_proxy(obj);
    with_scope(|scope| {
        let caller = scope.get_current_context();
        let owner = object_local(scope, target)?.get_creation_context(scope)?;
        if owner != caller && owner.get_security_token(scope) != caller.get_security_token(scope) {
            return None;
        }
        Some(if stop_at_window_proxy { obj } else { target })
    }).unwrap_or(ptr::null_mut())
}

/// A value returned to script, not the target for defining native properties.
/// Use V8's global proxy for same-origin windows so writes reach the page.
/// Leave other origins behind Servo's separate WindowProxy.
pub(crate) fn object_value<'s>(
    scope: &v8::PinScope<'s, '_>,
    handle: *mut jsapi::JSObject,
) -> Option<v8::Local<'s, v8::Value>> {
    let window = resolve_window_proxy(handle);
    if window != handle {
        let current = scope.get_current_context();
        let global = object_local(scope, window)?;
        if global == current.global(scope) || global.get_creation_context(scope).is_some_and(|other| {
            other.get_security_token(scope) == current.get_security_token(scope)
        }) {
            return Some(global.into());
        }
    }
    object_local(scope, handle).map(Into::into)
}

fn is_dom_global(obj: *mut jsapi::JSObject) -> bool {
    let clasp = get_object_class(obj);
    if clasp.is_null() {
        return false;
    }
    // SAFETY: `get_object_class` returns a static `JSClass`/`JSClassDef` pointer.
    let flags = unsafe { (*clasp).flags };
    flags & jsapi::JSCLASS_IS_GLOBAL != 0
}

fn object_realm(obj: *mut jsapi::JSObject) -> Option<usize> {
    OBJECT_MAP.with_borrow(|map| {
        let mut handle = obj;
        for _ in 0..16 {
            let record = map.get(&(handle as usize))?;
            if !record.realm.is_null() {
                return Some(record.realm as usize);
            }
            handle = record.prototype;
        }
        None
    })
}

pub(crate) fn resolve_object_global(obj: *mut jsapi::JSObject) -> *mut jsapi::JSObject {
    let obj = resolve_window_proxy(obj);
    if obj.is_null() || is_dom_global(obj) {
        return obj;
    }
    object_realm(obj)
        .map(|global| resolve_window_proxy(global as *mut jsapi::JSObject))
        .filter(|global| is_dom_global(*global))
        .unwrap_or(ptr::null_mut())
}

pub fn function_global(function: *mut jsapi::JSObject) -> *mut jsapi::JSObject {
    with_scope(|scope| {
        let mut target = crate::bindings_bridge::object_local(scope, function)?;
        while let Ok(proxy) = target.try_cast::<v8::Proxy>() {
            target = proxy.get_target(scope).try_cast::<v8::Object>().ok()?;
        }
        let context = target.get_creation_context(scope)?;
        object_handle(scope, context.global(scope))
    }).unwrap_or(ptr::null_mut())
}

pub fn get_non_ccw_object_global(obj: *mut jsapi::JSObject) -> *mut jsapi::JSObject {
    if obj.is_null() {
        return ptr::null_mut();
    }
    if let Some(window) =
        PROXY_TO_WINDOW.with(|proxies| proxies.borrow().get(&(obj as usize)).copied())
    {
        return window as *mut jsapi::JSObject;
    }
    let global = resolve_object_global(obj);
    if !global.is_null() {
        return global;
    }
    if let Some(global) = object_realm(obj) {
        let global = resolve_object_global(global as *mut jsapi::JSObject);
        if !global.is_null() {
            return global;
        }
    }
    let current = current_global_object();
    if !current.is_null() && is_dom_global(current) {
        return current;
    }
    obj
}

/// Build a native array in one pass. Leave mixed sequences and threads without
/// an isolate to the caller's ordinary JSVal conversion.
pub fn try_number_array(
    numbers: impl ExactSizeIterator<Item = Option<f64>>,
) -> Option<jsapi::JSVal> {
    if !isolate_ready() {
        return None;
    }
    with_scope(|scope| {
        let mut values = Vec::with_capacity(numbers.len());
        for number in numbers {
            values.push(v8::Number::new(scope, number?).into());
        }
        let array = v8::Array::new_with_elements(scope, &values);
        Some(crate::bindings_bridge::v8_to_jsval(scope, array.into()))
    })
}

/// A script value for a sequence: an array with `values` in order. Without a
/// V8 isolate, which a thread that runs no script has, the value is an object
/// that holds them in the shim's tables.
pub fn sequence_to_jsval(values: Vec<jsapi::JSVal>) -> jsapi::JSVal {
    if !isolate_ready() {
        return jsapi::JSVal::from_object(new_array_object(values));
    }
    with_scope(|hs| {
        let mut converted = Vec::with_capacity(values.len());
        for value in &values {
            match crate::bindings_bridge::jsval_to_v8(hs, *value) {
                Some(value) => converted.push(value),
                None => return jsapi::JSVal::undefined(),
            }
        }
        let array = v8::Array::new_with_elements(hs, &converted);
        crate::bindings_bridge::v8_to_jsval(hs, array.into())
    })
}

// Resolve strings and temporary object roots before restoring the parent slot.
fn local_result<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    write: impl FnOnce(&mut jsapi::JSVal),
) -> Option<v8::Local<'s, v8::Value>> {
    let mut value = jsapi::JSVal::default();
    with_return_slot(&raw mut value, || {
        in_caller_scope(scope, || write(&mut value));
        crate::bindings_bridge::callback_value(scope, value)
    })
}

/// Primitive numbers need neither a temporary JSVal nor a nested return slot.
pub fn try_return_doubles(mut rval: jsapi::MutableHandleValue, items: &[f64]) -> bool {
    if !isolate_ready() || !is_return_slot(rval) {
        return false;
    }
    rval.set(with_scope(|scope| {
        let mut elements = Vec::with_capacity(items.len());
        for &item in items {
            elements.push(v8::Number::new(scope, item).into());
        }
        let array = v8::Array::new_with_elements(scope, &elements);
        jsapi::JSVal::from_object(store_return_object(scope, array.into()))
    }));
    true
}

/// Accept owned binding results as well as borrowed sequence members.
pub fn set_sequence<T>(
    mut rval: jsapi::MutableHandleValue,
    items: impl ExactSizeIterator<Item = T>,
    write: impl Fn(T, &mut jsapi::JSVal),
) {
    if !isolate_ready() || rval.ptr.is_null() || RETURN_SLOT.with_borrow(|s| s.ptr != rval.ptr) {
        let values = items
            .map(|item| {
                let mut value = jsapi::JSVal::default();
                write(item, &mut value);
                value
            })
            .collect();
        rval.set(sequence_to_jsval(values));
        return;
    }
    rval.set(with_scope(|scope| {
        let mut elements = Vec::with_capacity(items.len());
        for item in items {
            let Some(local) = local_result(scope, |value| write(item, value)) else {
                return jsapi::JSVal::undefined();
            };
            elements.push(local);
        }
        let array = v8::Array::new_with_elements(scope, &elements);
        jsapi::JSVal::from_object(store_return_object(scope, array.into()))
    }));
}

pub fn new_array_object(values: Vec<jsapi::JSVal>) -> *mut jsapi::JSObject {
    let obj = js_new_object();
    set_property_by_name(
        obj,
        c"length".as_ptr() as *const u8,
        jsapi::JSVal::from_uint32(values.len().min(u32::MAX as usize) as u32),
    );
    ARRAYS.with(|arrays| {
        arrays.borrow_mut().insert(obj as usize, values);
    });
    obj
}

pub fn is_array_object(obj: *mut jsapi::JSObject) -> bool {
    !obj.is_null() && ARRAYS.with(|arrays| arrays.borrow().contains_key(&(obj as usize)))
}

pub fn array_length(obj: *mut jsapi::JSObject) -> u32 {
    ARRAYS.with(|arrays| {
        arrays
            .borrow()
            .get(&(obj as usize))
            .map(|values| values.len().min(u32::MAX as usize) as u32)
            .unwrap_or(0)
    })
}

pub fn get_array_element(obj: *mut jsapi::JSObject, index: u32) -> Option<jsapi::JSVal> {
    ARRAYS.with(|arrays| {
        arrays
            .borrow()
            .get(&(obj as usize))
            .and_then(|values| values.get(index as usize).copied())
    })
}

pub fn set_array_element(obj: *mut jsapi::JSObject, index: u32, val: jsapi::JSVal) -> bool {
    if obj.is_null() || !is_array_object(obj) {
        return false;
    }
    ARRAYS.with(|arrays| {
        let mut arrays = arrays.borrow_mut();
        let values = arrays.entry(obj as usize).or_default();
        let index = index as usize;
        if values.len() <= index {
            values.resize(index + 1, jsapi::JSVal::undefined());
        }
        values[index] = val;
        set_property_by_name(
            obj,
            c"length".as_ptr() as *const u8,
            jsapi::JSVal::from_uint32(values.len().min(u32::MAX as usize) as u32),
        );
    });
    true
}


pub fn new_proxy_object(
    _cx: *mut jsapi::JSContext,
    handler: *const std::ffi::c_void,
    proto: *mut jsapi::JSObject,
    _flag: bool,
) -> *mut jsapi::JSObject {
    let registered = proxy_handler_extras()
        .lock()
        .ok()
        .and_then(|handlers| handlers.get(&(handler as usize)).copied());
    let obj = if registered.is_some() {
        with_scope(|scope| {
            let context = scope.get_current_context();
            let proxies = context.get_slot::<DomProxies>().unwrap_or_else(|| {
                let template = v8::ObjectTemplate::new(scope);
                assert!(template.set_internal_field_count(1));
                let proxies = std::rc::Rc::new(DomProxies {
                    template: v8::Global::new(scope, template),
                    traps: RefCell::new(HashMap::new()),
                    indexed: Default::default(),
                    all: Default::default(),
                    definer: Default::default(),
                });
                context.set_slot(proxies.clone());
                proxies
            });
            // SAFETY: registered handlers are allocated by create_proxy_handler and never freed.
            let handler = unsafe { &*handler.cast::<DomProxyHandler>() };
            if (handler.traps.indexed.is_some() && handler.traps.named.is_none())
                || (handler.traps.indexed == Some(false) && handler.traps.call.is_some())
            {
                return indexed::create(scope, &proxies, handler);
            }
            let native_definer = is_dataset(&handler.traps) || handler.traps.supports_name.is_some();
            let template = if native_definer {
                proxies.definer.get_or_init(|| {
                    let t = v8::ObjectTemplate::new(scope);
                    assert!(t.set_internal_field_count(2));
                    t.set_named_property_handler(v8::NamedPropertyHandlerConfiguration::new()
                        .flags(v8::PropertyHandlerFlags::ONLY_INTERCEPT_STRINGS)
                        .definer(define_name));
                    t.set_indexed_property_handler(v8::IndexedPropertyHandlerConfiguration::new()
                        .definer(define_index));
                    v8::Global::new(scope, t)
                })
            } else {
                &proxies.template
            };
            let template = v8::Local::new(scope, template);
            let target = template.new_instance(scope).expect("create DOM proxy target");
            // Only the proxy escapes to JS. Its private target carries the same
            // handle for traps without a second entry in the V8 identity map.
            let traps = dom_proxy_traps(scope, handler, native_definer).expect("create DOM proxy traps");
            let proxy = v8::Proxy::new(scope, target, traps).expect("create DOM proxy");
            let handle = store_object(scope, proxy.into());
            let data = v8::External::new(scope, handle.cast());
            assert!(target.set_internal_field(0, data.into()));
            if native_definer {
                target.set_aligned_pointer_in_internal_field(1, std::ptr::from_ref(handler).cast(), 0);
            }
            handle
        })
    } else {
        js_new_object()
    };
    let extra = registered.or_else(|| last_proxy_handler_extra().lock().ok().and_then(|last| *last));
    if let Some(extra) = extra {
        if let Ok(mut extras) = proxy_object_extras().lock() {
            extras.insert(obj as usize, extra);
        }
    }
    if is_dom_global(proto) {
        set_window_proxy(proto, obj);
    }
    set_prototype(obj, proto)
}

// ── DOM proxies ──────────────────────────────────────────────────────────────

struct DomProxies {
    template: v8::Global<v8::ObjectTemplate>,
    traps: RefCell<HashMap<usize, v8::Global<v8::Object>>>,
    indexed: std::cell::OnceCell<v8::Global<v8::ObjectTemplate>>,
    all: std::cell::OnceCell<v8::Global<v8::ObjectTemplate>>,
    definer: std::cell::OnceCell<v8::Global<v8::ObjectTemplate>>,
}

fn dom_proxy_traps<'s>(
    hs: &v8::PinScope<'s, '_>,
    handler: *const DomProxyHandler,
    native_definer: bool,
) -> Option<v8::Local<'s, v8::Object>> {
    let proxies = hs.get_current_context().get_slot::<DomProxies>()?;
    let key = handler as usize;
    if let Some(traps) = proxies.traps.borrow().get(&key) {
        return Some(v8::Local::new(hs, traps));
    }
    let traps = v8::Object::new(hs);
    traps.set_prototype(hs, v8::null(hs).into())?;
    let data = v8::External::new(hs, handler.cast_mut().cast()).into();
    let functions = [
        ("get", v8::Function::builder(proxy_get).data(data).build(hs)),
        ("set", v8::Function::builder(proxy_set).data(data).build(hs)),
        ("has", v8::Function::builder(proxy_has).data(data).build(hs)),
        (
            "deleteProperty",
            v8::Function::builder(proxy_delete).data(data).build(hs),
        ),
        (
            "ownKeys",
            v8::Function::builder(proxy_own_keys).data(data).build(hs),
        ),
        (
            "getOwnPropertyDescriptor",
            v8::Function::builder(proxy_descriptor).data(data).build(hs),
        ),
    ];
    // A JS trap cannot accept configurable:false for a configurable DOM property.
    if !native_definer {
        let name = v8::String::new(hs, "defineProperty")?;
        traps.set(hs, name.into(), v8::Function::builder(proxy_define).data(data).build(hs)?.into())?;
    }
    for (name, function) in functions {
        let name = v8::String::new(hs, name)?;
        traps.set(hs, name.into(), function?.into())?;
    }
    proxies.traps.borrow_mut().insert(key, v8::Global::new(hs, traps));
    Some(traps)
}

/// A function of the page's `Reflect` object.
fn reflect_function<'s>(
    scope: &v8::PinScope<'s, '_>,
    name: &str,
) -> Option<v8::Local<'s, v8::Function>> {
    let global = scope.get_current_context().global(scope);
    let reflect_name = v8::String::new(scope, "Reflect")?;
    let reflect = global
        .get(scope, reflect_name.into())
        .and_then(|value| value.to_object(scope))?;
    let function_name = v8::String::new(scope, name)?;
    let function = reflect.get(scope, function_name.into())?;
    v8::Local::<v8::Function>::try_from(function).ok()
}

/// `Reflect.get(target, key, receiver)`: the value of `key` found from `target`,
/// with an accessor called on `receiver`.
pub(crate) fn reflect_get<'s>(
    scope: &v8::PinScope<'s, '_>,
    target: v8::Local<'_, v8::Object>,
    key: v8::Local<'_, v8::Value>,
    receiver: v8::Local<'_, v8::Value>,
) -> Option<v8::Local<'s, v8::Value>> {
    if let Ok(receiver) = v8::Local::<v8::Object>::try_from(receiver) {
        return target.get_with_receiver(scope, key, receiver);
    }
    let get = realm_function(scope, |realm| realm.reflect_get)?;
    get.call(scope, target.into(), &[target.into(), key, receiver])
}

fn realm_function<'s>(
    scope: &v8::PinScope<'s, '_>,
    member: impl FnOnce(&Realm) -> usize,
) -> Option<v8::Local<'s, v8::Function>> {
    let global = current_global_object() as usize;
    let handle = REALMS.with_borrow(|realms| realms.get(&global).map(member))?;
    object_local(scope, handle as *mut jsapi::JSObject)?.try_cast().ok()
}

pub(crate) fn realm_array_method<'s>(
    scope: &v8::PinScope<'s, '_>,
    name: &str,
) -> Option<v8::Local<'s, v8::Value>> {
    let index = ARRAY_METHODS.iter().position(|key| *key == name)?;
    Some(realm_function(scope, |realm| realm.array_methods[index])?.into())
}

/// `Reflect.set(target, key, value, receiver)`: whether the assignment took.
fn reflect_set<'s>(
    scope: &v8::PinScope<'s, '_>,
    target: v8::Local<'_, v8::Object>,
    key: v8::Local<'_, v8::Value>,
    value: v8::Local<'_, v8::Value>,
    receiver: v8::Local<'_, v8::Value>,
) -> Option<v8::Local<'s, v8::Value>> {
    // V8's SetWithReceiver reports success even for rejected non-strict writes.
    // Proxy [[Set]] needs the actual boolean, including for frozen properties.
    realm_function(scope, |realm| realm.reflect_set)?.call(
        scope,
        target.into(),
        &[target.into(), key, value, receiver],
    )
}

/// The handler is shared. The target holds the per-instance DOM handle.
fn proxy_trap_data(
    scope: &v8::PinScope,
    args: &v8::FunctionCallbackArguments,
) -> Option<(*mut jsapi::JSObject, *const DomProxyHandler)> {
    let external = v8::Local::<v8::External>::try_from(args.data()).ok()?;
    let target = v8::Local::<v8::Object>::try_from(args.get(0)).ok()?;
    let handle = v8::Local::<v8::External>::try_from(target.get_internal_field(scope, 0)?).ok()?;
    Some((handle.value().cast(), external.value().cast()))
}

/// The item that a numeric key asks for, such as `"3"` for `nodes[3]`.
fn array_index(scope: &v8::PinScope, key: v8::Local<v8::Value>) -> Option<u32> {
    let key = v8::Local::<v8::String>::try_from(key).ok()?;
    let mut units = [0u16; 10];
    let digits = units.get_mut(..key.length())?;
    key.write_v2(scope, 0, digits, v8::WriteFlags::empty());
    if digits.len() > 1 && digits[0] == 48 {
        return None;
    }
    let mut index = 0u64;
    for unit in digits.iter() {
        let digit = unit.wrapping_sub(48);
        if digit > 9 {
            return None;
        }
        index = index * 10 + u64::from(digit);
    }
    (!digits.is_empty() && index < u64::from(u32::MAX)).then_some(index as u32)
}

/// The identifier that a trap's key stands for: a number for an item of a
/// collection, else a name.
fn property_id(scope: &v8::PinScope, key: v8::Local<v8::Value>) -> Option<jsapi::jsid> {
    if key.is_symbol() {
        return None;
    }
    if let Some(index) = array_index(scope, key) {
        return Some(jsapi::jsid::from_int(index as i32));
    }
    Some(jsapi::jsid::from_string(store_string(scope, key.to_string(scope)?)))
}

/// Calls the binding's `get` trap. Returns `None` when the binding refused,
/// after throwing its reason.
fn native_get<'s>(
    scope: &v8::PinScope<'s, '_>,
    handle: *mut jsapi::JSObject,
    traps: &crate::glue::ProxyTraps,
    target: v8::Local<v8::Object>,
    receiver: v8::Local<v8::Value>,
    id: jsapi::jsid,
) -> Option<v8::Local<'s, v8::Value>> {
    let get = traps.get?;
    // A normal read already has the receiver's handle. Reflect.get and
    // inherited reads can supply a different receiver, including another proxy.
    let receiver = match v8::Local::<v8::Proxy>::try_from(receiver) {
        Ok(proxy) if proxy.get_target(scope) == target => jsapi::JSVal::from_object(handle),
        _ => crate::bindings_bridge::v8_to_jsval(scope, receiver),
    };
    let read = |value: &mut jsapi::JSVal| {
        // SAFETY: each handle points at a value that lives for the call.
        let ok = unsafe {
            get(
                crate::bindings_bridge::dummy_cx(),
                jsapi::Handle::from_raw(&handle as *const *mut jsapi::JSObject),
                jsapi::Handle::from_raw(&receiver as *const jsapi::JSVal),
                jsapi::Handle::from_raw(&id as *const jsapi::jsid),
                jsapi::MutableHandle::from_raw(&raw mut *value),
            )
        };
        if !ok {
            crate::bindings_bridge::throw_pending(scope);
            return None;
        }
        Some(*value)
    };
    let mut value = jsapi::JSVal::undefined();
    // DOMStringMap writes the named result directly to vp. Consume transient
    // text before restoring the surrounding return slot, including on reentry.
    if is_dataset(traps) {
        return with_return_slot(&raw mut value, || {
            crate::bindings_bridge::callback_value(scope, read(&mut value)?)
        });
    }
    crate::bindings_bridge::jsval_to_v8(scope, read(&mut value)?)
}

// A proxy in the prototype chain owns the lookup. Hand off to its get or
// has trap without probing its descriptors or invoking any getters first.
fn shadows_named_property<'s>(
    scope: &v8::PinScope<'s, '_>,
    mut object: v8::Local<'s, v8::Object>,
    key: v8::Local<v8::Name>,
) -> Option<bool> {
    loop {
        if object.is_proxy() || object.has_own_property(scope, key)? {
            return Some(true);
        }
        let proto = object.get_prototype(scope)?;
        if proto.is_null() {
            return Some(false);
        }
        object = proto.try_cast().ok()?;
    }
}

fn proxy_get(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    in_caller_scope(scope, || {
        let Some((handle, handler)) = proxy_trap_data(scope, &args) else {
            return;
        };
        let Ok(target) = v8::Local::<v8::Object>::try_from(args.get(0)) else {
            return;
        };
        let key = args.get(1);
        let receiver = args.get(2);
        // An item of a collection comes from the binding.
        let traps = unsafe { &(*handler).traps };
        if traps.indexed.is_some() && let Some(index) = array_index(scope, key) {
            if let Some(value) = native_get(
                scope,
                handle,
                traps,
                target,
                receiver,
                jsapi::jsid::from_int(index as i32),
            ) {
                rv.set(value);
            }
            return;
        }
        // An own property on Servo's expando shadows inherited methods such
        // as Object.prototype.toString. Let the binding check access to it.
        let shadows = || {
            let expando = get_proxy_private(handle);
            if !expando.is_object() {
                return false;
            }
            let Ok(key) = v8::Local::<v8::Name>::try_from(key) else {
                return false;
            };
            object_local(scope, expando.to_object())
                .is_some_and(|object| object.has_own_property(scope, key) == Some(true))
        };
        let ordinary = if key.is_symbol() {
            true
        } else if traps.override_builtins {
            v8::Local::<v8::Name>::try_from(key).is_ok_and(|name| {
                target.has_own_property(scope, name) == Some(true)
            })
        } else if traps.named.is_some() {
            let Ok(name) = key.try_cast::<v8::Name>() else { return };
            let Some(found) = shadows_named_property(scope, target, name) else { return };
            found && !shadows()
        } else {
            let Some(found) = target.has(scope, key) else { return };
            found && !shadows()
        };
        if ordinary {
            if let Some(value) = reflect_get(scope, target, key, receiver) {
                rv.set(value);
            }
            return;
        }
        // Anything else, such as a style by its name, comes from the binding.
        if let Some(id) = binding_id(scope, key, traps) {
            if let Some(value) = native_get(scope, handle, traps, target, receiver, id) {
                rv.set(value);
            }
        }
    });
}

fn proxy_set(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    in_caller_scope(scope, || {
        let Some((handle, handler)) = proxy_trap_data(scope, &args) else {
            return;
        };
        let Ok(target) = v8::Local::<v8::Object>::try_from(args.get(0)) else {
            return;
        };
        let key = args.get(1);
        // A direct WebIDL setter takes priority over inherited JS accessors.
        // An object inheriting from the collection instead defines its own property.
        let traps = unsafe { &(*handler).traps };
        if key.is_string() && (traps.named == Some(true) || traps.indexed == Some(true))
            && v8::Local::<v8::Proxy>::try_from(args.get(3))
                .is_ok_and(|proxy| proxy.get_target(scope) == target)
            && let Some(id) = binding_id(scope, key, traps)
        {
            let kind = if traps.indexed.is_some() && id.is_int() { traps.indexed } else { traps.named };
            if kind == Some(true) {
                if let Some(done) = binding_set(scope, traps, handle, id, args.get(2)) {
                    rv.set_bool(done);
                }
                return;
            }
        }
        if traps.set.is_none() || target.has(scope, key) == Some(true) {
            if let Some(done) = reflect_set(scope, target, key, args.get(2), args.get(3)) {
                rv.set(done);
            }
            return;
        }
        let Some(set) = traps.set else {
            return;
        };
        let Some(id) = property_id(scope, key) else {
            return;
        };
        let value = crate::bindings_bridge::v8_to_jsval(scope, args.get(2));
        let receiver = crate::bindings_bridge::v8_to_jsval(scope, args.get(3));
        let mut result = jsapi::ObjectOpResult { code_: 0 };
        // SAFETY: each handle points at a value that lives for the call.
        let ok = unsafe {
            set(
                crate::bindings_bridge::dummy_cx(),
                jsapi::Handle::from_raw(&handle as *const *mut jsapi::JSObject),
                jsapi::Handle::from_raw(&id as *const jsapi::jsid),
                jsapi::Handle::from_raw(&value as *const jsapi::JSVal),
                jsapi::Handle::from_raw(&receiver as *const jsapi::JSVal),
                &mut result,
            )
        };
        if !ok {
            crate::bindings_bridge::throw_pending(scope);
        } else {
            rv.set(v8::Boolean::new(scope, true).into());
        }
    });
}

fn proxy_has(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    in_caller_scope(scope, || {
        let Some((handle, handler)) = proxy_trap_data(scope, &args) else {
            return;
        };
        let key = args.get(1);
        let Ok(target) = v8::Local::<v8::Object>::try_from(args.get(0)) else {
            return;
        };
        let traps = unsafe { &(*handler).traps };
        if traps.named.is_some() && !key.is_symbol() {
            let Some(id) = binding_id(scope, key, traps) else { return };
            match binding_has(scope, traps, handle, id) {
                Some(true) => return rv.set_bool(true),
                Some(false) => {},
                None => return,
            }
        }
        let Some(found) = target.has(scope, key) else { return };
        if found || traps.named.is_some() || key.is_symbol() {
            rv.set_bool(found);
        } else if let Some(id) = binding_id(scope, key, traps)
            && let Some(found) = binding_has(scope, traps, handle, id)
        {
            rv.set_bool(found);
        }
    });
}

fn binding_has(
    scope: &mut v8::PinScope,
    traps: &crate::glue::ProxyTraps,
    handle: *mut jsapi::JSObject,
    id: jsapi::jsid,
) -> Option<bool> {
    check_presence(scope, traps.has.or(traps.hasOwn)?, handle, id)
}

fn check_presence(
    scope: &mut v8::PinScope,
    check: crate::glue::PropertyPresence,
    handle: *mut jsapi::JSObject,
    id: jsapi::jsid,
) -> Option<bool> {
    let mut found = false;
    // SAFETY: the binding receives handles that live through this call.
    let ok = unsafe {
        check(
            crate::bindings_bridge::dummy_cx(),
            jsapi::Handle::from_raw(&raw const handle),
            jsapi::Handle::from_raw(&raw const id),
            &mut found,
        )
    };
    if !ok {
        crate::bindings_bridge::throw_pending(scope);
        return None;
    }
    Some(found)
}

fn binding_set(
    scope: &mut v8::PinScope,
    traps: &crate::glue::ProxyTraps,
    handle: *mut jsapi::JSObject,
    id: jsapi::jsid,
    value: v8::Local<v8::Value>,
) -> Option<bool> {
    let mut desc = jsapi::PropertyDescriptor::default();
    desc.set_data_descriptor(handle, crate::bindings_bridge::v8_to_jsval(scope, value), 0);
    let mut result = jsapi::ObjectOpResult { code_: 0 };
    // SAFETY: the generated setter only borrows these handles for the call.
    let ok = unsafe {
        (traps.defineProperty?)(
            crate::bindings_bridge::dummy_cx(),
            jsapi::Handle::from_raw(&raw const handle),
            jsapi::Handle::from_raw(&raw const id),
            jsapi::Handle::from_raw(&raw const desc),
            &mut result,
        )
    };
    if !ok {
        crate::bindings_bridge::throw_pending(scope);
        return None;
    }
    Some(result.code_ == 0)
}

fn is_dataset(traps: &crate::glue::ProxyTraps) -> bool {
    traps.indexed.is_none() && traps.named == Some(true) && traps.override_builtins && traps.named_deleter
}

fn binding_id(
    scope: &v8::PinScope,
    key: v8::Local<v8::Value>,
    traps: &crate::glue::ProxyTraps,
) -> Option<jsapi::jsid> {
    // A named-only key is a string even when V8 treats it as an array index.
    // Passing 4294967294 through jsid::from_int would turn it into "-2".
    if traps.indexed.is_none() && traps.named.is_some() {
        let name = key.try_cast::<v8::String>().ok()?;
        return Some(jsapi::jsid::from_string(store_string(scope, name)));
    }
    property_id(scope, key)
}

fn define_index(
    scope: &mut v8::PinScope,
    index: u32,
    desc: &v8::PropertyDescriptor,
    args: v8::PropertyCallbackArguments,
    rv: v8::ReturnValue<v8::Boolean>,
) -> v8::Intercepted {
    define_data(scope, jsapi::jsid::from_int(index as i32), desc, args, rv)
}

fn define_name(
    scope: &mut v8::PinScope,
    key: v8::Local<v8::Name>,
    desc: &v8::PropertyDescriptor,
    args: v8::PropertyCallbackArguments,
    rv: v8::ReturnValue<v8::Boolean>,
) -> v8::Intercepted {
    let Ok(name) = key.try_cast::<v8::String>() else { return v8::Intercepted::kNo };
    if args.holder().has_real_named_property(scope, key) == Some(true) {
        return v8::Intercepted::kNo;
    }
    let id = jsapi::jsid::from_string(store_string(scope, name));
    define_data(scope, id, desc, args, rv)
}

fn define_data(
    scope: &mut v8::PinScope,
    id: jsapi::jsid,
    desc: &v8::PropertyDescriptor,
    args: v8::PropertyCallbackArguments,
    mut rv: v8::ReturnValue<v8::Boolean>,
) -> v8::Intercepted {
    let holder = args.holder();
    // SAFETY: only the definer template installs these callbacks. Field 1 holds
    // the registered, process-lifetime handler before the proxy escapes.
    let traps = unsafe { &(*holder.get_aligned_pointer_from_internal_field(1, 0).cast::<DomProxyHandler>()).traps };
    let Some(handle) = holder.get_internal_field(scope, 0).and_then(|v| v.try_cast::<v8::External>().ok()) else {
        rv.set_bool(false);
        return v8::Intercepted::kYes;
    };
    let handle = handle.value().cast();
    if id.is_string() && let Some(check) = traps.supports_name {
        if in_caller_scope(scope, || check_presence(scope, check, handle, id)) == Some(false) {
            return v8::Intercepted::kNo;
        }
        rv.set_bool(false);
        return v8::Intercepted::kYes;
    }
    let id = if id.is_int() && traps.indexed.is_none() {
        jsapi::jsid::from_string(strings::from_str(&(id.to_int() as u32).to_string()))
    } else { id };
    let success = in_caller_scope(scope, || {
        let value = if desc.has_value() {
            desc.value()
        } else if desc.has_writable() {
            v8::undefined(scope).into()
        } else {
            return Some(false);
        };
        binding_set(scope, traps, handle, id, value)
    });
    rv.set_bool(success == Some(true));
    v8::Intercepted::kYes
}

fn proxy_define(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    in_caller_scope(scope, || {
        let target = v8::Local::<v8::Object>::try_from(args.get(0)).ok()?;
        let key = v8::Local::<v8::Name>::try_from(args.get(1)).ok()?;
        let descriptor = v8::Local::<v8::Object>::try_from(args.get(2)).ok()?;
        let (handle, handler) = proxy_trap_data(scope, &args)?;
        // SAFETY: the handler was installed by make_dom_proxy.
        let traps = unsafe { &(*handler).traps };
        let indexed = traps.indexed.is_some() && array_index(scope, key.into()).is_some();
        let kind = if indexed { traps.indexed } else { traps.named };
        if let Some(writable) = kind && !key.is_symbol() && !target.has_own_property(scope, key)? {
            let id = property_id(scope, key.into())?;
            if writable {
                let value = v8::String::new(scope, "value")?;
                if !descriptor.has_own_property(scope, value.into())? {
                    rv.set_bool(false);
                    return Some(());
                }
                let value = descriptor.get(scope, value.into())?;
                rv.set_bool(binding_set(scope, traps, handle, id, value)?);
                return Some(());
            }
            // An unsupported index is still reserved. An absent name is not.
            if indexed || binding_has(scope, traps, handle, id)? {
                rv.set_bool(false);
                return Some(());
            }
        }
        let define = realm_function(scope, |realm| realm.reflect_define)?;
        rv.set(define.call(scope, target.into(), &[target.into(), key.into(), descriptor.into()])?);
        Some(())
    });
}

fn proxy_delete(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    in_caller_scope(scope, || {
        let target = v8::Local::<v8::Object>::try_from(args.get(0)).ok()?;
        let key = v8::Local::<v8::Name>::try_from(args.get(1)).ok()?;
        let (handle, handler) = proxy_trap_data(scope, &args)?;
        // SAFETY: make_dom_proxy installs a live handler on this target.
        let traps = unsafe { &(*handler).traps };
        let deleted = if key.is_symbol() || target.has_own_property(scope, key)?
            || (traps.indexed.is_none() && traps.named.is_none()) {
            target.delete(scope, key.into())?
        } else {
            let id = binding_id(scope, key.into(), traps)?;
            let indexed = traps.indexed.is_some() && id.is_int();
            if indexed || traps.named.is_some() {
                if !binding_has(scope, traps, handle, id)? {
                    rv.set_bool(true);
                    return Some(());
                }
                if indexed || !traps.named_deleter {
                    rv.set_bool(false);
                    return Some(());
                }
            } else if traps.indexed.is_some() {
                rv.set_bool(true);
                return Some(());
            }
            let mut result = jsapi::ObjectOpResult { code_: 0 };
            // SAFETY: the handles and result live through the binding call.
            let ok = unsafe {
                (traps.delete_?)(
                    crate::bindings_bridge::dummy_cx(),
                    jsapi::Handle::from_raw(&raw const handle),
                    jsapi::Handle::from_raw(&raw const id),
                    &mut result,
                )
            };
            if !ok {
                crate::bindings_bridge::throw_pending(scope);
                return None;
            }
            result.code_ == 0
        };
        rv.set_bool(deleted);
        Some(())
    });
}

fn binding_keys(
    scope: &v8::PinScope,
    handle: *mut jsapi::JSObject,
    traps: &crate::glue::ProxyTraps,
) -> Option<Vec<jsapi::jsid>> {
    let mut ids = Vec::new();
    if let Some(own_keys) = traps.ownPropertyKeys {
        // SAFETY: the handle and vector live through the binding call.
        let ok = unsafe {
            own_keys(
                crate::bindings_bridge::dummy_cx(),
                jsapi::Handle::from_raw(&raw const handle),
                &mut ids,
            )
        };
        if !ok {
            crate::bindings_bridge::throw_pending(scope);
            return None;
        }
    }
    Some(ids)
}

fn proxy_own_keys(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    in_caller_scope(scope, || {
        let target = v8::Local::<v8::Object>::try_from(args.get(0)).ok()?;
        let (handle, handler) = proxy_trap_data(scope, &args)?;
        let traps = unsafe { &(*handler).traps };
        let ids = binding_keys(scope, handle, traps)?;
        // Keep WebIDL order, coalescing numeric names with indices and preserving symbols.
        let keys = v8::Set::new(scope);
        for id in ids {
            if let Some(name) = property_name_from_jsid(id) {
                let key = v8::String::new(scope, &name)?;
                // Only visible names precede expandos. A masked name must not
                // reserve the expando's position in the ordered set.
                if id.is_string() && traps.named.is_some() {
                    let hidden = if traps.override_builtins {
                        target.has_own_property(scope, key.into())?
                    } else {
                        shadows_named_property(scope, target, key.into())?
                    };
                    if hidden {
                        continue;
                    }
                }
                keys.add(scope, key.into())?;
            }
        }
        let options = v8::GetPropertyNamesArgs {
            property_filter: v8::PropertyFilter::ALL_PROPERTIES,
            key_conversion: v8::KeyConversionMode::ConvertToString,
            ..Default::default()
        };
        let own = target.get_own_property_names(scope, options)?;
        for index in 0..own.length() {
            keys.add(scope, own.get_index(scope, index)?)?;
        }
        rv.set(keys.as_array(scope).into());
        Some(())
    });
}

fn binding_descriptor(
    scope: &v8::PinScope,
    handle: *mut jsapi::JSObject,
    traps: &crate::glue::ProxyTraps,
    id: jsapi::jsid,
) -> Option<jsapi::PropertyDescriptor> {
    let mut desc = jsapi::PropertyDescriptor::default();
    fill_binding_descriptor(scope, handle, traps, id, &mut desc)?;
    Some(desc)
}

fn fill_binding_descriptor(
    scope: &v8::PinScope,
    handle: *mut jsapi::JSObject,
    traps: &crate::glue::ProxyTraps,
    id: jsapi::jsid,
    desc: &mut jsapi::PropertyDescriptor,
) -> Option<()> {
    let mut is_none = true;
    // SAFETY: all handles and outputs live through the binding call.
    let ok = unsafe {
        (traps.getOwnPropertyDescriptor?)(
            crate::bindings_bridge::dummy_cx(),
            jsapi::Handle::from_raw(&raw const handle),
            jsapi::Handle::from_raw(&raw const id),
            jsapi::MutableHandle::from_raw(&raw mut *desc),
            &mut is_none,
        )
    };
    if !ok {
        crate::bindings_bridge::throw_pending(scope);
        return None;
    }
    (!is_none).then_some(())
}

fn proxy_descriptor(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    in_caller_scope(scope, || {
        let target = v8::Local::<v8::Object>::try_from(args.get(0)).ok()?;
        let key = v8::Local::<v8::Name>::try_from(args.get(1)).ok()?;
        let own = target.get_own_property_descriptor(scope, key)?;
        if !own.is_undefined() {
            rv.set(own);
            return Some(());
        }
        let (handle, handler) = proxy_trap_data(scope, &args)?;
        let traps = unsafe { &(*handler).traps };
        let id = binding_id(scope, key.into(), traps)?;
        let desc = binding_descriptor(scope, handle, traps, id)?;
        let descriptor = v8::Object::with_prototype_and_properties(
            scope,
            v8::null(scope).into(),
            &[
                v8::String::new(scope, "value")?.into(),
                v8::String::new(scope, "writable")?.into(),
                v8::String::new(scope, "enumerable")?.into(),
                v8::String::new(scope, "configurable")?.into(),
            ],
            &[
                crate::bindings_bridge::jsval_to_v8(scope, desc.value())?,
                v8::Boolean::new(scope, desc.writable_()).into(),
                v8::Boolean::new(scope, desc.enumerable_()).into(),
                v8::Boolean::new(scope, desc.configurable_()).into(),
            ],
        );
        rv.set(descriptor.into());
        Some(())
    });
}

pub fn js_new_function(
    cx: *mut jsapi::JSContext,
    native: Option<jsapi::NativeCallback>,
    _nargs: u32,
    _flags: u32,
    _name: Option<String>,
) -> *mut jsapi::JSFunction {
    let obj = js_new_object();
    if let Some(native) = native {
        FUNCTION_NATIVES.with(|m| {
            m.borrow_mut().insert(obj as usize, native);
        });
    }
    if !cx.is_null() {
        FUNCTION_CONTEXTS.with(|m| {
            m.borrow_mut().insert(obj as usize, cx as usize);
        });
    }
    let fun = allocate_function_handle();
    FUNCTION_OBJECTS.with(|m| {
        m.borrow_mut().insert(fun as usize, obj as usize);
    });
    fun
}

pub fn get_function_object(fun: *mut jsapi::JSFunction) -> *mut jsapi::JSObject {
    if fun.is_null() {
        return ptr::null_mut();
    }
    FUNCTION_OBJECTS.with(|m| {
        m.borrow()
            .get(&(fun as usize))
            .copied()
            .map(|obj| obj as *mut jsapi::JSObject)
            .unwrap_or(ptr::null_mut())
    })
}

pub fn set_function_native_reserved(obj: *mut jsapi::JSObject, slot: usize, val: jsapi::JSVal) {
    set_reserved_slot(obj, slot as u32, val)
}

pub fn get_function_native_reserved(obj: *mut jsapi::JSObject, slot: usize) -> jsapi::JSVal {
    get_reserved_slot(obj, slot as u32)
}

pub fn set_prototype(
    obj: *mut jsapi::JSObject,
    proto: *mut jsapi::JSObject,
) -> *mut jsapi::JSObject {
    if obj.is_null() {
        return ptr::null_mut();
    }
    // An upgrade can target a non-extensible element. Do not publish its new
    // prototype or inferred realm until V8 has accepted the transition.
    if isolate_ready() && !proto.is_null() {
        let changed = with_scope(|hs| {
            let object = object_local(hs, obj)?;
            // V8 creates the immutable global chain before WebIDL populates it.
            if object == hs.get_current_context().global(hs) {
                return Some(true);
            }
            let parent = object_local(hs, proto)?;
            v8::tc_scope!(scope, hs);
            // Object::SetPrototype suppresses exceptions thrown by proxy traps.
            let result = if object.is_proxy() {
                realm_function(scope, |realm| realm.reflect_set_proto)?
                    .call(scope, object.into(), &[object.into(), parent.into()])
                    .map(|value| value.is_true())
            } else {
                object.set_prototype(scope, parent.into())
            };
            if scope.has_terminated() {
                return None;
            }
            if let Some(exception) = scope.exception() {
                set_pending_exception(crate::bindings_bridge::v8_to_jsval(scope, exception));
                return None;
            }
            // V8 can reject a non-extensible target without throwing.
            Some(result.unwrap_or(false))
        });
        if changed != Some(true) {
            if changed == Some(false) {
                throw_error(false, "Cannot set the object's prototype");
            }
            return ptr::null_mut();
        }
    }
    OBJECT_MAP.with_borrow_mut(|map| {
        if let Some(record) = map.get_mut(&(obj as usize)) {
            record.prototype = proto;
            if record.realm.is_null() && !proto.is_null() {
                let realm = map.get(&(proto as usize)).map_or(ptr::null_mut(), |p| p.realm);
                map.get_mut(&(obj as usize)).unwrap().realm = realm;
            }
        }
    });
    obj
}

/// Inspect the descriptor without running a getter on a WebIDL holder.
fn own_method<'s>(
    hs: &v8::PinScope<'s, '_>,
    holder: v8::Local<'s, v8::Object>,
    key: v8::Local<'s, v8::Name>,
) -> Option<v8::Local<'s, v8::Value>> {
    let desc = holder
        .get_own_property_descriptor(hs, key)?
        .try_cast::<v8::Object>()
        .ok()?;
    let value = v8::String::new(hs, "value")?;
    desc.has_own_property(hs, value.into())?.then_some(())?;
    desc.get(hs, value.into()).filter(|v| v.is_function())
}

pub fn get_prototype(obj: *mut jsapi::JSObject) -> *mut jsapi::JSObject {
    if obj.is_null() {
        return ptr::null_mut();
    }
    OBJECT_MAP.with_borrow(|map| {
        map.get(&(obj as usize)).map_or(ptr::null_mut(), |record| record.prototype)
    })
}

/// Script can change a collection's prototype after its wrapper is created.
/// Only an actual read forwards to the live prototype with the original receiver.
pub fn dom_prototype_property(
    obj: *mut jsapi::JSObject,
    id: jsapi::jsid,
    receiver: Option<jsapi::JSVal>,
) -> Result<Option<jsapi::JSVal>, ()> {
    with_scope(|hs| {
        let object = object_local(hs, obj).ok_or(())?;
        let target = match object.try_cast::<v8::Proxy>() {
            Ok(proxy) => proxy.get_target(hs).try_cast::<v8::Object>().map_err(|_| ())?,
            Err(_) => object,
        };
        let proto = target.get_prototype(hs).ok_or(())?;
        if proto.is_null() {
            return Ok(None);
        }
        let proto = proto.try_cast::<v8::Object>().map_err(|_| ())?;
        let key = property_key(hs, id).ok_or(())?;
        v8::tc_scope!(scope, hs);
        let value = if let Some(receiver) = receiver {
            let receiver = crate::bindings_bridge::jsval_to_v8(scope, receiver).ok_or(())?;
            reflect_get(scope, proto, key, receiver)
        } else {
            let name = key.to_string(scope).ok_or(())?;
            if let Some(found) = shadows_named_property(scope, proto, name.into()) {
                return Ok(found.then(jsapi::JSVal::undefined));
            }
            None
        };
        if let Some(error) = scope.exception() {
            set_pending_exception(crate::bindings_bridge::v8_to_jsval(scope, error));
            return Err(());
        }
        Ok(Some(crate::bindings_bridge::v8_to_jsval(scope, value.ok_or(())?)))
    })
}

/// Whether an object is a function that `Call` can invoke: one the shim made
/// for a native, or one that a page's script defined.
pub fn is_callable_object(obj: *mut jsapi::JSObject) -> bool {
    if obj.is_null() || !isolate_ready() {
        return false;
    }
    if FUNCTION_NATIVES.with(|natives| natives.borrow().contains_key(&(obj as usize))) {
        return true;
    }
    with_scope(|hs| {
        object_local(hs, obj).is_some_and(|object| object.is_function())
    })
}

pub(crate) fn is_constructor(obj: *mut jsapi::JSObject) -> bool {
    isolate_ready() && with_scope(|scope| {
        object_local(scope, obj).is_some_and(|object| object.is_constructor())
    })
}

pub(crate) fn same_value(a: jsapi::JSVal, b: jsapi::JSVal) -> Option<bool> {
    use crate::bindings_bridge::jsval_to_v8;

    with_scope(|scope| {
        Some(jsval_to_v8(scope, a)?.same_value(jsval_to_v8(scope, b)?))
    })
}

pub(crate) unsafe fn construct(
    constructor: *mut jsapi::JSObject,
    args: jsapi::HandleValueArray,
) -> Option<*mut jsapi::JSObject> {
    use crate::bindings_bridge::{handle_for_object, jsval_to_v8, v8_to_jsval};

    if constructor.is_null() {
        throw_error(false, "Value is not a constructor");
        return None;
    }
    with_scope(|hs| {
        let target = object_local(hs, constructor)?;
        let mut argv = Vec::with_capacity(args.length_);
        for i in 0..args.length_ {
            // SAFETY: Construct1's caller keeps the argument array live for this call.
            let value = unsafe { *args.elements_.add(i) };
            argv.push(jsval_to_v8(hs, value)?);
        }
        v8::tc_scope!(scope, hs);
        let Some(result) = target.call_as_constructor(scope, &argv) else {
            if !scope.has_terminated() && let Some(exception) = scope.exception() {
                set_pending_exception(v8_to_jsval(scope, exception));
            }
            return None;
        };
        handle_for_object(scope, v8::Local::<v8::Object>::try_from(result).ok()?)
    })
}

/// Calls a function that a page's script defined, with `this` and `args`.
fn call_page_function<T>(
    this: jsapi::JSVal,
    function: *mut jsapi::JSObject,
    values: &[T],
    convert: impl for<'s> FnMut(&mut v8::PinScope<'s, '_>, &T) -> Option<v8::Local<'s, v8::Value>>,
    rval: *mut jsapi::JSVal,
) -> bool {
    invoke_page_function(this, function, values, convert, |scope, result| {
        if !rval.is_null() {
            // SAFETY: the out-param is a valid `JSVal` or null.
            unsafe { *rval = crate::bindings_bridge::v8_to_jsval(scope, result) };
        }
        Some(())
    })
}

/// Convert objects in the callback's realm before the bridge roots the object
/// and interns its text. WebIDL still handles null, undefined and other primitives.
pub fn call_string_callback(
    cx: *mut jsapi::JSContext,
    this: jsapi::JSVal,
    fun: jsapi::JSVal,
    values: &[jsapi::JSVal],
    mut rval: jsapi::MutableHandleValue,
) -> Result<Option<CallbackString>, ()> {
    let obj = fun.to_object();
    if obj.is_null() || FUNCTION_NATIVES.with_borrow(|m| m.contains_key(&(obj as usize))) {
        let args = jsapi::HandleValueArray { length_: values.len(), elements_: values.as_ptr() };
        return call_function(cx, this, fun, args, rval.into()).then_some(None).ok_or(());
    }
    let mut text = None;
    let ok = invoke_page_function(
        this,
        obj,
        values,
        |scope, &value| crate::bindings_bridge::jsval_to_v8(scope, value),
        |scope, result| {
            if let Ok(s) = v8::Local::<v8::String>::try_from(result) {
                text = Some(crate::bindings_bridge::owned_string(scope, s));
            } else if result.is_object() {
                let s = result.to_string(scope)?;
                text = Some(crate::bindings_bridge::owned_string(scope, s));
            } else {
                rval.set(crate::bindings_bridge::v8_to_jsval(scope, result));
            }
            Some(())
        },
    );
    ok.then_some(text).ok_or(())
}

fn invoke_page_function<T>(
    this: jsapi::JSVal,
    function: *mut jsapi::JSObject,
    values: &[T],
    mut convert: impl for<'s> FnMut(&mut v8::PinScope<'s, '_>, &T) -> Option<v8::Local<'s, v8::Value>>,
    finish: impl FnOnce(&v8::PinScope, v8::Local<v8::Value>) -> Option<()>,
) -> bool {
    // Servo entered the callback object's realm. V8 enters the function's realm
    // itself, but errors before invocation (e.g. a revoked proxy) belong here.
    with_scope(|cs| {
        let Some(local) = object_local(cs, function) else {
            return false;
        };
        let Ok(function) = v8::Local::<v8::Function>::try_from(local) else {
            return false;
        };
        let Some(receiver) = crate::bindings_bridge::jsval_to_v8(cs, this) else {
            return false;
        };
        let mut inline = [receiver; 3];
        let mut heap;
        let argv = if values.len() <= inline.len() {
            &mut inline[..values.len()]
        } else {
            heap = vec![receiver; values.len()];
            &mut heap[..]
        };
        for (out, value) in argv.iter_mut().zip(values) {
            let Some(value) = convert(cs, value) else {
                return false;
            };
            *out = value;
        }
        // Servo's callback setup decides whether to report or rethrow this value.
        v8::tc_scope!(try_catch, cs);
        match function.call(try_catch, receiver, argv).and_then(|result| finish(try_catch, result)) {
            Some(()) => true,
            None => {
                if !try_catch.has_terminated() && let Some(exception) = try_catch.exception() {
                    set_pending_exception(crate::bindings_bridge::v8_to_jsval(try_catch, exception));
                }
                false
            },
        }
    })
}

pub fn call_function(
    cx: *mut jsapi::JSContext,
    this: jsapi::JSVal,
    fun: jsapi::JSVal,
    args: jsapi::HandleValueArray,
    rval: *mut jsapi::JSVal,
) -> bool {
    let obj = fun.to_object();
    if obj.is_null() {
        return false;
    }
    let native = FUNCTION_NATIVES.with(|m| m.borrow().get(&(obj as usize)).copied());
    let Some(native) = native else {
        let values = if args.elements_.is_null() {
            &[][..]
        } else {
            // SAFETY: HandleValueArray keeps its elements live through conversion.
            unsafe { std::slice::from_raw_parts(args.elements_, args.length_) }
        };
        return call_page_function(
            this,
            obj,
            values,
            |cs, &v| crate::bindings_bridge::jsval_to_v8(cs, v),
            rval,
        );
    };

    let argc = args.length_.min(u32::MAX as usize) as u32;
    // SpiderMonkey layout: vp[0] holds the callee and then the return value,
    // vp[1] is `this`.
    let mut vp = Vec::with_capacity(argc as usize + 2);
    vp.push(jsapi::JSVal::from_object(obj));
    vp.push(this);
    if !args.elements_.is_null() {
        for i in 0..argc as usize {
            // SAFETY: HandleValueArray promises `elements_` points to `length_` values.
            vp.push(unsafe { *args.elements_.add(i) });
        }
    }

    let dispatch_cx = if cx.is_null() {
        FUNCTION_CONTEXTS.with(|m| {
            m.borrow()
                .get(&(obj as usize))
                .copied()
                .map(|cx| cx as *mut jsapi::JSContext)
                .unwrap_or(ptr::null_mut())
        })
    } else {
        cx
    };

    // SAFETY: native JSAPI callback receives the temporary vp layout expected by CallArgs::from_vp.
    let ok = unsafe { native(dispatch_cx, argc, vp.as_mut_ptr()) };
    if ok && !rval.is_null() {
        // SAFETY: non-null JSAPI out-param checked above.
        unsafe { *rval = vp[0] };
    }
    ok
}

pub fn get_private(obj: *mut jsapi::JSObject) -> *mut std::ffi::c_void {
    if obj.is_null() {
        return ptr::null_mut();
    }
    PRIVATE_DATA.with(|m| {
        m.borrow()
            .get(&(obj as usize))
            .copied()
            .unwrap_or(ptr::null_mut())
    })
}

pub fn set_private(obj: *mut jsapi::JSObject, data: *mut std::ffi::c_void) {
    if obj.is_null() {
        return;
    }
    PRIVATE_DATA.with(|m| {
        m.borrow_mut().insert(obj as usize, data);
    });
}

pub fn is_exception_pending() -> bool {
    PENDING_EXCEPTION.with(|pending| pending.borrow().is_some())
}

pub fn clear_pending_exception() {
    PENDING_EXCEPTION.with(|pending| {
        *pending.borrow_mut() = None;
    });
}

/// Takes the pending exception, which stops being pending.
pub fn take_pending_exception() -> Option<jsapi::JSVal> {
    PENDING_EXCEPTION.with(|pending| pending.borrow_mut().take())
}

pub fn get_pending_exception() -> Option<jsapi::JSVal> {
    PENDING_EXCEPTION.with(|pending| *pending.borrow())
}

pub(crate) fn to_number(value: jsapi::JSVal) -> Result<f64, ()> {
    use crate::bindings_bridge::{jsval_to_v8, v8_to_jsval};

    if value.is_number() {
        return Ok(value.to_number());
    }
    with_scope(|hs| {
        v8::tc_scope!(scope, hs);
        let value = jsval_to_v8(scope, value).ok_or(())?;
        value.number_value(scope).ok_or_else(|| {
            if let Some(error) = scope.exception() {
                set_pending_exception(v8_to_jsval(scope, error));
            }
        })
    })
}

/// Sets an error object with `message` as the pending exception: a
/// `RangeError` when `range` is true, else a `TypeError`.
pub fn throw_error(range: bool, message: &str) {
    if !isolate_ready() {
        return;
    }
    let value = with_scope(|hs| {
        let text = v8::String::new(hs, message)?;
        let error = if range {
            v8::Exception::range_error(hs, text)
        } else {
            v8::Exception::type_error(hs, text)
        };
        Some(crate::bindings_bridge::v8_to_jsval(hs, error.into()))
    });
    if let Some(value) = value {
        set_pending_exception(value);
    }
}

pub fn set_pending_exception(val: jsapi::JSVal) {
    PENDING_EXCEPTION.with(|pending| {
        *pending.borrow_mut() = Some(val);
    });
}

pub fn get_object_class(obj: *mut jsapi::JSObject) -> *const jsapi::JSClass {
    Identities::slot(obj).map_or(ptr::from_ref(&jsapi::ProxyClass), |slot| {
        slot.load(Ordering::Acquire).cast_const()
    })
}

/// The expando object of a DOM proxy, or undefined when it has none.
pub fn get_proxy_private(proxy: *mut jsapi::JSObject) -> jsapi::JSVal {
    PROXY_PRIVATE.with(|private| {
        private
            .borrow()
            .get(&(proxy as usize))
            .copied()
            .unwrap_or_else(jsapi::JSVal::undefined)
    })
}

pub fn set_proxy_private(proxy: *mut jsapi::JSObject, value: jsapi::JSVal) {
    if proxy.is_null() {
        return;
    }
    PROXY_PRIVATE.with(|private| {
        private.borrow_mut().insert(proxy as usize, value);
    });
}

// ── Property operations ────────────────────────────────────────────────────

pub fn property_name_from_raw(name: *const u8) -> Option<String> {
    if name.is_null() {
        return None;
    }
    if (name as usize) < 4096 {
        return None;
    }
    // SAFETY: JSAPI property-name inputs are null-terminated C strings.
    let cstr = unsafe { std::ffi::CStr::from_ptr(name as *const std::os::raw::c_char) };
    Some(cstr.to_string_lossy().into_owned())
}

fn property_name_from_ptr(name: *const u8) -> Option<String> {
    property_name_from_raw(name)
}

/// Assigns `name` to `obj` as page script does, so a setter on its prototype
/// chain is called.
pub fn set_property_by_name(obj: *mut jsapi::JSObject, name: *const u8, val: jsapi::JSVal) -> bool {
    let Some(name) = property_name_from_ptr(name) else {
        return false;
    };
    write_property_by_name(obj, &name, val, None)
}

/// Defines `name` on `obj` as a data property.
pub fn define_property_by_name(
    obj: *mut jsapi::JSObject,
    name: *const u8,
    val: jsapi::JSVal,
    flags: u32,
) -> bool {
    let Some(name) = property_name_from_ptr(name) else {
        return false;
    };
    write_property_by_name(obj, &name, val, Some(flags))
}

fn write_property_by_name(
    obj: *mut jsapi::JSObject,
    name: &str,
    val: jsapi::JSVal,
    attributes: Option<u32>,
) -> bool {
    if obj.is_null() || !isolate_ready() {
        return false;
    }
    let written = with_scope(|hs| {
        v8::tc_scope!(scope, hs);
        let target = object_local(scope, obj)?;
        let key = v8::String::new(scope, name)?;
        let value = crate::bindings_bridge::jsval_to_v8(scope, val)?;
        let result = if let Some(flags) = attributes {
            let attrs = crate::bindings_bridge::attributes(flags);
            target.define_own_property(scope, key.into(), value, attrs)
        } else {
            target.set(scope, key.into(), value)
        };
        if let Some(error) = scope.exception() {
            set_pending_exception(crate::bindings_bridge::v8_to_jsval(scope, error));
            return None;
        }
        result
    });
    // A [Replaceable] setter must throw even in non-strict script. Never
    // publish a rejected definition to native property readers.
    if written == Some(false) && attributes.is_some() {
        throw_error(false, &format!("Cannot redefine property: {name}"));
    }
    written == Some(true) &&
        (RETURN_SLOT.with_borrow(|slot| obj == slot.ptr.cast()) || set_property_side_table(obj, name, val))
}

/// Defines `name` on `obj` as a data property.
pub fn set_property(obj: *mut jsapi::JSObject, name: &str, val: jsapi::JSVal) -> bool {
    write_property_by_name(obj, name, val, Some(jsapi::JSPROP_ENUMERATE))
}

pub fn get_property_by_name(obj: *mut jsapi::JSObject, name: *const u8) -> Option<jsapi::JSVal> {
    let name = property_name_from_ptr(name)?;
    read_property(obj, |scope| v8::String::new_from_utf8(scope, name.as_bytes(), v8::NewStringType::Internalized))
}

pub fn dictionary_member(obj: *mut jsapi::JSObject, name: &'static std::ffi::CStr) -> Option<jsapi::JSVal> {
    // Only generated WebIDL names can enter this isolate's table, never page keys or values.
    #[derive(Default)]
    struct DictionaryKeys(FxHashMap<&'static std::ffi::CStr, v8::Global<v8::String>>);
    read_property(obj, |scope| {
        if let Some(key) = scope.get_slot::<DictionaryKeys>().and_then(|keys| keys.0.get(name)) {
            return Some(v8::Local::new(scope, key));
        }
        let key = v8::String::new_from_utf8(scope, name.to_bytes(), v8::NewStringType::Internalized)?;
        let handle = v8::Global::new(scope, key);
        if let Some(keys) = scope.get_slot_mut::<DictionaryKeys>() {
            keys.0.insert(name, handle);
        } else {
            let mut keys = DictionaryKeys::default();
            keys.0.insert(name, handle);
            scope.set_slot(keys);
        }
        Some(key)
    })
}

/// Keep absence distinct from an own property whose value is undefined.
pub fn own_property_value(
    obj: *mut jsapi::JSObject,
    name: &str,
) -> Result<Option<jsapi::JSVal>, ()> {
    with_scope(|hs| {
        v8::tc_scope!(scope, hs);
        let target = object_local(scope, obj).ok_or(())?;
        let key = v8::String::new_from_utf8(scope, name.as_bytes(), v8::NewStringType::Internalized)
            .ok_or(())?;
        let value = match target.has_own_property(scope, key.into()) {
            Some(false) => return Ok(None),
            Some(true) => target.get(scope, key.into()),
            None => None,
        };
        if let Some(error) = scope.exception() {
            set_pending_exception(crate::bindings_bridge::v8_to_jsval(scope, error));
            return Err(());
        }
        Ok(Some(crate::bindings_bridge::v8_to_jsval(scope, value.ok_or(())?)))
    })
}

fn read_property(
    obj: *mut jsapi::JSObject,
    make_key: impl for<'s> FnOnce(&mut v8::PinScope<'s, '_>) -> Option<v8::Local<'s, v8::String>>,
) -> Option<jsapi::JSVal> {
    with_scope(|hs| {
        let key = make_key(hs)?;
        v8::tc_scope!(scope, hs);
        let target = object_local(scope, obj)?;
        let value = target.get(scope, key.into());
        if let Some(error) = scope.exception() {
            set_pending_exception(crate::bindings_bridge::v8_to_jsval(scope, error));
            return None;
        }
        Some(crate::bindings_bridge::v8_to_jsval(scope, value?))
    })
}

fn property_name_from_jsid(id: jsapi::jsid) -> Option<String> {
    if id.is_string() {
        string_text(id.to_string())
    } else if id.is_int() {
        Some(id.to_int().to_string())
    } else {
        None
    }
}

pub fn set_property_by_jsid(obj: *mut jsapi::JSObject, id: jsapi::jsid, val: jsapi::JSVal) -> bool {
    if obj.is_null() {
        return false;
    }
    if id.is_int() {
        return set_array_element(obj, id.to_int() as u32, val);
    }
    let Some(name) = property_name_from_jsid(id) else {
        return false;
    };
    write_property_by_name(obj, &name, val, None)
}

/// Defines `id` on `obj` as a data property.
pub fn define_property_by_jsid(
    obj: *mut jsapi::JSObject,
    id: jsapi::jsid,
    val: jsapi::JSVal,
) -> bool {
    if obj.is_null() {
        return false;
    }
    if id.is_int() {
        return set_array_element(obj, id.to_int() as u32, val);
    }
    let Some(name) = property_name_from_jsid(id) else {
        return false;
    };
    set_property(obj, &name, val)
}

pub fn get_property_by_jsid(obj: *mut jsapi::JSObject, id: jsapi::jsid) -> Option<jsapi::JSVal> {
    if obj.is_null() {
        return None;
    }
    if id.is_int() {
        return get_array_element(obj, id.to_int() as u32);
    }
    let name = property_name_from_jsid(id)?;
    PROPERTIES.with(|props| props.borrow().get(&(obj as usize, name)).copied())
}

pub fn has_property_by_jsid(obj: *mut jsapi::JSObject, id: jsapi::jsid) -> bool {
    get_property_by_jsid(obj, id).is_some() || object_has(obj, id)
}

/// Whether the V8 object of `obj` has `id`, as its own property or through its
/// prototype chain. A property that the shim defined as an accessor, such as
/// the `href` of a `location`, is there and in no table.
fn object_has(obj: *mut jsapi::JSObject, id: jsapi::jsid) -> bool {
    if !isolate_ready() {
        return false;
    }
    with_scope(|hs| {
        let Some(target) = object_local(hs, obj) else {
            return false;
        };
        let Some(key) = property_key(hs, id) else {
            return false;
        };
        target.has(hs, key).unwrap_or(false)
    })
}

/// The V8 key that stands for `id`.
pub(crate) fn property_key<'s>(
    hs: &v8::PinScope<'s, '_>,
    id: jsapi::jsid,
) -> Option<v8::Local<'s, v8::Value>> {
    if id.is_int() {
        Some(v8::Integer::new(hs, id.to_int()).into())
    } else {
        let name = property_name_from_jsid(id)?;
        Some(v8::String::new(hs, &name)?.into())
    }
}

pub fn get_property_descriptor_by_jsid<F>(
    obj: *mut jsapi::JSObject,
    id: jsapi::jsid,
    desc: *mut jsapi::PropertyDescriptor,
    is_none: F,
) -> bool
where
    F: jsapi::SetJsapiBoolOut,
{
    if obj.is_null() {
        is_none.set_jsapi_bool_out(true);
        if !desc.is_null() {
            // SAFETY: non-null descriptor out-param checked above.
            unsafe { (*desc).clear() };
        }
        return true;
    }

    let value = get_property_by_jsid(obj, id).or_else(|| {
        if !isolate_ready() || id.is_int() {
            return None;
        }
        with_scope(|hs| {
            let holder = crate::bindings_bridge::object_local(hs, obj)?;
            if holder.is_proxy() {
                return None;
            }
            let key = property_key(hs, id)?.try_cast::<v8::Name>().ok()?;
            let function = own_method(hs, holder, key)?;
            Some(crate::bindings_bridge::v8_to_jsval(hs, function))
        })
    });
    match value {
        Some(value) => {
            is_none.set_jsapi_bool_out(false);
            if !desc.is_null() {
                // SAFETY: non-null descriptor out-param checked above.
                unsafe { (*desc).set_data_descriptor(obj, value, jsapi::JSPROP_ENUMERATE) };
            }
            true
        },
        None => {
            is_none.set_jsapi_bool_out(true);
            if !desc.is_null() {
                // SAFETY: non-null descriptor out-param checked above.
                unsafe { (*desc).clear() };
            }
            true
        },
    }
}

pub fn append_to_id_vector(ids: jsapi::MutableHandleIdVector, id: jsapi::jsid) -> bool {
    if ids.is_null() {
        return false;
    }
    // SAFETY: non-null id vector pointer checked above; IdVector::handle_mut provides this pointer.
    unsafe { (*ids).push(id) };
    true
}

pub fn get_property_keys(obj: *mut jsapi::JSObject, ids: jsapi::MutableHandleIdVector) -> bool {
    if obj.is_null() || ids.is_null() {
        return false;
    }

    let array_len = if is_array_object(obj) {
        Some(array_length(obj))
    } else {
        None
    };
    let names = PROPERTIES.with(|props| {
        props
            .borrow()
            .keys()
            .filter_map(|(key_obj, name)| (*key_obj == obj as usize).then_some(name.clone()))
            .collect::<Vec<_>>()
    });

    if let Some(len) = array_len {
        for index in 0..len {
            if !append_to_id_vector(ids, jsapi::jsid::from_int(index as i32)) {
                return false;
            }
        }
    }
    names.iter().all(|name| {
        append_to_id_vector(ids, jsapi::jsid::from_string(strings::from_str(name)))
    })
}

pub fn id_to_string(id: jsapi::jsid) -> *mut jsapi::JSString {
    if id.is_string() {
        id.to_string()
    } else if id.is_int() {
        strings::from_str(&id.to_int().to_string())
    } else {
        ptr::null_mut()
    }
}

pub fn id_to_value<V>(id: jsapi::jsid, vp: V) -> bool
where
    V: jsapi::SetJsapiValOut,
{
    if id.is_string() {
        vp.set_jsapi_val_out(jsapi::JSVal::from_string(id.to_string()));
        true
    } else if id.is_int() {
        vp.set_jsapi_val_out(jsapi::JSVal::from_int32(id.to_int()));
        true
    } else {
        false
    }
}

pub fn value_to_source(val: jsapi::JSVal) -> *mut jsapi::JSString {
    let source = if val.is_undefined() {
        "undefined".to_string()
    } else if val.is_null() {
        "null".to_string()
    } else if val.is_boolean() {
        val.to_boolean().to_string()
    } else if val.is_number() {
        val.to_number().to_string()
    } else if val.is_string() {
        return val.to_string();
    } else if val.is_object() {
        "[object Object]".to_string()
    } else {
        String::new()
    };
    strings::from_str(&source)
}

pub fn define_property_by_descriptor(
    obj: *mut jsapi::JSObject,
    id: jsapi::jsid,
    desc: *const jsapi::PropertyDescriptor,
) -> bool {
    if obj.is_null() || desc.is_null() {
        return false;
    }
    // SAFETY: non-null descriptor input checked above.
    let desc = unsafe { *desc };
    if desc.hasValue_() {
        set_property_by_jsid(obj, id, desc.value())
    } else {
        true
    }
}

pub fn define_property_by_id(
    _cx: *mut jsapi::JSContext,
    obj: *mut jsapi::JSObject,
    _id: *const jsapi::jsid,
    _desc: *const jsapi::JSPropertySpec,
) -> bool {
    with_scope(|hs| object_local(hs, obj).is_some())
}

pub fn set_data_property_descriptor() {}

pub fn delete_property_ignoring_result(
    _cx: *mut jsapi::JSContext,
    _obj: *mut jsapi::JSObject,
    _prop: *const u8,
) {
}

// ── String / atom operations ───────────────────────────────────────────────

pub fn atomize_string_n(
    _cx: *mut jsapi::JSContext,
    s: *const u8,
    len: usize,
) -> *mut jsapi::JSString {
    if s.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: JSAPI caller promises `s` points to `len` readable bytes.
    let slice = unsafe { std::slice::from_raw_parts(s, len) };
    let text = match std::str::from_utf8(slice) {
        Ok(text) => text,
        Err(_) => return ptr::null_mut(),
    };
    strings::from_str(text)
}

// ── JIT callbacks ──────────────────────────────────────────────────────────

/// Return false → the caller falls back to the interpreted binding path.
pub unsafe fn call_jit_getter_op(
    info: *const jsapi::JSJitInfo,
    cx: *mut jsapi::JSContext,
    obj: jsapi::HandleObject<'_>,
    this: *mut std::ffi::c_void,
    _argc: u32,
    vp: *mut jsapi::JSVal,
) -> bool {
    let Some(info) = (unsafe { info.as_ref() }) else {
        return false;
    };
    let Some(op) = info.__bindgen_anon_1.getter else {
        return false;
    };
    // SAFETY: callers pass the vp of a native call, which stays live for the call.
    unsafe { op(cx, obj, this, jsapi::JSJitGetterCallArgs { _base: vp }) }
}

pub unsafe fn call_jit_method_op(
    info: *const jsapi::JSJitInfo,
    cx: *mut jsapi::JSContext,
    obj: jsapi::HandleObject<'_>,
    this: *mut std::ffi::c_void,
    argc: u32,
    vp: *mut jsapi::JSVal,
) -> bool {
    let Some(info) = (unsafe { info.as_ref() }) else {
        return false;
    };
    let Some(op) = info.__bindgen_anon_1.method else {
        return false;
    };
    // SAFETY: callers pass the vp of a native call, which stays live for the call.
    let ok = unsafe {
        op(
            cx,
            obj,
            this,
            &jsapi::JSJitMethodCallArgs {
                _base: vp,
                argc_: argc,
            },
        )
    };
    crate::bindings_bridge::trace(if ok {
        "call_jit_method_op: native returned true"
    } else {
        "call_jit_method_op: native returned false"
    });
    ok
}

pub unsafe fn call_jit_setter_op(
    info: *const jsapi::JSJitInfo,
    cx: *mut jsapi::JSContext,
    obj: jsapi::HandleObject<'_>,
    this: *mut std::ffi::c_void,
    argc: u32,
    vp: *mut jsapi::JSVal,
) -> bool {
    let Some(info) = (unsafe { info.as_ref() }) else {
        return false;
    };
    let Some(op) = info.__bindgen_anon_1.setter else {
        return false;
    };
    // SAFETY: callers pass the vp of a native call, which stays live for the call.
    unsafe {
        op(
            cx,
            obj,
            this,
            jsapi::JSJitSetterCallArgs {
                _base: vp,
                argc_: argc,
            },
        )
    }
}

// ── Proxy handler management ──────────────────────────────────────────────

/// A proxy handler made for a DOM proxy: a copy of the traps of its binding.
/// The traps the binding passes live on the caller's stack, so each call gives
/// a handler of its own.
struct DomProxyHandler {
    traps: crate::glue::ProxyTraps,
}

/// Makes a proxy handler for a DOM proxy. The `DOMClass` of the proxy, which
/// is `extra`, is kept under the address of the handler.
pub fn create_proxy_handler(
    traps: &crate::glue::ProxyTraps,
    extra: *const std::ffi::c_void,
) -> *mut std::ffi::c_void {
    // SAFETY: `ProxyTraps` holds only function pointers and flags.
    let copied = unsafe { std::ptr::read(traps) };
    let handler =
        Box::into_raw(Box::new(DomProxyHandler { traps: copied })) as *mut std::ffi::c_void;
    if let Ok(mut handlers) = proxy_handler_extras().lock() {
        handlers.insert(handler as usize, extra as usize);
    }
    if let Ok(mut last) = last_proxy_handler_extra().lock() {
        *last = Some(extra as usize);
    }
    handler
}

pub fn get_proxy_handler_extra(proxy: *mut jsapi::JSObject) -> *mut std::ffi::c_void {
    // Cache only immutable registrations, never a miss.
    thread_local! {
        static LAST_PROXY: std::cell::Cell<Option<(usize, usize)>> = const { std::cell::Cell::new(None) };
    }
    let key = proxy as usize;
    if let Some((handle, extra)) = LAST_PROXY.get() {
        if handle == key {
            return extra as *mut std::ffi::c_void;
        }
    }
    let extra = proxy_object_extras().lock().ok().and_then(|extras| extras.get(&key).copied());
    let Some(extra) = extra else {
        return ptr::null_mut();
    };
    LAST_PROXY.set(Some((key, extra)));
    extra as *mut std::ffi::c_void
}

pub fn get_reserved_slot(obj: *mut jsapi::JSObject, slot: u32) -> jsapi::JSVal {
    let Some(receiver) = ptr::NonNull::new(obj) else {
        return jsapi::JSVal::default();
    };
    let key = obj as usize;
    if slot == 0 {
        match RECEIVER_SLOTS.get() {
            [Some((handle, value)), _] if handle == receiver => return value,
            [_, Some((handle, value))] if handle == receiver => return value,
            _ => {},
        }
    }
    // Every DOM wrapper reads the global's prototype table from an out-of-line slot.
    let index = slot as usize;
    if index < INLINE_SLOT_COUNT
        && let Some(value) = OBJECT_MAP.with_borrow(|map| Some(map.get(&key)?.slots[index]))
    {
        if slot == 0 {
            RECEIVER_SLOTS.set([Some((receiver, value)), RECEIVER_SLOTS.get()[0]]);
        }
        return value;
    }
    EXTRA_SLOTS.with_borrow(|slots| slots.get(&(key, slot)).copied().unwrap_or_default())
}

pub fn set_reserved_slot(obj: *mut jsapi::JSObject, slot: u32, val: jsapi::JSVal) {
    if obj.is_null() {
        return;
    }
    if slot == 0 {
        RECEIVER_SLOTS.set([None; 2]);
    }
    OBJECT_MAP.with_borrow_mut(|map| {
        if let Some(value) = map.get_mut(&(obj as usize)).and_then(|r| r.slots.get_mut(slot as usize)) {
            *value = val;
        } else {
            EXTRA_SLOTS.with_borrow_mut(|slots| slots.insert((obj as usize, slot), val));
        }
    });
}

pub fn get_proxy_reserved_slot(proxy: *mut jsapi::JSObject, slot: u32, out: *mut jsapi::JSVal) {
    if out.is_null() {
        return;
    }
    // SAFETY: caller supplied non-null out pointer for JSAPI out-param.
    unsafe {
        *out = get_reserved_slot(proxy, slot);
    }
}

pub fn js_get_reserved_slot() {}
pub fn set_proxy_reserved_slot() {}

pub fn dispatchable_run(_cx: *mut jsapi::JSContext) {
    // An iframe can finish initialization on the parent script's stack.
    // V8 drains its microtasks when that outer invocation returns.
    if SCOPE_DEPTH.with(|depth| depth.get() != 0) {
        return;
    }
    if GLOBAL_ID.with_borrow(Option::is_some) {
        with_scope(|scope| scope.perform_microtask_checkpoint());
    }
}

// ── Module operations ──────────────────────────────────────────────────────

mod modules;
pub use modules::{
    BoundModule, ImportResolver, SyntheticModule, current_script_origin, set_dynamic_import_handler,
    set_import_meta_resolver, set_module_error_reporter,
};

mod pattern;
pub use pattern::pattern_mismatch;

// ── Script execution ───────────────────────────────────────────────────────

struct CompiledScript {
    script: std::rc::Rc<BoundScript>,
    private: jsapi::JSVal,
}

/// A classic script bound to its creation context. The page owns the V8 root.
pub struct BoundScript {
    script: v8::Global<v8::Script>,
    realm: usize,
}

/// A top-level embedder reply needs an owned string, not a permanent JSString
/// handle. Everything else stays in the caller's root across script cleanup.
pub enum ScriptReply<'a> {
    String(String),
    Value(jsapi::HandleValue<'a>),
}

impl<'a> ScriptReply<'a> {
    fn capture(
        scope: &v8::PinScope,
        value: v8::Local<v8::Value>,
        mut rval: jsapi::MutableHandleValue<'a>,
    ) -> Self {
        if let Ok(text) = v8::Local::<v8::String>::try_from(value) {
            Self::String(text.to_rust_string_lossy(scope))
        } else {
            rval.set(crate::bindings_bridge::v8_to_jsval(scope, value));
            Self::Value(rval.into_handle())
        }
    }
}

pub fn store_source_text(source: &str) -> *const std::ffi::c_void {
    let id = next_handle();
    SOURCE_TEXTS.with(|m| {
        m.borrow_mut().insert(id, source.to_string());
    });
    id as *const std::ffi::c_void
}

pub fn source_text_from_ptr(ptr: *const std::ffi::c_void) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    SOURCE_TEXTS.with(|m| m.borrow().get(&(ptr as usize)).cloned())
}

fn take_source_text(source: *const std::ffi::c_void) -> Option<String> {
    SOURCE_TEXTS.with(|texts| texts.borrow_mut().remove(&(source as usize)))
}

impl BoundScript {
    pub fn compile(source: &str, filename: &str, line: u32, opaque: bool) -> Option<Self> {
        Self::compile_with_options(source, filename, line, opaque, None)
    }

    pub fn compile_with_options(
        source: &str,
        filename: &str,
        line: u32,
        opaque: bool,
        options: Option<&str>,
    ) -> Option<Self> {
        let realm = CURRENT_REALM.with(|current| *current.borrow())?;
        with_scope(|hs| {
            v8::tc_scope!(scope, hs);
            let source = v8::String::new(scope, source)?;
            let name = v8::String::new(scope, filename)?;
            let origin = v8::ScriptOrigin::new(
                scope,
                name.into(),
                i32::try_from(line.saturating_sub(1)).ok()?,
                0,
                false,
                -1,
                None,
                opaque,
                false,
                false,
                modules::import_options(
                    scope,
                    if opaque { v8::String::new(scope, "about:blank")? } else { name },
                    options,
                ),
            );
            let Some(script) = v8::Script::compile(scope, source, Some(&origin)) else {
                if let Some(exception) = scope.exception() {
                    set_pending_exception(crate::bindings_bridge::v8_to_jsval(scope, exception));
                }
                return None;
            };
            Some(Self {
                script: v8::Global::new(scope, script),
                realm,
            })
        })
    }

    pub fn run(&self) -> Option<jsapi::JSVal> {
        self.run_with(crate::bindings_bridge::v8_to_jsval)
    }

    pub fn run_for_embedder<'a>(
        &self,
        rval: jsapi::MutableHandleValue<'a>,
    ) -> Option<ScriptReply<'a>> {
        self.run_with(|scope, value| ScriptReply::capture(scope, value, rval))
    }

    fn run_with<T>(
        &self,
        finish: impl FnOnce(&v8::PinScope, v8::Local<v8::Value>) -> T,
    ) -> Option<T> {
        let _realm = (CURRENT_REALM.with(|current| *current.borrow()) != Some(self.realm))
            .then(|| crate::realms::AutoRealm::new((), self.realm as *mut jsapi::JSObject));
        run_script(|scope| Some(v8::Local::new(scope, &self.script)), finish)
    }
}

pub fn compile_script(source: &str) -> *mut jsapi::JSScript {
    let Some(script) = BoundScript::compile(source, "", 1, false) else {
        return ptr::null_mut();
    };
    let compiled = CompiledScript {
        script: std::rc::Rc::new(script),
        private: jsapi::JSVal::undefined(),
    };
    let id = next_handle();
    SCRIPTS.with(|scripts| {
        scripts.borrow_mut().insert(id, compiled);
    });
    id as *mut jsapi::JSScript
}

/// The owner of a script record calls this on its thread when the record is
/// dropped, including when it was never run. Execution only borrows the record.
pub fn release_script(script: *mut jsapi::JSScript) {
    SCRIPTS.with(|scripts| scripts.borrow_mut().remove(&(script as usize)));
}

pub fn compile_script_from_source_ptr(source: *const std::ffi::c_void) -> *mut jsapi::JSScript {
    match take_source_text(source) {
        Some(text) => compile_script(&text),
        None => ptr::null_mut(),
    }
}

struct HandlerFactory {
    realm: usize,
    depth: usize,
    name: String,
    body: String,
    filename: String,
    line: usize,
    function: v8::Global<v8::Function>,
}

thread_local! {
    // Repeated attributes can share code, never a receiver or its scope chain.
    static LAST_HANDLER: RefCell<Option<HandlerFactory>> = const { RefCell::new(None) };
}

/// Compile on the first read or dispatch. V8 rejects proxies (including
/// Document and HTMLFormElement) in CompileFunction's context extensions.
/// Establish those environments outside the handler so strict directives,
/// parameter shadowing and Function.prototype.toString all work normally.
pub fn compile_event_handler(
    scope: &[*mut jsapi::JSObject],
    name: &str,
    source: &str,
    filename: &str,
    line: usize,
) -> Option<*mut jsapi::JSObject> {
    use v8::script_compiler::{self, CompileOptions, NoCacheReason, Source};
    let realm = CURRENT_REALM.with_borrow(|current| *current)?;
    with_scope(|hs| {
        v8::tc_scope!(tc, hs);
        let depth = scope.len();
        let cached = LAST_HANDLER.with_borrow(|last| {
            let entry = last.as_ref()?;
            (entry.realm == realm &&
                entry.depth == depth &&
                entry.name == name &&
                entry.body == source &&
                entry.line == line &&
                entry.filename == filename)
                .then(|| v8::Local::new(tc, &entry.function))
        });
        let factory = if let Some(factory) = cached {
            factory
        } else {
            let args: &[&str] = if depth == 0 && name == "onerror" {
                &["event", "source", "lineno", "colno", "error"]
            } else {
                &["event"]
            };
            let parameters = args
                .iter()
                .map(|arg| v8::String::new(tc, arg))
                .collect::<Option<Vec<_>>>()?;
            let origin = v8::ScriptOrigin::new(
                tc,
                v8::String::new(tc, filename)?.into(),
                i32::try_from(line.saturating_sub(1)).ok()?,
                0,
                false,
                -1,
                None,
                false,
                false,
                false,
                None,
            );
            // Parse the attribute as a function body before embedding it. Invalid
            // braces must not escape the function and run code during a read.
            let mut body = Source::new(v8::String::new(tc, source)?, Some(&origin));
            let Some(handler) = script_compiler::compile_function(
                tc,
                &mut body,
                &parameters,
                &[],
                CompileOptions::NoCompileOptions,
                NoCacheReason::NoReason,
            ) else {
                if let Some(exception) = tc.exception() {
                    set_pending_exception(crate::bindings_bridge::v8_to_jsval(tc, exception));
                }
                return None;
            };
            if depth == 0 {
                handler.set_name(v8::String::new(tc, name)?);
                return Some(store_object(tc, handler.into()));
            }
            if !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                return None;
            }
            let scopes = match depth {
                2 => "with(this[0]) with(this[1]) ",
                3 => "with(this[0]) with(this[1]) with(this[2]) ",
                _ => return None,
            };
            let text = format!("{scopes}return function {name}(event) {{\n{source}\n}}");
            let mut script = Source::new(v8::String::new(tc, &text)?, Some(&origin));
            let factory = script_compiler::compile_function(
                tc,
                &mut script,
                &[],
                &[],
                CompileOptions::NoCompileOptions,
                NoCacheReason::NoReason,
            )?;
            LAST_HANDLER.replace(Some(HandlerFactory {
                realm,
                depth,
                name: name.to_owned(),
                body: source.to_owned(),
                filename: filename.to_owned(),
                line,
                function: v8::Global::new(tc, factory),
            }));
            factory
        };
        let mut objects = [v8::undefined(tc).into(); 3];
        for (slot, &handle) in objects.iter_mut().zip(scope) {
            *slot = crate::bindings_bridge::object_local(tc, handle)?.into();
        }
        let chain = v8::Array::new_with_elements(tc, &objects[..depth]);
        let handler = factory.call(tc, chain.into(), &[])?.to_object(tc)?;
        Some(store_object(tc, handler))
    })
}

pub fn set_script_private(script: *mut jsapi::JSScript, value: jsapi::JSVal) {
    SCRIPTS.with(|scripts| {
        if let Some(record) = scripts.borrow_mut().get_mut(&(script as usize)) {
            record.private = value;
        }
    });
}

pub fn get_script_private(script: *mut jsapi::JSScript) -> jsapi::JSVal {
    SCRIPTS.with(|scripts| {
        scripts
            .borrow()
            .get(&(script as usize))
            .map(|record| record.private)
            .unwrap_or_else(jsapi::JSVal::undefined)
    })
}

pub fn evaluate_script(script: &str) -> bool {
    let evaluated = evaluate_script_value(script).is_some();
    if !evaluated {
        // The scripts this runs are guards the page can lack. Their failures
        // are not the page's to report.
        clear_pending_exception();
    }
    evaluated
}

pub fn evaluate_script_value(script: &str) -> Option<jsapi::JSVal> {
    run_script(
        |scope| {
            let source = v8::String::new(scope, script)?;
            v8::Script::compile(scope, source, None)
        },
        crate::bindings_bridge::v8_to_jsval,
    )
}

fn run_script<T>(
    prepare: impl for<'s> FnOnce(&v8::PinScope<'s, '_>) -> Option<v8::Local<'s, v8::Script>>,
    finish: impl FnOnce(&v8::PinScope, v8::Local<v8::Value>) -> T,
) -> Option<T> {
    with_scope(|hs| {
        v8::tc_scope!(scope, hs);
        let run = prepare(scope).and_then(|script| script.run(scope));
        // A script that failed leaves its exception for the caller to report.
        let Some(value) = run else {
            // V8's termination sentinel is not a JavaScript throw (including `throw null`).
            if !scope.has_terminated() && let Some(exception) = scope.exception() {
                set_pending_exception(crate::bindings_bridge::v8_to_jsval(scope, exception));
            }
            return None;
        };
        Some(finish(scope, value))
    })
}

pub fn execute_script_handle(script: *mut jsapi::JSScript) -> Option<jsapi::JSVal> {
    let id = script as usize;
    let script = SCRIPTS.with(|scripts| {
        scripts
            .borrow()
            .get(&id)
            .map(|record| record.script.clone())
    })?;
    script.run()
}

pub fn evaluate_to_string(script: &str) -> Option<String> {
    with_scope(|hs| {
        let source = match v8::String::new(hs, script) {
            Some(s) => s,
            None => return None,
        };
        let script_obj = match v8::Script::compile(hs, source, None) {
            Some(s) => s,
            None => return None,
        };
        script_obj
            .run(hs)
            .and_then(|r| r.to_string(hs).map(|s| s.to_rust_string_lossy(hs)))
    })
}

/// Install a minimal SpiderMonkey-shaped `Debugger` constructor on the current global.
pub fn define_debugger_object(_obj: *mut jsapi::JSObject) -> bool {
    // Keep API surface present so Servo debugger globals boot under V8.
    evaluate_script(
        r#"
        (function (g) {
          if (typeof g.Debugger === 'function') return;
          function Debugger() {}
          Debugger.prototype.addDebuggee = function () { return this; };
          Debugger.prototype.removeDebuggee = function () { return this; };
          Debugger.prototype.getNewestFrame = function () { return null; };
          Debugger.prototype.findScripts = function () { return []; };
          Debugger.prototype.findAllGlobals = function () { return []; };
          Debugger.prototype.clearAllBreakpoints = function () {};
          Debugger.prototype.onNewScript = undefined;
          Debugger.prototype.onDebuggerStatement = undefined;
          Debugger.prototype.onExceptionUnwind = undefined;
          Debugger.Object = function DebuggerObject() {};
          Debugger.Script = function DebuggerScript() {};
          Debugger.Frame = function DebuggerFrame() {};
          Debugger.Environment = function DebuggerEnvironment() {};
          Debugger.Source = function DebuggerSource() {};
          g.Debugger = Debugger;
        })(globalThis);
        "#,
    )
}

pub fn new_date_object(ms: f64) -> *mut jsapi::JSObject {
    with_scope(|scope| {
        v8::Date::new(scope, ms)
            .map(|date| store_object(scope, date.into()))
            .unwrap_or(ptr::null_mut())
    })
}

/// A genuine invalid Date has a NaN time value; other objects have no date slot.
pub fn date_value(object: *mut jsapi::JSObject) -> Option<f64> {
    with_scope(|scope| {
        let object = object_local(scope, object)?;
        Some(v8::Local::<v8::Date>::try_from(object).ok()?.value_of())
    })
}

pub fn native_array_length(object: *mut jsapi::JSObject) -> Option<u32> {
    with_scope(|scope| {
        let object = object_local(scope, object)?;
        Some(v8::Local::<v8::Array>::try_from(object).ok()?.length())
    })
}

pub fn same_object(a: *mut jsapi::JSObject, b: *mut jsapi::JSObject) -> bool {
    a == b || with_scope(|scope| {
        object_local(scope, a).zip(object_local(scope, b))
            .is_some_and(|(a, b)| a.strict_equals(b.into()))
    })
}

/// Read an own index without consulting inherited values for holes. A getter
/// can throw or mutate later indices, so callers must convert one at a time.
pub fn own_array_element(object: *mut jsapi::JSObject, index: u32) -> Result<Option<jsapi::JSVal>, ()> {
    with_scope(|hs| {
        v8::tc_scope!(scope, hs);
        let array = object_local(scope, object).unwrap();
        let key = v8::Integer::new_from_unsigned(scope, index).to_string(scope).unwrap();
        let value = match array.has_own_property(scope, key.into()) {
            Some(false) => return Ok(None),
            Some(true) => array.get_index(scope, index),
            None => None,
        };
        if let Some(error) = scope.exception() {
            set_pending_exception(crate::bindings_bridge::v8_to_jsval(scope, error));
            return Err(());
        }
        Ok(value.map(|value| crate::bindings_bridge::v8_to_jsval(scope, value)))
    })
}

// ── JSVal type query ──────────────────────────────────────────────────────

pub fn js_type_of_value(val: jsapi::JSVal) -> jsapi::JSType {
    if val.is_undefined() {
        jsapi::JSType::JSTYPE_UNDEFINED
    } else if val.is_null() {
        jsapi::JSType::JSTYPE_NULL
    } else if val.is_boolean() {
        jsapi::JSType::JSTYPE_BOOLEAN
    } else if val.is_number() {
        jsapi::JSType::JSTYPE_NUMBER
    } else if val.is_string() {
        jsapi::JSType::JSTYPE_STRING
    } else if val.is_object() {
        jsapi::JSType::JSTYPE_OBJECT
    } else {
        jsapi::JSType::JSTYPE_OBJECT
    }
}

// ── Module private ─────────────────────────────────────────────────────────

pub fn get_module_private(module: *mut jsapi::JSObject) -> jsapi::JSVal {
    if module.is_null() {
        return jsapi::JSVal::undefined();
    }
    MODULE_PRIVATES.with(|m| {
        m.borrow()
            .get(&(module as usize))
            .copied()
            .unwrap_or_else(jsapi::JSVal::undefined)
    })
}

pub fn set_module_private(module: *mut jsapi::JSObject, value: jsapi::JSVal) {
    if module.is_null() {
        return;
    }
    MODULE_PRIVATES.with(|m| {
        m.borrow_mut().insert(module as usize, value);
    });
}

// ── Array detection by JSVal ───────────────────────────────────────────────

pub fn is_array_object_from_value(val: jsapi::JSVal) -> bool {
    let obj = val.to_object();
    if obj.is_null() {
        return false;
    }
    ARRAYS.with(|m| m.borrow().contains_key(&(obj as usize)))
}

// ── Property query ─────────────────────────────────────────────────────────

pub fn has_own_property_by_id(obj: *mut jsapi::JSObject, id: jsapi::jsid) -> bool {
    if obj.is_null() {
        return false;
    }
    if id.is_string() {
        let name = string_text(id.to_string());
        if let Some(name) = name {
            return PROPERTIES.with(|m| m.borrow().contains_key(&(obj as usize, name)));
        }
    }
    if id.is_int() {
        let idx = id.to_int() as u32;
        return ARRAYS.with(|m| {
            m.borrow()
                .get(&(obj as usize))
                .is_some_and(|v| (idx as usize) < v.len())
        });
    }
    false
}

pub fn has_own_property_by_name(obj: *mut jsapi::JSObject, name: &str) -> Option<bool> {
    if !isolate_ready() {
        return Some(has_property_by_name(obj, name));
    }
    with_scope(|hs| {
        v8::tc_scope!(scope, hs);
        let target = object_local(scope, obj)?;
        let key = v8::String::new(scope, name)?;
        let result = target.has_own_property(scope, key.into());
        if let Some(error) = scope.exception() {
            set_pending_exception(crate::bindings_bridge::v8_to_jsval(scope, error));
            return None;
        }
        result
    })
}

pub fn has_property_by_name(obj: *mut jsapi::JSObject, name: &str) -> bool {
    if obj.is_null() {
        return false;
    }
    PROPERTIES.with(|m| m.borrow().contains_key(&(obj as usize, name.to_string())))
}

// ── Global object event dispatch ───────────────────────────────────────────

pub fn fire_on_new_global_object(global: *mut jsapi::JSObject) {
    // Minimal: run a microtask checkpoint so queued callbacks (Debugger hooks) run.
    let _ = global;
    dispatchable_run(std::ptr::null_mut());
}

// ── Internal: scope helper ─────────────────────────────────────────────────

struct WindowInterfaces {
    global: usize,
    define: fn(&mut crate::context::JSContext, jsapi::HandleObject, &[u8]),
}

pub(crate) fn enter_binding_realm(scope: &v8::PinScope) -> Option<crate::realm::AutoRealm<'static>> {
    let window = scope.get_current_context().get_slot::<WindowInterfaces>()?;
    let global = window.global as *mut jsapi::JSObject;
    (global != current_global_object()).then(|| crate::realm::AutoRealm::new((), global))
}

fn resolve_interface(
    scope: &mut v8::PinScope,
    key: v8::Local<v8::Name>,
    args: v8::PropertyCallbackArguments,
    mut result: v8::ReturnValue,
) {
    let Some(interfaces) = args.holder().get_creation_context(scope)
        .and_then(|context| context.get_slot::<WindowInterfaces>()) else {
        return;
    };
    let name = key.to_rust_string_lossy(scope);
    let global = interfaces.global as *mut jsapi::JSObject;
    in_caller_scope(scope, || {
        let mut realm = crate::realms::AutoRealm::new((), global);
        (interfaces.define)(&mut realm, current_global_handle(), name.as_bytes());
    });
    let value = PROPERTIES.with_borrow(|props| props.get(&(interfaces.global, name)).copied());
    if let Some(value) = value.and_then(|v| crate::bindings_bridge::jsval_to_v8(scope, v)) {
        result.set(value);
    }
}

/// Expose WebIDL names without constructing every prototype on each navigation.
pub fn install_window_interfaces(
    global: *mut jsapi::JSObject,
    names: &[&[u8]],
    define: fn(&mut crate::context::JSContext, jsapi::HandleObject, &[u8]),
) {
    with_scope(|scope| {
        let context = scope.get_current_context();
        context.set_slot(std::rc::Rc::new(WindowInterfaces {
            global: global as usize,
            define,
        }));
        let window = context.global(scope);
        for name in names {
            let Some(key) =
                v8::String::new_from_one_byte(scope, name, v8::NewStringType::Internalized)
            else {
                continue;
            };
            if window.has_own_property(scope, key.into()) == Some(false) {
                // The generated binding replaces this accessor itself. V8's lazy
                // data property requires the accessor to survive the callback.
                window.set_accessor_with_configuration(
                    scope,
                    key.into(),
                    v8::AccessorConfiguration::new(resolve_interface)
                        .property_attribute(v8::PropertyAttribute::DONT_ENUM),
                );
            }
        }
    });
}

/// Helper: creates a HandleScope + ContextScope for the current global realm,
/// calls `f` with the HandleScope (so V8 handle allocation works).
pub(crate) fn with_scope<R>(f: impl FnOnce(&mut v8::PinScope) -> R) -> R {
    if SCOPE_DEPTH.with(|d| d.get()) > 0 {
        // Re-entered from a V8 callback that runs inside an open scope. The
        // isolate cell is already borrowed, so open a nested scope on the
        // callback's handle scope instead.
        let caller = CALLER_SCOPE.with(|c| c.get());
        if !caller.is_null() {
            SCOPE_DEPTH.with(|d| d.set(d.get() + 1));
            let _depth = ScopeDepthGuard;
            // SAFETY: `in_caller_scope` keeps the pointer installed only during
            // a live V8 callback. Borrow it only to obtain the entered context;
            // never alias the native callback's mutable scope on re-entry.
            let context = unsafe { (*caller).get_current_context() };
            v8::callback_scope!(unsafe callback, context);
            v8::scope!(hs, callback);
            let target = current_context(hs);
            // Re-entering a binding's own context masks the running promise
            // job's entry context when the receiver belongs to another frame.
            if target == context {
                return f(hs);
            }
            let cs = &mut v8::ContextScope::new(hs, target);
            return f(cs);
        }
    }
    SCOPE_DEPTH.with(|d| d.set(d.get() + 1));
    let _depth = ScopeDepthGuard;
    crate::V8_ISOLATE.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let isolate = borrow
            .as_mut()
            .expect("V8 isolate not initialised; call create_dom_global first");
        v8::scope!(hs, isolate);
        let local_ctx = current_context(hs);
        let cs = &mut v8::ContextScope::new(hs, local_ctx);
        f(cs)
    })
}

/// Thread-local JSContext token for Servo bindings that cannot thread `&mut JSContext`.
pub(crate) fn thread_js_context() -> Option<crate::context::JSContext> {
    GLOBAL_ID.with(|g| {
        g.borrow()
            .map(|_| unsafe { crate::context::JSContext::from_ptr(std::ptr::NonNull::dangling()) })
    })
}

#[cfg(all(test, feature = "v8"))]
mod tests {
    use super::*;

    static GLOBAL_CLASS: jsapi::JSClass = jsapi::JSClass {
        name: std::ptr::null(),
        flags: jsapi::JSCLASS_IS_DOMJSCLASS | jsapi::JSCLASS_IS_GLOBAL,
        cOps: std::ptr::null(),
        spec: std::ptr::null(),
        ext: std::ptr::null(),
        oOps: std::ptr::null(),
    };

    #[test]
    fn canonical_instances_do_not_consult_a_modified_prototype_constructor() {
        static NODE: jsapi::JSClass = jsapi::JSClass {
            flags: jsapi::JSCLASS_IS_DOMJSCLASS,
            ..GLOBAL_CLASS
        };
        for _ in 0..2 {
            let page = create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
            let prototype = js_new_object();
            define_interface(page, c"example", prototype);
            assert_eq!(evaluate_to_string(
                "globalThis.reads = 0; Object.defineProperty(example, 'constructor', { get() { ++reads; throw 1 } }); 'ok'"
            ).as_deref(), Some("ok"));
            for i in 0..3 {
                let slot = jsapi::JSVal::from_int32(i);
                let handle = new_canonical_wrapper(&NODE, prototype, [slot, jsapi::JSVal::undefined()]);
                assert_eq!(get_reserved_slot(handle, 0), slot);
                assert_eq!(get_non_ccw_object_global(handle), page);
                define_interface(page, c"item", handle);
                assert_eq!(evaluate_to_string(
                    "if (Object.getPrototypeOf(item) !== example || 'own' in item || reads) throw 1; item.own = 1; 'ok'"
                ).as_deref(), Some("ok"));
                collect_garbage();
            }
        }
    }

    #[test]
    fn canonical_wrappers_keep_their_handle_in_their_own_field() {
        static NODE: jsapi::JSClass = jsapi::JSClass {
            flags: jsapi::JSCLASS_IS_DOMJSCLASS,
            ..GLOBAL_CLASS
        };
        let page = create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        let prototype = js_new_object();
        define_interface(page, c"example", prototype);
        with_scope(|scope| object_local(scope, prototype).unwrap());
        let entries = || HANDLE_BY_V8_OBJECT.with_borrow(|handles| handles.len());
        let slots = || [jsapi::JSVal::undefined(); INLINE_SLOT_COUNT];
        let before = entries();
        let handle = new_canonical_wrapper(&NODE, prototype, slots());
        let later = new_canonical_wrapper(&NODE, prototype, slots());
        // Neither wrapper takes a place in the table of identities.
        assert_eq!(entries(), before);
        define_interface(page, c"first", handle);
        define_interface(page, c"second", later);
        assert_eq!(
            evaluate_to_string(
                "if (first === second || Object.getPrototypeOf(first) !== example) throw 1; first.own = 1; 'ok'"
            )
            .as_deref(),
            Some("ok")
        );
        with_scope(|scope| {
            assert_eq!(object_handle(scope, object_local(scope, handle).unwrap()), Some(handle));
            let second = object_local(scope, later).unwrap();
            assert_eq!(object_handle(scope, second), Some(later));
            // A wrapper stored again keeps the lower of its two handles, and
            // still takes no place in the table.
            let table = entries();
            let again = store_object(scope, second);
            assert_ne!(again, later);
            assert_eq!(object_handle(scope, second), Some(later.min(again)));
            assert_eq!(entries(), table);
            // An object that uses its internal fields for something else is
            // stored in the table, and keeps what they hold.
            let template = v8::ObjectTemplate::new(scope);
            assert!(template.set_internal_field_count(2));
            let other = template.new_instance(scope).unwrap();
            let stored = store_object(scope, other);
            assert_eq!(entries(), table + 1);
            assert_eq!(field_handle(scope, other), None);
            assert_eq!(object_handle(scope, other), Some(stored));
        });
        assert_eq!(
            evaluate_to_string("if (second.own) throw 1; second.own = 2; String(first.own + second.own)")
                .as_deref(),
            Some("3")
        );
        collect_garbage();
        with_scope(|scope| {
            assert_eq!(object_handle(scope, object_local(scope, handle).unwrap()), Some(handle));
        });
        assert_eq!(evaluate_to_string("String(first.own + second.own)").as_deref(), Some("3"));
    }

    #[test]
    fn native_nodes_keep_identity_when_first_seen_from_another_realm() {
        static NODE_CLASS: jsapi::JSClass = jsapi::JSClass {
            name: ptr::null(), flags: jsapi::JSCLASS_IS_DOMJSCLASS,
            cOps: ptr::null(), spec: ptr::null(), ext: ptr::null(), oOps: ptr::null(),
        };
        let page = create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        let prototype = js_new_object();
        let slots = [jsapi::JSVal::from_uint32(37), jsapi::JSVal::from_private(ptr::null())];
        let node = new_native_node(&NODE_CLASS, prototype, slots);
        assert_eq!(get_reserved_slot(node, 1), slots[1]);
        assert_eq!(get_prototype(node), prototype);
        assert_eq!(get_non_ccw_object_global(node), page);
        assert!(ptr::eq(get_object_class(node), &NODE_CLASS));
        collect_garbage();
        assert_eq!(evaluate_to_string("Object = () => { throw 1 }; 'changed'").as_deref(), Some("changed"));
        let second = create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        assert_ne!(page, second);
        thread_local! {
            static QUEUED_READ: std::cell::Cell<Option<v8::Global<v8::Object>>> =
                const { std::cell::Cell::new(None) };
        }
        fn read_node(
            scope: &mut v8::PinScope,
            args: v8::FunctionCallbackArguments,
            _: v8::ReturnValue,
        ) {
            let Ok(data) = v8::Local::<v8::External>::try_from(args.data()) else { return };
            if let Some(wrapper) = object_local(scope, data.value().cast()) {
                QUEUED_READ.set(Some(v8::Global::new(scope, wrapper)));
            }
        }
        with_scope(|scope| {
            assert_eq!(scope.get_microtasks_policy(), v8::MicrotasksPolicy::Auto);
            let data = v8::External::new(scope, node.cast());
            let job = v8::Function::builder(read_node).data(data.into()).build(scope).unwrap();
            scope.enqueue_microtask(job);
            let object = object_local(scope, node).unwrap();
            let early = QUEUED_READ.take();
            let reentered = early.is_some();
            scope.perform_microtask_checkpoint();
            let queued = early.or_else(|| QUEUED_READ.take()).expect("queued lookup did not run");
            let seen = v8::Local::new(scope, &queued);
            assert_eq!(
                (seen == object, object_handle(scope, seen) == Some(node)),
                (true, true),
                "identity and reverse lookup after queued read; reentered={reentered}",
            );
            let parent = object_local(scope, prototype).unwrap();
            assert_ne!(object.get_creation_context(scope).unwrap(), scope.get_current_context());
            assert_eq!(object.get_creation_context(scope), parent.get_creation_context(scope));
            assert_eq!(object.get_prototype(scope).unwrap(), parent);
            assert_eq!(object_handle(scope, object), Some(node));
            let value = v8::Integer::new(scope, 23);
            assert_eq!(object.set_index(scope, 0, value.into()), Some(true));
        });
        collect_garbage();
        enter_realm(page);
        with_scope(|scope| {
            let object = object_local(scope, node).unwrap();
            assert_eq!(object.get_index(scope, 0).unwrap().int32_value(scope), Some(23));
            assert_eq!(object_handle(scope, object), Some(node));
        });
        assert_eq!(get_reserved_slot(node, 0), jsapi::JSVal::from_uint32(37));
    }

    #[test]
    fn explicit_gc_runs_v8_callbacks_and_preserves_rooted_objects() {
        thread_local! {
            static PHASES: std::cell::Cell<(usize, bool)> = const { std::cell::Cell::new((0, true)) };
        }
        fn collect_from_callback(
            scope: &mut v8::PinScope,
            _: v8::FunctionCallbackArguments,
            _: v8::ReturnValue,
        ) {
            in_caller_scope(scope, collect_garbage);
        }

        set_gc_observer(|begin| {
            let (count, ordered) = PHASES.get();
            PHASES.set((count + 1, ordered && begin == (count % 2 == 0)));
        });
        collect_garbage();
        assert_eq!(used_heap_size(), 0);
        crate::V8_ISOLATE.with_borrow(|isolate| assert!(isolate.is_none()));
        create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        assert!(used_heap_size() > 0);
        let root = js_new_object();
        with_scope(|scope| {
            let obj = object_local(scope, root).unwrap();
            let value = v8::Integer::new(scope, 42);
            assert_eq!(obj.set_index(scope, 0, value.into()), Some(true));
        });
        PHASES.set((0, true));
        collect_garbage();
        let (count, ordered) = PHASES.get();
        assert!(ordered && count >= 2 && count % 2 == 0);
        with_scope(|scope| {
            let callback = v8::Function::new(scope, collect_from_callback).unwrap();
            let receiver = v8::undefined(scope);
            callback.call(scope, receiver.into(), &[]).unwrap();
            let (total, ordered) = PHASES.get();
            assert!(ordered && total > count && total % 2 == 0);
            let obj = object_local(scope, root).unwrap();
            let value = obj.get_index(scope, 0).unwrap();
            assert_eq!(value.int32_value(scope), Some(42));
        });
    }

    #[test]
    fn atomics_wait_follows_the_agent_across_realms() {
        for (can_block, expected) in [(true, "timed-out"), (false, "TypeError")] {
            std::thread::spawn(move || {
                for _ in 0..2 {
                    create_agent_global(&GLOBAL_CLASS, ptr::null_mut(), can_block, !can_block);
                    let result = evaluate_to_string(
                        "(() => {
                            const memory = new WebAssembly.Memory({shared:true, initial:1, maximum:1});
                            const view = new Int32Array(memory.buffer);
                            try { return Atomics.wait(view, 0, 0, 0); }
                            catch (e) { return e.name; }
                        })()",
                    );
                    assert_eq!(result.as_deref(), Some(expected));
                }
            })
            .join()
            .unwrap();
        }
    }

    #[test]
    fn reserved_slots_preserve_independent_wrapper_values() {
        let page = create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        let object = js_new_object();
        for slot in [0, 1, 7] {
            set_reserved_slot(object, slot, jsapi::JSVal::from_uint32(slot + 1));
        }
        set_reserved_slot(page, 7, jsapi::JSVal::from_object(object));
        assert_eq!(get_reserved_slot(page, 7).to_object(), object);
        assert_eq!(get_reserved_slot(object, 2), jsapi::JSVal::default());
        for slot in [0, 1, 7] {
            assert_eq!(get_reserved_slot(object, slot), jsapi::JSVal::from_uint32(slot + 1));
        }
        set_reserved_slot(object, 0, jsapi::JSVal::from_uint32(42));
        assert_eq!(get_reserved_slot(object, 0), jsapi::JSVal::from_uint32(42));
        assert_eq!(get_reserved_slot(page, 0), jsapi::JSVal::default());
        assert_eq!(get_reserved_slot(object, 0), jsapi::JSVal::from_uint32(42));
    }

    #[test]
    fn construct_runs_the_class_and_preserves_its_returned_object() {
        use crate::rust::wrappers2::Construct1;

        create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        let class = evaluate_script_value(
            "(class C { constructor(obj, n) { obj.n = new.target === C ? n : -1; return obj } })",
        ).unwrap();
        assert!(jsapi::IsConstructor(class.to_object()));
        assert!(!jsapi::IsConstructor(evaluate_script_value("() => {}").unwrap().to_object()));
        let object = js_new_object();
        let values = vec![jsapi::JSVal::from_object(object), jsapi::JSVal::from_int32(42)];
        let args = jsapi::HandleValueArray::from(&values);
        let mut result = ptr::null_mut();
        // SAFETY: the class, arguments and result storage outlive Construct1.
        assert!(unsafe {
            Construct1(&(), jsapi::HandleValue::from_raw(&raw const class), &args,
                jsapi::MutableHandleObject::from_raw(&raw mut result))
        });
        assert_eq!(result, object);
        assert_eq!(own_property_value(result, "n").unwrap().unwrap().to_number(), 42.0);
    }

    #[test]
    fn construct_preserves_a_proxy_traps_exception_and_leaves_output_untouched() {
        create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        let marker = evaluate_script_value("globalThis.marker = {}").unwrap();
        let proxy = evaluate_script_value(
            "new Proxy(class {}, { construct() { throw marker } })",
        ).unwrap();
        assert!(jsapi::IsConstructor(proxy.to_object()));
        let mut result = marker.to_object();
        // SAFETY: result is writable and there are no arguments.
        assert!(!unsafe {
            crate::rust::wrappers::Construct1(&(), proxy, jsapi::HandleValueArray::empty(), &raw mut result)
        });
        assert_eq!(result, marker.to_object());
        assert!(same_object(take_pending_exception().unwrap().to_object(), marker.to_object()));
    }

    #[test]
    fn same_value_compares_identity_nan_and_signed_zero() {
        create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        for (left, right, expected) in [
            ("globalThis.obj = {}", "obj", true),
            ("({})", "({})", false),
            ("NaN", "NaN", true),
            ("0", "-0", false),
        ] {
            let a = evaluate_script_value(left).unwrap();
            let b = evaluate_script_value(right).unwrap();
            let mut same = !expected;
            // SAFETY: both values and the out-parameter live through SameValue.
            assert!(unsafe {
                crate::rust::wrappers2::SameValue(&(), jsapi::HandleValue::from_raw(&raw const a),
                    jsapi::HandleValue::from_raw(&raw const b), &mut same)
            });
            assert_eq!(same, expected, "{left} vs {right}");
        }
    }

    #[test]
    fn dictionary_reads_invoke_inherited_getters_each_time() {
        create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        let obj = evaluate_script_value(
            "({count: 0, __proto__: {get key() { if (++this.count === 2) throw 42; return this.count }}})",
        ).unwrap().to_object();
        assert_eq!(dictionary_member(obj, c"key").unwrap().to_number(), 1.0);
        assert!(dictionary_member(obj, c"key").is_none());
        assert_eq!(take_pending_exception().unwrap().to_number(), 42.0);
        assert_eq!(dictionary_member(obj, c"key").unwrap().to_number(), 3.0);
        assert!(dictionary_member(obj, c"missing").unwrap().is_undefined());
    }

    #[test]
    fn own_property_reads_distinguish_absence_undefined_and_exceptions() {
        create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        let obj = evaluate_script_value(
            "({__proto__: {get inherited() { throw 1 }}, absentValue: undefined,
               get 名() { return 42 }, get bad() { throw 99 }})",
        ).unwrap().to_object();
        assert!(own_property_value(obj, "inherited").unwrap().is_none());
        assert!(own_property_value(obj, "absentValue").unwrap().unwrap().is_undefined());
        assert_eq!(own_property_value(obj, "名").unwrap().unwrap().to_number(), 42.0);
        assert!(own_property_value(obj, "bad").is_err());
        assert_eq!(take_pending_exception().unwrap().to_number(), 99.0);
    }

    #[test]
    fn number_arrays_preserve_values_and_have_fresh_identity() {
        create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        let numbers = [f64::NEG_INFINITY, -2.5, -0.0, 0.0, 42.0, 1e20, f64::INFINITY];
        let make = || try_number_array(numbers.into_iter().map(Some)).unwrap().to_object();
        let array = make();
        assert!(!same_object(array, make()));
        assert_eq!(native_array_length(array), Some(numbers.len() as u32));
        for (i, expected) in numbers.into_iter().enumerate() {
            let value = own_array_element(array, i as u32).unwrap().unwrap();
            assert!(value.is_number());
            assert_eq!(value.to_number().to_bits(), expected.to_bits());
        }
        let empty = try_number_array(std::iter::empty()).unwrap();
        assert_eq!(native_array_length(empty.to_object()), Some(0));
    }

    #[test]
    fn returned_sequences_live_only_as_long_as_the_page_keeps_them() {
        use crate::conversions::ToJSValConvertible;

        create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        let mut slot = jsapi::JSVal::undefined();
        let mut stored = jsapi::JSVal::undefined();
        let (weak, retained) = with_return_slot(&raw mut slot, || {
            let values = [jsapi::JSVal::from_uint32(42)];
            unsafe {
                values.to_jsval(ptr::null_mut(), jsapi::MutableHandle::from_raw(&raw mut stored));
                values.to_jsval(ptr::null_mut(), jsapi::MutableHandle::from_raw(&raw mut slot));
            }
            with_scope(|scope| {
                let array = object_local(scope, slot.to_object()).unwrap();
                (v8::Weak::new(scope, array), v8::Global::new(scope, array))
            })
        });
        collect_garbage();
        with_scope(|scope| {
            let array = v8::Local::new(scope, &retained);
            assert_eq!(array.get_index(scope, 0).unwrap().uint32_value(scope), Some(42));
        });
        drop(retained);
        collect_garbage();
        assert!(weak.is_empty());
        with_scope(|scope| {
            let array = object_local(scope, stored.to_object()).unwrap();
            assert_eq!(array.get_index(scope, 0).unwrap().uint32_value(scope), Some(42));
        });
    }

    #[test]
    fn number_arrays_decline_missing_isolates_and_mixed_sequences() {
        assert!(try_number_array([Some(1.0)].into_iter()).is_none());
        assert!(!isolate_ready());
        create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        let mut mixed = [Some(1.0), None, Some(3.0)].into_iter();
        assert!(try_number_array(&mut mixed).is_none());
        assert_eq!(mixed.next(), Some(Some(3.0)));
    }

    #[test]
    fn stored_rows_are_owned_by_the_result_array() {
        use crate::structured_clone::{
            self, Destination, HostReader, HostWriter, ReadTarget, StoredArray,
        };
        struct Plain;
        impl HostWriter for Plain {
            fn can_transfer(&self, _: *mut jsapi::JSObject) -> bool {
                false
            }
            fn transfer(&mut self, _: *mut jsapi::JSObject) -> Option<(u32, u64)> {
                None
            }
            fn serialize(&mut self, _: *mut jsapi::JSObject) -> Option<(u32, u32, u32)> {
                None
            }
        }
        impl HostReader for Plain {
            fn receive(&mut self, _: u32, _: u64) -> Option<*mut jsapi::JSObject> {
                None
            }
            fn deserialize(&mut self, _: u32, _: u32, _: u32) -> Option<*mut jsapi::JSObject> {
                None
            }
        }

        create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        let original =
            evaluate_script_value("({date: new Date(42), data: new Uint8Array([9])})").unwrap();
        let bytes =
            structured_clone::write(original, &[], &mut Plain, &mut Destination::Stored).unwrap();
        let roots = || OBJECT_MAP.with_borrow(|map| {
            map.pages.values().map(Vec::len).sum::<usize>() + map.temporary.len()
        });
        let before = roots();
        let snapshot = || {
            let mut value = structured_clone::StoredSnapshot::default();
            structured_clone::read(&bytes, &mut Plain, ReadTarget::Snapshot(&mut value), None)
                .unwrap();
            value
        };
        let weak = snapshot().inspect(|outer| {
            assert_eq!(roots(), before + 1);
            let result = snapshot().inspect(|inner| {
                assert_ne!(outer.get().to_object(), inner.get().to_object());
                assert_eq!(roots(), before + 2);
                Err::<(), _>("invalid key")
            });
            assert_eq!(result, Err("invalid key"));
            assert_eq!(roots(), before + 1);
            collect_garbage();
            with_scope(|scope| {
                let row = object_local(scope, outer.get().to_object()).unwrap();
                assert!(object_handle(scope, row).is_none());
                v8::Weak::new(scope, row)
            })
        });
        assert_eq!(roots(), before);
        collect_garbage();
        assert!(weak.is_empty());
        let mut rows = StoredArray::default();
        for _ in 0..128 {
            structured_clone::read(
                &bytes,
                &mut Plain,
                ReadTarget::Array(&mut rows),
                Some(("meta.id", 42.0)),
            )
            .unwrap();
        }
        assert_eq!(roots(), before);
        collect_garbage();
        let result = rows.finish();
        assert_eq!(roots(), before + 1);
        let weak = with_scope(|scope| {
            let array = object_local(scope, result.to_object()).unwrap();
            let first = array.get_index(scope, 0).unwrap();
            let last = array.get_index(scope, 127).unwrap();
            assert!(!first.strict_equals(last));
            let meta = v8::String::new(scope, "meta").unwrap();
            let id = v8::String::new(scope, "id").unwrap();
            let row = first.to_object(scope).unwrap();
            let nested = row
                .get(scope, meta.into())
                .unwrap()
                .to_object(scope)
                .unwrap();
            assert_eq!(
                nested.get(scope, id.into()).unwrap().number_value(scope),
                Some(42.0)
            );
            let weak = v8::Weak::new(scope, first);
            assert_eq!(array.delete_index(scope, 0), Some(true));
            weak
        });
        collect_garbage();
        assert!(weak.is_empty());
    }

    #[test]
    fn cached_modules_do_not_retain_finished_imports() {
        create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        for (source, expected) in [
            ("export default 42", v8::PromiseState::Fulfilled),
            ("await Promise.reject(42)", v8::PromiseState::Rejected),
        ] {
            let module = BoundModule::compile(source, "https://example.org/m.js", 1, None).unwrap();
            assert!(module.link());
            for _ in 0..2 {
                let (resolver, promise, weak) = with_scope(|scope| {
                    let resolver = v8::PromiseResolver::new(scope).unwrap();
                    let promise = resolver.get_promise(scope);
                    promise.mark_as_handled();
                    (
                        ImportResolver(v8::Global::new(scope, resolver)),
                        v8::Global::new(scope, promise),
                        v8::Weak::new(scope, promise),
                    )
                });
                assert!(module.evaluate_import(&resolver));
                drop(resolver);
                with_scope(|scope| {
                    assert_eq!(v8::Local::new(scope, &promise).state(), v8::PromiseState::Pending);
                });
                promises::checkpoint();
                with_scope(|scope| {
                    let promise = v8::Local::new(scope, &promise);
                    assert_eq!(promise.state(), expected);
                    if expected == v8::PromiseState::Rejected {
                        assert_eq!(promise.result(scope).integer_value(scope), Some(42));
                    }
                });
                drop(promise);
                collect_garbage();
                assert!(weak.is_empty());
            }
        }
    }

    #[test]
    fn read_promise_survives_pending_request_but_not_discarded_result() {
        create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        let resolver = promises::StreamResolver::pending();
        let mut slot = jsapi::JSVal::undefined();
        let (weak, retained) = with_return_slot(&mut slot, || {
            let handle = resolver.return_promise();
            with_scope(|scope| {
                let promise = object_local(scope, handle).unwrap();
                (v8::Weak::new(scope, promise), v8::Global::new(scope, promise))
            })
        });
        collect_garbage();
        assert!(resolver.settle_read(Ok(Some(jsapi::JSVal::from_uint32(42)))));
        drop(resolver);
        promises::checkpoint();
        collect_garbage();
        with_scope(|scope| {
            let promise = v8::Local::<v8::Promise>::try_from(v8::Local::new(scope, &retained)).unwrap();
            let record = promise.result(scope).to_object(scope).unwrap();
            let key = v8::String::new(scope, "value").unwrap();
            assert_eq!(record.get(scope, key.into()).unwrap().uint32_value(scope), Some(42));
        });
        drop(retained);
        collect_garbage();
        assert!(weak.is_empty());
    }

    #[test]
    fn only_pending_writes_keep_discarded_promises_alive() {
        create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        let resolver = promises::StreamResolver::pending();
        let mut slot = jsapi::JSVal::undefined();
        let weak = with_return_slot(&mut slot, || {
            let handle = resolver.return_promise();
            with_scope(|scope| {
                let promise = object_local(scope, handle).unwrap();
                v8::Weak::new(scope, promise)
            })
        });
        collect_garbage();
        assert!(!weak.is_empty());
        assert!(resolver.settle_write(Ok(())));
        drop(resolver);
        promises::checkpoint();
        collect_garbage();
        assert!(weak.is_empty());
    }

    #[test]
    fn pipe_reactions_release_fulfilled_and_rejected_writes() {
        struct Observer;
        thread_local! {
            static RESULTS: RefCell<Vec<bool>> = const { RefCell::new(Vec::new()) };
        }
        impl promises::Reaction for Observer {
            fn run(_: *mut jsapi::JSObject, result: Result<jsapi::JSVal, jsapi::JSVal>) {
                RESULTS.with_borrow_mut(|seen| seen.push(result.is_ok()));
            }
        }

        let page = create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        for result in [Ok(()), Err(jsapi::JSVal::undefined())] {
            let write = promises::StreamResolver::pending();
            let mut slot = jsapi::JSVal::undefined();
            let weak = with_return_slot(&mut slot, || {
                let handle = write.return_promise();
                with_scope(|scope| {
                    let promise = object_local(scope, handle).unwrap();
                    v8::Weak::new(scope, promise)
                })
            });
            write.mark_handled();
            assert!(write.is_pending());
            assert!(promises::observe::<Observer>(promises::PromiseSource::Write(&write), page));
            collect_garbage();
            assert!(!weak.is_empty());
            assert!(write.settle_write(result));
            assert!(!write.is_pending());
            drop(write);
            promises::checkpoint();
            collect_garbage();
            assert!(weak.is_empty());
        }
        RESULTS.with_borrow(|seen| assert_eq!(seen, &[true, false]));
    }

    #[test]
    fn native_promises_adopt_thenables_once_and_preserve_rejection_identity() {
        let page = create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        let pending = promises::pending();
        assert!(set_property(page, "native", jsapi::JSVal::from_object(pending)));
        let thenable = evaluate_script_value(
            "globalThis.seen = []; native.then(x => seen.push(x));
             ({then(resolve) { resolve('adopted'); resolve('twice'); }})",
        ).unwrap();
        assert!(promises::settle(pending, Ok(thenable)));
        assert!(promises::settle(pending, Err(jsapi::JSVal::undefined())));
        dispatchable_run(ptr::null_mut());
        assert_eq!(evaluate_to_string("seen.join(',')").as_deref(), Some("adopted"));
        assert!(promises::state(pending) == jsapi::PromiseState::Fulfilled);

        let reason = evaluate_script_value("globalThis.reason = new Error('no')").unwrap();
        let rejected = promises::settled(Err(reason));
        assert!(set_property(page, "failed", jsapi::JSVal::from_object(rejected)));
        assert!(evaluate_script("failed.catch(e => seen.push(e === reason))"));
        assert!(promises::handled(rejected));
        assert_eq!(promises::result(rejected).to_object(), reason.to_object());
        assert_eq!(evaluate_to_string("seen.join(',')").as_deref(), Some("adopted,true"));
    }

    #[test]
    fn non_global_objects_resolve_to_creation_global() {
        let global = create_dom_global(std::ptr::null_mut(), &GLOBAL_CLASS, std::ptr::null_mut());
        let object = js_new_object();
        leave_realm(None);

        assert_eq!(get_non_ccw_object_global(object), global);
        let _realm = crate::realms::AutoRealm::new((), object);
        assert_eq!(current_global_handle().get(), global);
    }

    #[test]
    fn objects_created_in_window_proxy_realm_resolve_to_window() {
        let window = create_dom_global(std::ptr::null_mut(), &GLOBAL_CLASS, std::ptr::null_mut());
        let proxy = js_new_object();
        assert!(set_window_proxy(window, proxy));
        enter_realm(proxy);
        let object = js_new_object();
        leave_realm(None);

        assert_eq!(get_non_ccw_object_global(object), window);
    }

    #[test]
    fn window_proxy_creation_maps_proxy_to_window() {
        let window = create_dom_global(std::ptr::null_mut(), &GLOBAL_CLASS, std::ptr::null_mut());
        let proxy = new_proxy_object(std::ptr::null_mut(), std::ptr::null(), window, false);

        assert_eq!(get_non_ccw_object_global(proxy), window);
    }

    #[test]
    fn retired_host_world_releases_only_unreachable_receivers() {
        let page = create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        assert!(set_property(page, "window", jsapi::JSVal::from_object(page)));
        let (weak, escaped) = with_scope(|hs| {
            let (_, window) = host_world(hs, page).unwrap();
            (v8::Weak::new(hs, window), v8::Global::new(hs, window))
        });
        let other = create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        assert!(set_property(other, "window", jsapi::JSVal::from_object(other)));
        let live = with_scope(|hs| {
            let (_, window) = host_world(hs, other).unwrap();
            v8::Weak::new(hs, window)
        });
        retire_host_world(page);
        retire_host_world(page);
        collect_garbage();
        with_scope(|hs| {
            let receiver = v8::Local::new(hs, &escaped);
            assert_eq!(host_window_page(hs, receiver), Some(page as usize));
        });
        drop(escaped);
        collect_garbage();
        assert!(weak.is_empty());
        assert!(!live.is_empty());
    }

    #[test]
    fn window_assignments_create_bindings_only_in_the_page() {
        let page = create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        let proxy = new_proxy_object(ptr::null_mut(), ptr::null(), page, false);
        let window = jsapi::JSVal::from_object(proxy);
        assert!(set_property(page, "window", window));
        assert!(set_property(page, "view", jsapi::JSVal::from_object(page)));
        assert!(evaluate_script("window.pageFn = () => 42"));
        assert_eq!(
            evaluate_to_string("window === globalThis && view === window && pageFn()").as_deref(),
            Some("42")
        );
        evaluate_in_host_world(page, "window.hostOnly = 1").expect("host assignment");
        assert_eq!(
            evaluate_to_string("typeof hostOnly").as_deref(),
            Some("undefined")
        );

        let other = create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        assert!(set_property(other, "foreign", window));
        assert_eq!(
            evaluate_to_string("foreign !== globalThis && typeof pageFn").as_deref(),
            Some("undefined")
        );
    }

    #[test]
    fn unwrapping_checks_the_current_origin_and_preserves_identity() {
        let page = create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        let object = js_new_object();
        let proxy = new_proxy_object(ptr::null_mut(), ptr::null(), page, false);
        assert_eq!(accessible_object(object, true), object);
        let caller = create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        assert!(accessible_object(object, true).is_null());
        assert!(accessible_object(proxy, false).is_null());
        set_window_origin(page, Some("https://example.test"));
        set_window_origin(caller, Some("https://example.test"));
        assert_eq!(accessible_object(object, true), object);
        assert_eq!(accessible_object(proxy, true), proxy);
        assert_eq!(accessible_object(proxy, false), page);
        set_window_origin(page, None);
        assert!(accessible_object(object, true).is_null());
    }

    #[test]
    fn native_callback_receives_the_supplied_this_value() {
        unsafe extern "C" fn receiver(
            _: *mut jsapi::JSContext,
            argc: u32,
            vp: *mut jsapi::JSVal,
        ) -> bool {
            // SAFETY: call_function supplies the native callback frame.
            let args = unsafe { jsapi::CallArgs::from_vp(vp, argc) };
            args.rval().set(args.thisv().get());
            true
        }

        create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        let fun = js_new_function(ptr::null_mut(), Some(receiver), 0, 0, None);
        let this = jsapi::JSVal::from_object(js_new_object());
        let mut result = jsapi::JSVal::undefined();
        assert!(call_function(
            ptr::null_mut(),
            this,
            jsapi::JSVal::from_object(get_function_object(fun)),
            jsapi::HandleValueArray::empty(),
            &raw mut result,
        ));
        assert_eq!(result, this);
    }

    #[test]
    fn binding_descriptor_and_native_callee_agree_in_each_realm() {
        // Leaving vp[0] alone returns the actual callee to the script.
        unsafe extern "C" fn identity(cx: *mut jsapi::JSContext, argc: u32, vp: *mut jsapi::JSVal) -> bool {
            let args = unsafe { jsapi::CallArgs::from_vp(vp, argc) };
            let global = function_global(args.callee().get().to_object());
            if global != current_global_object() {
                return false;
            }
            if argc != 0 {
                let other = args.get(0).get();
                let mut result = jsapi::JSVal::undefined();
                if !call_function(cx, jsapi::JSVal::undefined(), other,
                    jsapi::HandleValueArray::empty(), &raw mut result) || result != other {
                    return false;
                }
            }
            global == current_global_object()
        }
        let method = jsapi::JSFunctionSpec {
            name: jsapi::JSPropertySpec_Name { string_: c"identity".as_ptr() },
            call: jsapi::JSNativeWrapper { op: Some(identity), info: ptr::null() },
            nargs: 1,
            flags: jsapi::JSPROP_ENUMERATE as u16,
            selfHostedName: ptr::null(),
        };
        let mut previous = ptr::null_mut();
        for _ in 0..2 {
            let global = create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
            let holder = js_new_object();
            crate::bindings_bridge::define_methods(holder, std::slice::from_ref(&method)).unwrap();
            let id = jsapi::jsid::from_string(strings::from_str("identity"));
            let mut desc = jsapi::PropertyDescriptor::default();
            let mut missing = true;
            assert!(get_property_descriptor_by_jsid(holder, id, &mut desc, &mut missing));
            assert!(!missing);
            assert_ne!(desc.value().to_object(), previous);
            assert!(set_property(global, "saved", desc.value()));
            assert!(set_property(global, "holder", jsapi::JSVal::from_object(holder)));
            assert_eq!(evaluate_to_string("saved === holder.identity && saved.length === 1 &&
                holder.identity() === saved && delete holder.identity && saved() === saved")
                .as_deref(), Some("true"));
            if !previous.is_null() {
                assert!(set_property(global, "other", jsapi::JSVal::from_object(previous)));
                collect_garbage();
                assert_eq!(evaluate_to_string("saved(other) === saved && other() === other &&
                    other(saved) === other && saved() === saved").as_deref(), Some("true"));
                assert_eq!(current_global_object(), global);
            }
            previous = desc.value().to_object();
            assert!(get_property_descriptor_by_jsid(holder, id, &mut desc, &mut missing));
            assert!(missing);
        }
    }

    #[test]
    fn holder_copy_preserves_native_descriptors_without_reading_getters() {
        let global = create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        let source = js_new_object();
        let target = js_new_object();
        assert!(set_property(global, "holder", jsapi::JSVal::from_object(source)));
        assert!(set_property(global, "destination", jsapi::JSVal::from_object(target)));
        assert!(evaluate_script(r#"
            const token = Symbol('token');
            let reads = 0;
            Object.setPrototypeOf(holder, { inherited: 1 });
            Object.defineProperty(holder, token, {value: holder, writable: true});
            Object.defineProperty(holder, 'own', {
                get() { ++reads; return this; }, enumerable: true, configurable: true
            });
        "#));
        assert!(crate::bindings_bridge::copy_own_properties(target, source));
        assert_eq!(evaluate_to_string(r#"(() => {
            const data = Object.getOwnPropertyDescriptor(destination, token);
            const accessor = Object.getOwnPropertyDescriptor(destination, 'own');
            return reads === 0 && !Object.hasOwn(destination, 'inherited') &&
                data.value === holder && data.writable && !data.enumerable && !data.configurable &&
                accessor.enumerable && accessor.configurable && accessor.set === undefined &&
                accessor.get === Object.getOwnPropertyDescriptor(holder, 'own').get &&
                destination.own === destination && reads === 1;
        })()"#).as_deref(), Some("true"));
    }

    #[test]
    fn rejected_prototype_changes_preserve_exceptions_and_identity() {
        create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        let parent = js_new_object();
        let frozen = evaluate_script_value("Object.preventExtensions({})").unwrap().to_object();
        let before = get_prototype(frozen);
        assert!(set_prototype(frozen, parent).is_null());
        let error = take_pending_exception().expect("missing TypeError");
        assert_eq!(get_prototype(frozen), before);
        let ty = evaluate_script_value("TypeError.prototype").unwrap().to_object();
        with_scope(|scope| {
            let error = object_local(scope, error.to_object()).unwrap();
            assert_eq!(error.get_prototype(scope).unwrap(), object_local(scope, ty).unwrap());
        });

        let marker = evaluate_script_value("globalThis.marker = {}").unwrap();
        let proxy = evaluate_script_value("new Proxy({}, { setPrototypeOf() { throw marker } })").unwrap();
        assert!(set_prototype(proxy.to_object(), parent).is_null());
        assert!(same_object(take_pending_exception().unwrap().to_object(), marker.to_object()));
    }

    #[test]
    fn objects_inherit_realm_from_prototype() {
        let global = create_dom_global(std::ptr::null_mut(), &GLOBAL_CLASS, std::ptr::null_mut());
        let proto = js_new_object();
        leave_realm(None);
        let object = js_new_object_with_proto(std::ptr::null(), proto);

        assert_eq!(get_non_ccw_object_global(object), global);
    }

    #[test]
    fn layout_can_read_classes_without_the_script_threads_v8_roots() {
        let handles = std::thread::spawn(|| {
            create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
            let mut handles = Vec::new();
            for i in 0..2049 {
                let object = if i % 3 == 0 {
                    js_new_object()
                } else {
                    js_new_object_with_class(&GLOBAL_CLASS)
                };
                set_reserved_slot(object, 0, jsapi::JSVal::from_int32(i));
                handles.push(object.addr());
            }
            collect_garbage();
            for (i, &address) in handles.iter().enumerate().rev() {
                let handle = address as *mut jsapi::JSObject;
                assert_eq!(get_reserved_slot(handle, 0).to_int32(), i as i32);
            }
            handles
        })
        .join()
        .unwrap();
        for (i, &address) in handles.iter().enumerate() {
            let class = if i % 3 == 0 { &jsapi::ProxyClass } else { &GLOBAL_CLASS };
            assert!(ptr::eq(get_object_class(address as *mut _), class));
            assert!(ptr::eq(get_object_class((address + 1) as *mut _), &jsapi::ProxyClass));
        }
        assert!(ptr::eq(get_object_class(ptr::null_mut()), &jsapi::ProxyClass));
    }

    #[test]
    fn objects_resolve_realm_through_prototype_chain() {
        let global = create_dom_global(std::ptr::null_mut(), &GLOBAL_CLASS, std::ptr::null_mut());
        let proto = js_new_object();
        let child_proto = js_new_object_with_proto(std::ptr::null(), proto);
        leave_realm(None);
        let object = js_new_object_with_proto(std::ptr::null(), child_proto);

        assert_eq!(get_non_ccw_object_global(object), global);
    }

    #[test]
    fn compile_and_execute_script_returns_value() {
        let _global = create_dom_global(std::ptr::null_mut(), &GLOBAL_CLASS, std::ptr::null_mut());
        let source = store_source_text("1 + 2");
        let script = compile_script_from_source_ptr(source);
        assert!(!script.is_null());
        assert!(source_text_from_ptr(source).is_none());
        let value = execute_script_handle(script).expect("execute");
        assert_eq!(value.to_int32(), 3);
        release_script(script);
        assert_eq!(
            evaluate_to_string("['rv', 8].join('')").as_deref(),
            Some("rv8")
        );
    }

    #[test]
    fn compiled_script_reuses_its_realm_and_restores_the_caller() {
        create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        assert!(evaluate_script("globalThis.count = 0"));
        let script = compile_script("++globalThis.count");
        let caller = create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        assert!(evaluate_script("globalThis.count = 100"));
        let depth = SAVED_REALMS.with(|stack| stack.borrow().len());
        for expected in 1..=3 {
            let value = execute_script_handle(script).expect("repeat execution");
            assert_eq!(value.to_int32(), expected);
            assert_eq!(current_global_object(), caller);
            assert_eq!(SAVED_REALMS.with(|stack| stack.borrow().len()), depth);
        }
        assert_eq!(evaluate_to_string("count").as_deref(), Some("100"));
        release_script(script);
    }

    #[test]
    fn compile_and_run_failures_leave_exceptions_without_consuming_the_script() {
        create_dom_global(ptr::null_mut(), &GLOBAL_CLASS, ptr::null_mut());
        let source = store_source_text("var =");
        assert!(compile_script_from_source_ptr(source).is_null());
        assert!(source_text_from_ptr(source).is_none());
        assert!(take_pending_exception().expect("syntax error").is_object());
        let script = compile_script("if (!globalThis.ran) { globalThis.ran = true; throw 42; } 7");
        assert!(!script.is_null());
        assert!(execute_script_handle(script).is_none());
        assert_eq!(
            take_pending_exception().expect("thrown value").to_int32(),
            42
        );
        assert_eq!(execute_script_handle(script).expect("retry").to_int32(), 7);
        release_script(script);
    }

    #[test]
    fn script_private_roundtrip() {
        let _global = create_dom_global(std::ptr::null_mut(), &GLOBAL_CLASS, std::ptr::null_mut());
        let script = compile_script("0");
        assert!(!script.is_null());
        set_script_private(script, jsapi::JSVal::from_int32(7));
        assert_eq!(get_script_private(script).to_int32(), 7);
        release_script(script);
        assert!(get_script_private(script).is_undefined());
        assert!(execute_script_handle(script).is_none());
    }

    #[test]
    fn bare_global_does_not_install_synthetic_window_members() {
        let _global = create_dom_global(std::ptr::null_mut(), &GLOBAL_CLASS, std::ptr::null_mut());
        assert_eq!(
            evaluate_to_string("[globalThis, Object.getPrototypeOf(globalThis)].map(
                o => Reflect.setPrototypeOf(o, {})).join()").as_deref(),
            Some("false,false")
        );
        // servo_v8_linking_smoke exercises dispatch on an actual WebIDL Window.
        assert_eq!(
            evaluate_to_string(
                "[typeof addEventListener,typeof dispatchEvent,typeof Event].join(',')"
            )
            .as_deref(),
            Some("undefined,undefined,undefined")
        );
    }
}
