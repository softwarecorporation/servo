/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::reflector::reflect_dom_object_with_proto_and_cx;

use super::cssmathvalue::CSSMathValue;
use super::cssnumericarray::CSSNumericArray;
use super::cssnumericvalue::CSSNumericValue;
use super::numericalgebra::Dimensions;
use crate::dom::bindings::codegen::Bindings::CSSMathSumBinding::CSSMathSumMethods;
use crate::dom::bindings::codegen::Bindings::CSSMathValueBinding::CSSMathOperator;
use crate::dom::bindings::codegen::UnionTypes::DoubleOrCSSNumericValue as CSSNumberish;
use crate::dom::bindings::error::Fallible;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct CSSMathSum {
    math: CSSMathValue,
    values: Dom<CSSNumericArray>,
    dimensions: Dimensions,
}

impl CSSMathSum {
    pub(super) fn operands(&self) -> &[Dom<CSSNumericValue>] {
        self.values.operands()
    }

    pub(super) fn dimensions(&self) -> Dimensions {
        self.dimensions
    }
}

impl CSSMathSumMethods<crate::DomTypeHolder> for CSSMathSum {
    /// <https://drafts.css-houdini.org/css-typed-om-1/#add-two-types>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        args: Vec<CSSNumberish>,
    ) -> Fallible<DomRoot<Self>> {
        let (array, dimensions) = CSSNumericValue::arguments(cx, window, args, Dimensions::add)?;
        let object = Self {
            math: CSSMathValue::new_inherited(CSSMathOperator::Sum),
            values: array.as_traced(),
            dimensions,
        };
        Ok(reflect_dom_object_with_proto_and_cx(
            Box::new(object),
            window,
            proto,
            cx,
        ))
    }

    fn Values(&self) -> DomRoot<CSSNumericArray> {
        self.values.as_rooted()
    }
}
