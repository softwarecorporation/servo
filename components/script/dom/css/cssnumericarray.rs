/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_cx};

use super::cssnumericvalue::CSSNumericValue;
use crate::dom::bindings::codegen::Bindings::CSSNumericArrayBinding::CSSNumericArrayMethods;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct CSSNumericArray {
    reflector: Reflector,
    values: Vec<Dom<CSSNumericValue>>,
}

impl CSSNumericArray {
    pub(super) fn new(
        cx: &mut JSContext,
        window: &Window,
        values: &[DomRoot<CSSNumericValue>],
    ) -> DomRoot<Self> {
        let array = Self {
            reflector: Reflector::new(),
            values: values.iter().map(|value| value.as_traced()).collect(),
        };
        reflect_dom_object_with_cx(Box::new(array), window, cx)
    }

    pub(super) fn operands(&self) -> &[Dom<CSSNumericValue>] {
        &self.values
    }
}

impl CSSNumericArrayMethods<crate::DomTypeHolder> for CSSNumericArray {
    fn Length(&self) -> u32 {
        self.values.len() as u32
    }

    fn IndexedGetter(&self, index: u32) -> Option<DomRoot<CSSNumericValue>> {
        self.values.get(index as usize).map(Dom::as_rooted)
    }
}
