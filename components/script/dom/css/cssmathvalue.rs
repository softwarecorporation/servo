/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;

use super::cssnumericvalue::CSSNumericValue;
use crate::dom::bindings::codegen::Bindings::CSSMathValueBinding::{
    CSSMathOperator, CSSMathValueMethods,
};

#[dom_struct]
pub(crate) struct CSSMathValue {
    numeric: CSSNumericValue,
    operator: CSSMathOperator,
}

impl CSSMathValue {
    pub(super) fn new_inherited(operator: CSSMathOperator) -> Self {
        Self {
            numeric: CSSNumericValue::new_inherited(),
            operator,
        }
    }
}

impl CSSMathValueMethods<crate::DomTypeHolder> for CSSMathValue {
    fn Operator(&self) -> CSSMathOperator {
        self.operator
    }
}
