/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use super::{enter_realm, in_caller_scope, leave_realm, object_value, store_object, with_scope};
use crate::bindings_bridge::{jsval_to_v8, v8_to_jsval};
use crate::jsapi::{JSObject, JSVal, PromiseState};
use rusty_v8 as v8;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;

thread_local! {
    static NEEDS_CHECKPOINT: Cell<bool> = const { Cell::new(false) };
    static RESOLVERS: RefCell<HashMap<*mut JSObject, v8::Global<v8::PromiseResolver>>> =
        RefCell::new(HashMap::new());
}

// When Servo enters V8 from a network task, automatic checkpoints can run a
// reader's release steps while its controller is still closing the stream.
pub(super) fn enqueue<R>(operation: impl FnOnce(&mut v8::PinScope) -> R) -> R {
    if super::SCOPE_DEPTH.get() != 0 {
        return with_scope(operation);
    }
    with_scope(|scope| {
        let policy = scope.get_microtasks_policy();
        scope.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);
        let result = operation(scope);
        scope.set_microtasks_policy(policy);
        NEEDS_CHECKPOINT.set(true);
        result
    })
}

pub(super) fn request_checkpoint() {
    NEEDS_CHECKPOINT.set(true);
}

/// Keep one Servo script entry intact across multiple top-level V8 calls.
/// Drop inside run_a_script, before its empty-stack checkpoint.
#[must_use]
pub fn defer_until_script_cleanup() -> Option<impl Drop> {
    // A nested script already runs under the outer V8 call's checkpoint policy.
    if super::SCOPE_DEPTH.get() != 0 {
        return None;
    }

    struct Restore(v8::MicrotasksPolicy, std::marker::PhantomData<*mut ()>);
    impl Drop for Restore {
        fn drop(&mut self) {
            with_scope(|scope| scope.set_microtasks_policy(self.0));
            request_checkpoint();
        }
    }

    // Release the isolate borrow between calls so Servo can re-enter V8.
    with_scope(|scope| {
        let policy = scope.get_microtasks_policy();
        scope.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);
        Some(Restore(policy, std::marker::PhantomData))
    })
}

pub fn checkpoint() {
    if super::SCOPE_DEPTH.get() == 0 && NEEDS_CHECKPOINT.replace(false) {
        with_scope(|scope| scope.perform_microtask_checkpoint());
    }
}

pub trait HostMicrotask {
    fn run(cx: &mut crate::context::JSContext, id: u32);
}

fn run_host_task<H: HostMicrotask>(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _: v8::ReturnValue,
) {
    let id = v8::Local::<v8::Uint32>::try_from(args.data()).expect("host task id");
    if let Some(mut cx) = super::thread_js_context() {
        in_caller_scope(scope, || H::run(&mut cx, id.value()));
    }
}

/// Keep DOM jobs scheduled by a script in FIFO order with that script's await continuations.
pub fn enqueue_from_script<H: HostMicrotask>(id: u32) -> bool {
    if super::CALLER_SCOPE.get().is_null() {
        return false;
    }
    with_scope(|scope| {
        let data = v8::Integer::new_from_unsigned(scope, id);
        let Some(task) = v8::Function::builder(run_host_task::<H>)
            .constructor_behavior(v8::ConstructorBehavior::Throw)
            .data(data.into())
            .build(scope)
        else {
            return false;
        };
        scope.enqueue_microtask(task);
        true
    })
}

fn promise<'s>(
    scope: &v8::PinScope<'s, '_>,
    object: *mut JSObject,
) -> Option<v8::Local<'s, v8::Promise>> {
    v8::Local::try_from(object_value(scope, object)?).ok()
}

pub fn pending() -> *mut JSObject {
    with_scope(|scope| {
        let resolver = v8::PromiseResolver::new(scope).expect("create promise resolver");
        let object = store_object(scope, resolver.get_promise(scope).into());
        RESOLVERS.with_borrow_mut(|map| map.insert(object, v8::Global::new(scope, resolver)));
        object
    })
}

pub fn settle(object: *mut JSObject, result: Result<JSVal, JSVal>) -> bool {
    settle_with(object, |scope, resolver| match result {
        Ok(value) => resolver.resolve(scope, jsval_to_v8(scope, value)?),
        Err(reason) => resolver.reject(scope, jsval_to_v8(scope, reason)?),
    })
}

pub enum BinaryResult {
    ArrayBuffer,
    Uint8Array,
}

/// Move the accumulated stream bytes into the result without rooting a second handle.
pub fn resolve_bytes(object: *mut JSObject, bytes: Vec<u8>, kind: BinaryResult) -> bool {
    settle_with(object, |scope, resolver| {
        let len = bytes.len();
        let buffer = super::stream_buffers::owned_buffer(scope, bytes);
        let result = match kind {
            BinaryResult::ArrayBuffer => buffer.into(),
            BinaryResult::Uint8Array => v8::Uint8Array::new(scope, buffer, 0, len)?.into(),
        };
        resolver.resolve(scope, result)
    })
}

/// Stream requests own their resolvers until the controller settles them.
pub struct StreamResolver(v8::Global<v8::PromiseResolver>);

impl StreamResolver {
    pub fn pending() -> Self {
        with_scope(|scope| {
            let resolver = v8::PromiseResolver::new(scope).expect("create stream resolver");
            Self(v8::Global::new(scope, resolver))
        })
    }

    pub fn return_promise(&self) -> *mut JSObject {
        with_scope(|scope| {
            let resolver = v8::Local::new(scope, &self.0);
            super::store_return_object(scope, resolver.get_promise(scope).into())
        })
    }

    pub fn mark_handled(&self) {
        with_scope(|scope| {
            let resolver = v8::Local::new(scope, &self.0);
            resolver.get_promise(scope).mark_as_handled();
        });
    }

    pub fn is_pending(&self) -> bool {
        with_scope(|scope| {
            let resolver = v8::Local::new(scope, &self.0);
            resolver.get_promise(scope).state() == v8::PromiseState::Pending
        })
    }

    pub fn settle_write(&self, result: Result<(), JSVal>) -> bool {
        enqueue(|scope| {
            let resolver = v8::Local::new(scope, &self.0);
            match result {
                Ok(()) => resolver.resolve(scope, v8::undefined(scope).into()),
                Err(reason) => resolver.reject(scope, jsval_to_v8(scope, reason)?),
            }
        }) == Some(true)
    }

    pub fn settle_read(&self, result: Result<Option<JSVal>, JSVal>) -> bool {
        enqueue(|scope| {
            let resolver = v8::Local::new(scope, &self.0);
            let chunk = match result {
                Ok(chunk) => chunk,
                Err(reason) => return resolver.reject(scope, jsval_to_v8(scope, reason)?),
            };
            // Public records inherit Object.prototype, including any then getter.
            let record = v8::Object::new(scope);
            let done = v8::String::new(scope, "done")?;
            let value = v8::String::new(scope, "value")?;
            let closed = v8::Boolean::new(scope, chunk.is_none());
            let chunk = jsval_to_v8(scope, chunk.unwrap_or_else(JSVal::undefined))?;
            record.create_data_property(scope, done.into(), closed.into())?;
            record.create_data_property(scope, value.into(), chunk)?;
            resolver.resolve(scope, record.into())
        }) == Some(true)
    }
}

/// The pipe's private read record must not inherit a page's `Object.prototype.then`.
pub fn resolve_pipe_read(object: *mut JSObject, chunk: Option<JSVal>) -> bool {
    settle_with(object, |scope, resolver| {
        let names = [
            v8::String::new(scope, "done")?.into(),
            v8::String::new(scope, "value")?.into(),
        ];
        let values = [
            v8::Boolean::new(scope, chunk.is_none()).into(),
            jsval_to_v8(scope, chunk.unwrap_or_else(JSVal::undefined))?,
        ];
        let record = v8::Object::with_prototype_and_properties(
            scope,
            v8::null(scope).into(),
            &names,
            &values,
        );
        resolver.resolve(scope, record.into())
    })
}

fn settle_with(
    object: *mut JSObject,
    run: impl FnOnce(&v8::PinScope, v8::Local<v8::PromiseResolver>) -> Option<bool>,
) -> bool {
    // A then getter may re-enter Servo before V8 has adopted the thenable.
    // Consume the capability first, even if the promise stays pending.
    let Some(resolver) = RESOLVERS.with_borrow_mut(|map| map.remove(&object)) else {
        return is_promise(object);
    };
    enqueue(|scope| {
        let resolver = v8::Local::new(scope, resolver);
        run(scope, resolver)
    }) == Some(true)
}

pub fn settled(result: Result<JSVal, JSVal>) -> *mut JSObject {
    let object = pending();
    if settle(object, result) {
        object
    } else {
        std::ptr::null_mut()
    }
}

pub fn is_promise(object: *mut JSObject) -> bool {
    with_scope(|scope| promise(scope, object).is_some())
}

pub fn state(object: *mut JSObject) -> PromiseState {
    with_scope(
        |scope| match promise(scope, object).expect("promise").state() {
            v8::PromiseState::Pending => PromiseState::Pending,
            v8::PromiseState::Fulfilled => PromiseState::Fulfilled,
            v8::PromiseState::Rejected => PromiseState::Rejected,
        },
    )
}

pub fn result(object: *mut JSObject) -> JSVal {
    with_scope(|scope| {
        let promise = promise(scope, object).expect("promise");
        if promise.state() == v8::PromiseState::Pending {
            return JSVal::undefined();
        }
        v8_to_jsval(scope, promise.result(scope))
    })
}

pub fn handled(object: *mut JSObject) -> bool {
    with_scope(|scope| promise(scope, object).is_some_and(|p| p.has_handler()))
}

pub fn mark_handled(object: *mut JSObject) -> bool {
    with_scope(|scope| {
        promise(scope, object)
            .map(|p| p.mark_as_handled())
            .is_some()
    })
}

pub trait Reaction {
    fn run(holder: *mut JSObject, result: Result<JSVal, JSVal>);
}

fn react<H: Reaction, const REJECT: bool>(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _: v8::ReturnValue,
) {
    let data = v8::Local::<v8::Object>::try_from(args.data()).expect("reaction data");
    let holder = super::object_handle(scope, data).expect("reaction holder");
    let previous = enter_realm(holder);
    let value = v8_to_jsval(scope, args.get(0));
    in_caller_scope(scope, || {
        H::run(holder, if REJECT { Err(value) } else { Ok(value) })
    });
    leave_realm(previous);
}

pub enum PromiseSource<'a> {
    Object(*mut JSObject),
    Write(&'a StreamResolver),
}

pub fn observe<H: Reaction>(source: PromiseSource, holder: *mut JSObject) -> bool {
    enqueue(|scope| {
        let promise = match source {
            PromiseSource::Object(object) => promise(scope, object)?,
            PromiseSource::Write(write) => v8::Local::new(scope, &write.0).get_promise(scope),
        };
        let data = object_value(scope, holder)?;
        let resolve = v8::Function::builder(react::<H, false>)
            .constructor_behavior(v8::ConstructorBehavior::Throw)
            .data(data)
            .build(scope)?;
        let reject = v8::Function::builder(react::<H, true>)
            .constructor_behavior(v8::ConstructorBehavior::Throw)
            .data(data)
            .build(scope)?;
        promise.then2(scope, resolve, reject)?;
        Some(())
    })
    .is_some()
}
