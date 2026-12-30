/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Native representation of JS Promise values.
//!
//! The V8 object store holds the promise. Multiple reference-counted DOM wrappers
//! can refer to that same object and its single settlement capability.

use std::cell::{Cell, RefCell};
use std::ops::DerefMut;
use std::rc::Rc;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::conversions::{ConversionResult, FromJSValConvertibleRc};
use js::jsapi::{
    Heap, JSContext as RawJSContext, JSObject, PromiseState,
};
use js::jsval::{JSVal, NullValue, UndefinedValue};
use js::realm::{AutoRealm, CurrentRealm};
use js::rust::wrappers2::JS_ClearPendingException;
use js::rust::{HandleObject, HandleValue};
use js::v8_glue::promises;
use script_bindings::conversions::SafeToJSValConvertible;
use script_bindings::reflector::{DomObject, MutDomObject, Reflector};
use script_bindings::settings_stack::run_a_script;

use crate::DomTypeHolder;
use crate::dom::bindings::conversions::root_from_object;
use crate::dom::bindings::error::{Error, ErrorToJsval};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{AsHandleValue, DomRoot};
use crate::dom::globalscope::GlobalScope;
use crate::dom::promisenativehandler::{Callback, PromiseNativeHandler};
use crate::microtask::{Microtask, MicrotaskRunnable};
use crate::realms::enter_auto_realm;

#[dom_struct]
#[cfg_attr(crown, crown::unrooted_must_root_lint::allow_unrooted_in_rc)]
pub(crate) struct Promise {
    reflector: Reflector,
}

impl Promise {
    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> Rc<Promise> {
        let mut realm = enter_auto_realm(cx, global);
        let cx = &mut realm.current_realm();
        Promise::new_in_realm(cx)
    }

    pub(crate) fn new_in_realm(current_realm: &mut CurrentRealm) -> Rc<Promise> {
        let cx = current_realm.deref_mut();
        rooted!(&in(cx) let obj = promises::pending());
        Promise::new_with_js_promise(cx, obj.handle())
    }

    pub(crate) fn duplicate(&self, cx: &mut JSContext) -> Rc<Promise> {
        Promise::new_with_js_promise(cx, self.reflector().get_jsobject())
    }

    #[expect(unsafe_code)]
    #[cfg_attr(crown, expect(crown::unrooted_must_root))]
    pub(crate) fn new_with_js_promise(_cx: &mut JSContext, obj: HandleObject) -> Rc<Promise> {
        assert!(promises::is_promise(obj.get()));
        let promise = Promise {
            reflector: Reflector::new(),
        };
        let promise = Rc::new(promise);
        unsafe {
            promise.init_reflector_without_associated_memory(obj.get());
        }
        promise
    }

    pub(crate) fn new_resolved(
        cx: &mut JSContext,
        global: &GlobalScope,
        value: impl SafeToJSValConvertible,
    ) -> Rc<Promise> {
        let mut realm = enter_auto_realm(cx, global);
        let cx = &mut realm.current_realm();
        rooted!(&in(cx) let mut rval = UndefinedValue());
        value.safe_to_jsval(cx, rval.handle_mut());
        rooted!(&in(cx) let p = promises::settled(Ok(rval.get())));
        assert!(!p.handle().is_null());
        Promise::new_with_js_promise(cx, p.handle())
    }

    pub(crate) fn new_rejected(
        cx: &mut JSContext,
        global: &GlobalScope,
        value: impl SafeToJSValConvertible,
    ) -> Rc<Promise> {
        let mut realm = enter_auto_realm(cx, global);
        let cx = &mut realm.current_realm();
        rooted!(&in(cx) let mut rval = UndefinedValue());
        value.safe_to_jsval(cx, rval.handle_mut());
        rooted!(&in(cx) let p = promises::settled(Err(rval.get())));
        assert!(!p.handle().is_null());
        Promise::new_with_js_promise(cx, p.handle())
    }

    pub(crate) fn resolve_bytes(&self, cx: &mut JSContext, bytes: Vec<u8>, kind: promises::BinaryResult) {
        let _realm = enter_auto_realm(cx, self);
        assert!(promises::resolve_bytes(self.promise_obj().get(), bytes, kind));
    }

    pub(crate) fn resolve_native<T>(&self, cx: &mut JSContext, val: &T)
    where
        T: SafeToJSValConvertible,
    {
        let mut realm = enter_auto_realm(cx, self);
        let cx = &mut realm.current_realm();
        rooted!(&in(cx) let mut v = UndefinedValue());
        val.safe_to_jsval(cx, v.handle_mut());
        self.resolve(cx, v.handle());
    }

    #[expect(unsafe_code)]
    pub(crate) fn resolve(&self, cx: &mut JSContext, value: HandleValue) {
        unsafe {
            if !promises::settle(self.promise_obj().get(), Ok(value.get())) {
                JS_ClearPendingException(cx);
            }
        }
    }

    pub(crate) fn reject_native<T>(&self, cx: &mut JSContext, val: &T)
    where
        T: SafeToJSValConvertible,
    {
        let mut realm = enter_auto_realm(cx, self);
        let cx = &mut realm.current_realm();
        rooted!(&in(cx) let mut v = UndefinedValue());
        val.safe_to_jsval(cx, v.handle_mut());
        self.reject(cx, v.handle());
    }

    pub(crate) fn reject_error(&self, cx: &mut JSContext, error: Error) {
        let mut realm = enter_auto_realm(cx, self);
        let cx = &mut realm.current_realm();
        rooted!(&in(cx) let mut v = UndefinedValue());
        error.to_jsval(cx, &self.global(), v.handle_mut());
        self.reject(cx, v.handle());
    }

    #[expect(unsafe_code)]
    pub(crate) fn reject(&self, cx: &mut JSContext, value: HandleValue) {
        unsafe {
            if !promises::settle(self.promise_obj().get(), Err(value.get())) {
                JS_ClearPendingException(cx);
            }
        }
    }

    pub(crate) fn is_fulfilled(&self) -> bool {
        let state = promises::state(self.promise_obj().get());
        matches!(state, PromiseState::Rejected | PromiseState::Fulfilled)
    }

    pub(crate) fn is_rejected(&self) -> bool {
        let state = promises::state(self.promise_obj().get());
        matches!(state, PromiseState::Rejected)
    }

    pub(crate) fn is_pending(&self) -> bool {
        let state = promises::state(self.promise_obj().get());
        matches!(state, PromiseState::Pending)
    }

    pub(crate) fn promise_obj(&self) -> HandleObject<'_> {
        self.reflector().get_jsobject()
    }

    pub(crate) fn append_native_handler(
        &self,
        cx: &mut CurrentRealm,
        handler: &PromiseNativeHandler,
    ) {
        handler.observe(cx, promises::PromiseSource::Object(self.promise_obj().get()));
    }

    pub(crate) fn get_promise_is_handled(&self) -> bool {
        promises::handled(self.promise_obj().get())
    }

    pub(crate) fn set_promise_is_handled(&self, _cx: &mut JSContext) -> bool {
        promises::mark_handled(self.promise_obj().get())
    }
}

impl PromiseNativeHandler {
    pub(crate) fn observe(&self, cx: &mut CurrentRealm, source: promises::PromiseSource) {
        run_a_script::<DomTypeHolder, _, _>(cx, &GlobalScope::from_current_realm(cx), |_| {
            assert!(promises::observe::<PromiseNativeHandler>(
                source, self.reflector().get_jsobject().get(),
            ));
        })
    }
}

impl promises::Reaction for PromiseNativeHandler {
    #[expect(unsafe_code)]
    fn run(holder: *mut JSObject, result: Result<JSVal, JSVal>) {
        // V8 calls this in the reaction's realm and keeps its handler alive as callback data.
        let mut cx = unsafe { script_bindings::script_runtime::temp_cx() };
        let mut cx = CurrentRealm::assert(&mut cx);
        let handler = unsafe { root_from_object::<Self>(holder, cx.raw_cx()) }
            .expect("native promise handler");
        rooted!(&in(cx) let value = result.unwrap_or_else(|reason| reason));
        if result.is_ok() {
            handler.resolved_callback(&mut cx, value.handle());
        } else {
            handler.rejected_callback(&mut cx, value.handle());
        }
    }
}

impl FromJSValConvertibleRc for Promise {
    #[expect(unsafe_code)]
    unsafe fn from_jsval(
        _cx: *mut RawJSContext,
        value: HandleValue,
    ) -> Result<ConversionResult<Rc<Promise>>, ()> {
        // TODO https://github.com/servo/mozjs/issues/749
        let mut cx = unsafe { script_bindings::script_runtime::temp_cx() };
        Self::safe_from_jsval(&mut cx, value)
    }

    fn safe_from_jsval(
        cx: &mut JSContext,
        value: HandleValue,
    ) -> Result<ConversionResult<Rc<Promise>>, ()> {
        if value.get().is_null() {
            return Ok(ConversionResult::Failure(c"null not allowed".into()));
        }

        let realm = CurrentRealm::assert(&mut *cx);
        let global_scope = GlobalScope::from_current_realm(&realm);

        let promise = Promise::new_resolved(cx, &global_scope, value);
        Ok(ConversionResult::Success(promise))
    }
}

/// The success steps of <https://webidl.spec.whatwg.org/#wait-for-all>
type WaitForAllSuccessSteps = Rc<dyn Fn(&mut JSContext, Vec<HandleValue>)>;

/// The failure steps of <https://webidl.spec.whatwg.org/#wait-for-all>
type WaitForAllFailureSteps = Rc<dyn Fn(&mut JSContext, HandleValue)>;

/// The fulfillment handler for the list of promises in
/// <https://webidl.spec.whatwg.org/#wait-for-all>.
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct WaitForAllFulfillmentHandler {
    /// The steps to call when all promises are resolved.
    #[ignore_malloc_size_of = "callbacks are hard"]
    #[no_trace]
    success_steps: WaitForAllSuccessSteps,

    /// The results of the promises.
    #[ignore_malloc_size_of = "mozjs"]
    #[expect(clippy::vec_box)]
    result: Rc<RefCell<Vec<Box<Heap<JSVal>>>>>,

    /// The index identifying which promise this handler is attached to.
    promise_index: usize,

    /// A count of fulfilled promises.
    #[conditional_malloc_size_of]
    fulfilled_count: Rc<RefCell<usize>>,
}

impl Callback for WaitForAllFulfillmentHandler {
    fn callback(&self, cx: &mut CurrentRealm, v: HandleValue) {
        // Let fulfillmentHandler be the following steps given arg:

        let equals_total = {
            // Set result[promiseIndex] to arg.
            let result = self.result.borrow_mut();
            result[self.promise_index].set(v.get());

            // Set fulfilledCount to fulfilledCount + 1.
            let mut fulfilled_count = self.fulfilled_count.borrow_mut();
            *fulfilled_count += 1;

            *fulfilled_count == result.len()
        };

        // If fulfilledCount equals total, then perform successSteps given result.
        if equals_total {
            let result_ref = self.result.borrow();
            let result_handles: Vec<HandleValue> =
                result_ref.iter().map(|v| v.as_handle_value()).collect();

            (self.success_steps)(cx, result_handles);
        }
    }
}

/// The rejection handler for the list of promises in
/// <https://webidl.spec.whatwg.org/#wait-for-all>.
#[derive(Clone, JSTraceable, MallocSizeOf)]
struct WaitForAllRejectionHandler {
    /// The steps to call if any promise rejects.
    #[ignore_malloc_size_of = "callbacks are hard"]
    #[no_trace]
    failure_steps: WaitForAllFailureSteps,

    /// Whether any promises have been rejected already.
    rejected: Cell<bool>,
}

impl Callback for WaitForAllRejectionHandler {
    fn callback(&self, cx: &mut CurrentRealm, v: HandleValue) {
        // Let rejectionHandlerSteps be the following steps given arg:

        if self.rejected.replace(true) {
            // If rejected is true, abort these steps.
            return;
        }

        // Set rejected to true.
        // Done above with `replace`.
        (self.failure_steps)(cx, v);
    }
}

/// The microtask for performing successSteps given « » in
/// <https://webidl.spec.whatwg.org/#wait-for-all>.
#[derive(JSTraceable, MallocSizeOf)]
pub(crate) struct WaitForAllSuccessStepsMicrotask {
    global: DomRoot<GlobalScope>,

    #[ignore_malloc_size_of = "Closure is hard"]
    #[no_trace]
    success_steps: WaitForAllSuccessSteps,
}

impl MicrotaskRunnable for WaitForAllSuccessStepsMicrotask {
    fn handler(&self, cx: &mut JSContext) {
        (self.success_steps)(cx, vec![]);
    }

    fn enter_realm<'cx>(&self, cx: &'cx mut JSContext) -> AutoRealm<'cx> {
        enter_auto_realm(cx, &*self.global)
    }
}

/// <https://webidl.spec.whatwg.org/#wait-for-all>
#[cfg_attr(crown, expect(crown::unrooted_must_root))]
fn wait_for_all(
    cx: &mut CurrentRealm,
    global: &GlobalScope,
    promises: Vec<Rc<Promise>>,
    success_steps: WaitForAllSuccessSteps,
    failure_steps: WaitForAllFailureSteps,
) {
    // Let fulfilledCount be 0.
    let fulfilled_count: Rc<RefCell<usize>> = Default::default();

    // Let rejected be false.
    // Note: done below when constructing a rejection handler.

    // Let rejectionHandlerSteps be the following steps given arg:
    // Note: implemented with the `WaitForAllRejectionHandler`.

    // Let rejectionHandler be CreateBuiltinFunction(rejectionHandlerSteps, « »):
    // Note: done as part of attaching the `WaitForAllRejectionHandler` as native rejection handler.
    let rejection_handler = WaitForAllRejectionHandler {
        failure_steps,
        rejected: Default::default(),
    };

    // Let total be promises’s size.
    // Note: done using the len of result.

    // If total is 0, then:
    if promises.is_empty() {
        // Queue a microtask to perform successSteps given « ».
        global.enqueue_microtask(
            cx,
            Microtask::WaitForAllSuccessSteps(WaitForAllSuccessStepsMicrotask {
                global: DomRoot::from_ref(global),
                success_steps,
            }),
        );

        // Return.
        return;
    }

    // Let index be 0.
    // Note: done with `enumerate` below.

    // Let result be a list containing total null values.
    let result: Rc<RefCell<Vec<Box<Heap<JSVal>>>>> = Default::default();

    // For each promise of promises:
    for (promise_index, promise) in promises.into_iter().enumerate() {
        let result = result.clone();

        {
            // Note: adding a null value for this promise result.
            let mut result_list = result.borrow_mut();
            rooted!(&in(cx) let null_value = NullValue());
            result_list.push(Heap::boxed(null_value.get()));
        }

        // Let promiseIndex be index.
        // Note: done with `enumerate` above.

        // Let fulfillmentHandler be the following steps given arg:
        // Note: implemented with the `WaitForAllFulFillmentHandler`.

        // Let fulfillmentHandler be CreateBuiltinFunction(fulfillmentHandler, « »):
        // Note: passed below to avoid the need to root it.

        // Perform PerformPromiseThen(promise, fulfillmentHandler, rejectionHandler).
        let handler = PromiseNativeHandler::new(
            cx,
            global,
            Some(Box::new(WaitForAllFulfillmentHandler {
                success_steps: success_steps.clone(),
                result,
                promise_index,
                fulfilled_count: fulfilled_count.clone(),
            })),
            Some(Box::new(rejection_handler.clone())),
        );
        promise.append_native_handler(cx, &handler);

        // Set index to index + 1.
        // Note: done above with `enumerate`.
    }
}

/// <https://webidl.spec.whatwg.org/#waiting-for-all-promise>
pub(crate) fn wait_for_all_promise(
    cx: &mut CurrentRealm,
    global: &GlobalScope,
    promises: Vec<Rc<Promise>>,
) -> Rc<Promise> {
    // Let promise be a new promise of type Promise<sequence<T>> in realm.
    let promise = Promise::new(cx, global);
    let success_promise = promise.clone();
    let failure_promise = promise.clone();

    // Let successSteps be the following steps, given results:
    let success_steps = Rc::new(move |cx: &mut JSContext, results: Vec<HandleValue>| {
        // Resolve promise with results.
        success_promise.resolve_native(cx, &results);
    });

    // Let failureSteps be the following steps, given reason:
    let failure_steps = Rc::new(move |cx: &mut JSContext, reason: HandleValue| {
        // Reject promise with reason.
        failure_promise.reject_native(cx, &reason);
    });

    // Wait for all with promises, given successSteps and failureSteps.
    wait_for_all(cx, global, promises, success_steps, failure_steps);

    // Return promise.
    promise
}
