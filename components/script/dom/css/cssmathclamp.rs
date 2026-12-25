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
use crate::dom::bindings::codegen::Bindings::CSSMathClampBinding::CSSMathClampMethods;
use crate::dom::bindings::codegen::Bindings::CSSMathValueBinding::CSSMathOperator;
use crate::dom::bindings::codegen::UnionTypes::DoubleOrCSSNumericValue as CSSNumberish;
use crate::dom::bindings::error::Fallible;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct CSSMathClamp {
    math: CSSMathValue,
    values: Dom<CSSNumericArray>,
    dimensions: Dimensions,
}

impl CSSMathClamp {
    pub(super) fn operands(&self) -> &[Dom<CSSNumericValue>] {
        self.values.operands()
    }

    pub(super) fn dimensions(&self) -> Dimensions {
        self.dimensions
    }
}

impl CSSMathClampMethods<crate::DomTypeHolder> for CSSMathClamp {
    /// <https://drafts.css-houdini.org/css-typed-om-1/#add-two-types>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        lower: CSSNumberish,
        value: CSSNumberish,
        upper: CSSNumberish,
    ) -> Fallible<DomRoot<Self>> {
        let (array, dimensions) =
            CSSNumericValue::arguments(cx, window, vec![lower, value, upper], Dimensions::add)?;
        let object = Self {
            math: CSSMathValue::new_inherited(CSSMathOperator::Clamp),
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

    fn Lower(&self) -> DomRoot<CSSNumericValue> {
        self.operands()[0].as_rooted()
    }

    fn Value(&self) -> DomRoot<CSSNumericValue> {
        self.operands()[1].as_rooted()
    }

    fn Upper(&self) -> DomRoot<CSSNumericValue> {
        self.operands()[2].as_rooted()
    }
}
