/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use std::rc::Rc;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::{HandleObject, HandleValue};
use js::v8_glue::stream_buffers::{self, QueuingStrategy as Strategy};
use script_bindings::reflector::{Reflector, reflect_dom_object_with_proto_and_cx};

use crate::dom::bindings::callback::ExceptionHandling;
use crate::dom::bindings::codegen::Bindings::FunctionBinding::Function;
use crate::dom::bindings::codegen::Bindings::QueuingStrategyBinding::{
    CountQueuingStrategyMethods, QueuingStrategy, QueuingStrategyInit, QueuingStrategySize,
};
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::types::GlobalScope;
use crate::realms::enter_auto_realm;

#[dom_struct]
pub(crate) struct CountQueuingStrategy {
    reflector_: Reflector,
    high_water_mark: f64,
}

impl CountQueuingStrategy {
    pub(crate) fn new_inherited(init: f64) -> Self {
        Self {
            reflector_: Reflector::new(),
            high_water_mark: init,
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        init: f64,
    ) -> DomRoot<Self> {
        reflect_dom_object_with_proto_and_cx(Box::new(Self::new_inherited(init)), global, proto, cx)
    }
}

impl CountQueuingStrategyMethods<crate::DomTypeHolder> for CountQueuingStrategy {
    /// <https://streams.spec.whatwg.org/#cqs-constructor>
    fn Constructor(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        init: &QueuingStrategyInit,
    ) -> DomRoot<Self> {
        Self::new(cx, global, proto, init.highWaterMark)
    }

    /// <https://streams.spec.whatwg.org/#cqs-high-water-mark>
    fn HighWaterMark(&self) -> f64 {
        self.high_water_mark
    }

    /// <https://streams.spec.whatwg.org/#cqs-size>
    fn GetSize(&self, cx: &mut JSContext) -> Fallible<Rc<Function>> {
        let global = self.global();
        // Return this's relevant global object's count queuing strategy
        // size function.
        if let Some(fun) = global.get_count_queuing_strategy_size() {
            return Ok(fun);
        }

        let fun = size_function(cx, &global, Strategy::Count);
        global.set_count_queuing_strategy_size(fun.clone());
        Ok(fun)
    }
}

#[expect(unsafe_code)]
pub(super) fn size_function(cx: &mut JSContext, global: &GlobalScope, strategy: Strategy) -> Rc<Function> {
    let mut realm = enter_auto_realm(cx, global);
    let function = stream_buffers::size_function(strategy);
    // SAFETY: V8 created and rooted this callable in the strategy's realm.
    unsafe { Function::new(&mut realm.current_realm(), function) }
}

/// Extract the high water mark from a QueuingStrategy.
/// If the high water mark is not set, return the default value.
///
/// <https://streams.spec.whatwg.org/#validate-and-normalize-high-water-mark>
pub(crate) fn extract_high_water_mark(
    strategy: &QueuingStrategy,
    default_hwm: f64,
) -> Result<f64, Error> {
    if strategy.highWaterMark.is_none() {
        return Ok(default_hwm);
    }

    let high_water_mark = strategy.highWaterMark.unwrap();
    if high_water_mark.is_nan() || high_water_mark < 0.0 {
        return Err(Error::Range(
            c"High water mark must be a non-negative number.".to_owned(),
        ));
    }

    Ok(high_water_mark)
}

/// Controllers use `None` for a cleared algorithm, distinct from the default count.
#[derive(Clone, JSTraceable)]
pub(crate) enum SizeAlgorithm {
    Count,
    Callback(Rc<QueuingStrategySize>),
}

impl SizeAlgorithm {
    pub(crate) fn run(&self, cx: &mut JSContext, chunk: HandleValue) -> Fallible<f64> {
        match self {
            Self::Count => Ok(1.0),
            Self::Callback(callback) => callback.Call__(cx, chunk, ExceptionHandling::Rethrow),
        }
    }
}

/// <https://streams.spec.whatwg.org/#make-size-algorithm-from-size-function>
pub(crate) fn extract_size_algorithm(strategy: &QueuingStrategy) -> SizeAlgorithm {
    strategy
        .size
        .clone()
        .map_or(SizeAlgorithm::Count, SizeAlgorithm::Callback)
}
