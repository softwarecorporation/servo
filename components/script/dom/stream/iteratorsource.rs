/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::rc::Rc;

use js::context::JSContext;
use js::jsapi::Heap;
use js::jsval::JSVal;
use js::realm::CurrentRealm;
use js::rust::HandleValue;
use js::v8_glue::iterator;

use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::Dom;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::Promise;
use crate::dom::promisenativehandler::{Callback, PromiseNativeHandler};
use crate::dom::stream::readablestreamdefaultcontroller::ReadableStreamDefaultController;
use crate::realms::enter_auto_realm;

/// <https://streams.spec.whatwg.org/#readable-stream-from-iterable>
#[derive(JSTraceable)]
pub(crate) struct IteratorSource {
    iterator: Box<Heap<JSVal>>,
    next: Box<Heap<JSVal>>,
    synchronous: bool,
}

impl IteratorSource {
    pub(crate) fn acquire(value: HandleValue) -> Fallible<Self> {
        let (iterator, next, synchronous) =
            iterator::acquire(value.get()).map_err(|_| Error::JSFailed)?;
        Ok(Self {
            iterator: Heap::boxed(iterator),
            next: Heap::boxed(next),
            synchronous,
        })
    }

    pub(crate) fn pull(
        &self,
        cx: &mut JSContext,
        controller: &ReadableStreamDefaultController,
    ) -> Fallible<Rc<Promise>> {
        let result =
            iterator::next(self.iterator.get(), self.next.get()).map_err(|_| Error::JSFailed)?;
        // Async-from-sync unwraps the value, whereas an async iterator awaits
        // the whole result and preserves the identity of the chunk inside it.
        let (awaited, step) = if self.synchronous {
            let (done, value) = iterator::unpack(result, true).map_err(|_| Error::JSFailed)?;
            (value, Step::SyncValue(Dom::from_ref(controller), done))
        } else {
            (result, Step::AsyncResult(Dom::from_ref(controller)))
        };
        Ok(step.after(cx, &controller.global(), awaited))
    }

    pub(crate) fn cancel(
        &self,
        cx: &mut JSContext,
        global: &GlobalScope,
        reason: HandleValue,
    ) -> Fallible<Rc<Promise>> {
        let result =
            iterator::close(self.iterator.get(), reason.get()).map_err(|_| Error::JSFailed)?;
        let Some(result) = result else {
            return Ok(Promise::new_resolved(cx, global, ()));
        };
        if self.synchronous {
            let (_, value) = iterator::unpack(result, true).map_err(|_| Error::JSFailed)?;
            return Ok(Promise::new_resolved(cx, global, value));
        }
        Ok(Step::AsyncReturn.after(cx, global, result))
    }
}

#[derive(JSTraceable, MallocSizeOf)]
enum Step {
    SyncValue(Dom<ReadableStreamDefaultController>, bool),
    AsyncResult(Dom<ReadableStreamDefaultController>),
    AsyncReturn,
}

impl Step {
    fn after(self, cx: &mut JSContext, global: &GlobalScope, value: JSVal) -> Rc<Promise> {
        let awaited = Promise::new_resolved(cx, global, value);
        let result = Promise::new(cx, global);
        let handler = PromiseNativeHandler::new(
            cx,
            global,
            Some(Box::new(Fulfill {
                step: self,
                result: result.clone(),
            })),
            Some(Box::new(Reject(result.clone()))),
        );
        let mut realm = enter_auto_realm(cx, global);
        awaited.append_native_handler(&mut realm.current_realm(), &handler);
        result
    }

    fn finish(&self, cx: &mut CurrentRealm, result: HandleValue) -> Fallible<()> {
        let (controller, done, chunk) = match self {
            Self::SyncValue(controller, done) => (controller, *done, result.get()),
            Self::AsyncResult(controller) => {
                let (done, value) =
                    iterator::unpack(result.get(), false).map_err(|_| Error::JSFailed)?;
                (controller, done, value)
            },
            Self::AsyncReturn => {
                return iterator::require_object(result.get()).map_err(|_| Error::JSFailed);
            },
        };
        if done {
            controller.close(cx);
        } else {
            rooted!(&in(cx) let chunk = chunk);
            controller.enqueue(cx, chunk.handle())?;
        }
        Ok(())
    }
}

#[derive(JSTraceable, MallocSizeOf)]
struct Fulfill {
    step: Step,
    #[conditional_malloc_size_of]
    result: Rc<Promise>,
}

impl Callback for Fulfill {
    fn callback(&self, cx: &mut CurrentRealm, value: HandleValue) {
        match self.step.finish(cx, value) {
            Ok(()) => self.result.resolve_native(cx, &()),
            Err(error) => self.result.reject_error(cx, error),
        }
    }
}

#[derive(JSTraceable, MallocSizeOf)]
struct Reject(#[conditional_malloc_size_of] Rc<Promise>);

impl Callback for Reject {
    fn callback(&self, cx: &mut CurrentRealm, reason: HandleValue) {
        self.0.reject(cx, reason);
    }
}
