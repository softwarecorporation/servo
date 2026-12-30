/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::VecDeque;
use std::rc::Rc;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::jsapi::Heap;
use js::jsval::{JSVal, UndefinedValue};
use js::realm::CurrentRealm;
use js::rust::HandleValue;
use js::v8_glue::iterator;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_cx};

use super::readablestream::ReadableStream;
use super::readablestreamdefaultreader::{ReadRequest, ReadableStreamDefaultReader};
use super::readablestreamgenericreader::ReadableStreamGenericReader;
use crate::dom::bindings::codegen::Bindings::ReadableStreamBinding::ReadableStreamAsyncIteratorMethods;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::promise::Promise;
use crate::dom::promisenativehandler::{Callback, PromiseNativeHandler};
use crate::realms::enter_auto_realm;

#[derive(JSTraceable, MallocSizeOf)]
struct Request {
    #[conditional_malloc_size_of]
    result: Rc<Promise>,
    // None is next(); return() without an argument stores Some(undefined).
    #[ignore_malloc_size_of = "JS value"]
    return_value: Option<Box<Heap<JSVal>>>,
}

/// <https://streams.spec.whatwg.org/#rs-asynciterator>
#[dom_struct]
pub(crate) struct ReadableStreamAsyncIterator {
    reflector_: Reflector,
    reader: Dom<ReadableStreamDefaultReader>,
    prevent_cancel: bool,
    requests: DomRefCell<VecDeque<Request>>,
}

impl ReadableStreamAsyncIterator {
    pub(crate) fn new(
        cx: &mut JSContext,
        stream: &ReadableStream,
        prevent_cancel: bool,
    ) -> Fallible<DomRoot<Self>> {
        let reader = stream.acquire_default_reader(cx)?;
        Ok(reflect_dom_object_with_cx(
            Box::new(Self {
                reflector_: Reflector::new(),
                reader: Dom::from_ref(&reader),
                prevent_cancel,
                requests: DomRefCell::new(VecDeque::new()),
            }),
            &*stream.global(),
            cx,
        ))
    }

    fn enqueue(&self, cx: &mut JSContext, return_value: Option<JSVal>) -> Rc<Promise> {
        let result = Promise::new(cx, &self.global());
        self.requests.borrow_mut().push_back(Request {
            result: result.clone(),
            return_value: return_value.map(Heap::boxed),
        });
        // Keep the active request at the front even when pull or cancel re-enters JS.
        if self.requests.borrow().len() == 1 {
            self.start(cx);
        }
        result
    }

    fn start(&self, cx: &mut JSContext) {
        let global = self.global();
        let return_value = self.requests.borrow()[0]
            .return_value
            .as_ref()
            .map(|v| v.get());
        let operation = if self.reader.get_stream().is_none() {
            // A released reader is the iterator's finished state.
            Promise::new_resolved(cx, &global, ())
        } else if let Some(value) = return_value {
            rooted!(&in(cx) let reason = value);
            let cancel = if self.prevent_cancel {
                Promise::new_resolved(cx, &global, ())
            } else {
                self.reader
                    .reader_generic_cancel(cx, &global, reason.handle())
            };
            // Release before awaiting cancellation, even if cancellation will reject.
            self.release(cx);
            cancel
        } else {
            let read = Promise::new(cx, &global);
            // The private null-prototype record keeps thenables out of the read path.
            self.reader.read(cx, &ReadRequest::Iterator {
                promise: read.clone(),
                reader: self.reader.clone(),
            });
            read
        };
        let handler = PromiseNativeHandler::new(
            cx,
            &global,
            Some(Box::new(Settled {
                iterator: Dom::from_ref(self),
                rejected: false,
            })),
            Some(Box::new(Settled {
                iterator: Dom::from_ref(self),
                rejected: true,
            })),
        );
        let mut realm = enter_auto_realm(cx, &*global);
        operation.append_native_handler(&mut realm.current_realm(), &handler);
    }

    fn release(&self, cx: &mut JSContext) {
        self.reader
            .release(cx)
            .expect("Iterator owns the default reader");
    }
}

#[derive(JSTraceable, MallocSizeOf)]
struct Settled {
    iterator: Dom<ReadableStreamAsyncIterator>,
    rejected: bool,
}

impl Callback for Settled {
    fn callback(&self, cx: &mut CurrentRealm, value: HandleValue) {
        let it = &self.iterator;
        let result = it.requests.borrow()[0].result.clone();
        if self.rejected {
            result.reject(cx, value);
        } else if it.reader.get_stream().is_none() {
            let value = it.requests.borrow()[0]
                .return_value
                .as_ref()
                .map_or_else(UndefinedValue, |v| v.get());
            result.resolve_native(cx, &iterator::result(value, true));
        } else {
            match iterator::unpack(value.get(), false) {
                Ok((done, chunk)) => {
                    result.resolve_native(cx, &iterator::result(chunk, done));
                },
                Err(()) => {
                    it.release(cx);
                    result.reject_error(cx, Error::JSFailed);
                },
            }
        }
        it.requests.borrow_mut().pop_front();
        if !it.requests.borrow().is_empty() {
            // Run the next operation as a reaction, after any pending pull steps.
            let handler = PromiseNativeHandler::new(
                cx,
                &it.global(),
                Some(Box::new(Advance(it.clone()))),
                Some(Box::new(Advance(it.clone()))),
            );
            result.append_native_handler(cx, &handler);
        }
    }
}

#[derive(JSTraceable, MallocSizeOf)]
struct Advance(Dom<ReadableStreamAsyncIterator>);

impl Callback for Advance {
    fn callback(&self, cx: &mut CurrentRealm, _: HandleValue) {
        self.0.start(cx);
    }
}

impl ReadableStreamAsyncIteratorMethods<crate::DomTypeHolder> for ReadableStreamAsyncIterator {
    fn Next(&self, cx: &mut JSContext) -> Fallible<Rc<Promise>> {
        Ok(self.enqueue(cx, None))
    }

    fn Return(&self, cx: &mut JSContext, value: HandleValue) -> Fallible<Rc<Promise>> {
        Ok(self.enqueue(cx, Some(value.get())))
    }
}
