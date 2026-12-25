/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::reflector::reflect_dom_object_with_proto_and_cx;

use super::cssmathvalue::CSSMathValue;
use super::cssnumericvalue::CSSNumericValue;
use crate::dom::bindings::codegen::Bindings::CSSMathNegateBinding::CSSMathNegateMethods;
use crate::dom::bindings::codegen::Bindings::CSSMathValueBinding::CSSMathOperator;
use crate::dom::bindings::codegen::UnionTypes::DoubleOrCSSNumericValue as CSSNumberish;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct CSSMathNegate {
    math: CSSMathValue,
    value: Dom<CSSNumericValue>,
}

impl CSSMathNegate {
    pub(super) fn operand(&self) -> &CSSNumericValue {
        &self.value
    }
}

impl CSSMathNegateMethods<crate::DomTypeHolder> for CSSMathNegate {
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        arg: CSSNumberish,
    ) -> DomRoot<Self> {
        let value = CSSNumericValue::rectify(cx, window, arg);
        let object = Self {
            math: CSSMathValue::new_inherited(CSSMathOperator::Negate),
            value: Dom::from_ref(&value),
        };
        reflect_dom_object_with_proto_and_cx(Box::new(object), window, proto, cx)
    }

    fn Value(&self) -> DomRoot<CSSNumericValue> {
        DomRoot::from_ref(&self.value)
    }
}
