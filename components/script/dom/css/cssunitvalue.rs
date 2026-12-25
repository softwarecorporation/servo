/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::reflector::reflect_dom_object_with_proto_and_cx;
use style::typed_om::numeric_values::NoCalcNumeric;
use style::values::specified::NoCalcResolution;

use super::cssnumericvalue::CSSNumericValue;
use crate::dom::bindings::codegen::Bindings::CSSUnitValueBinding::CSSUnitValueMethods;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::{DOMString, USVString};
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct CSSUnitValue {
    numeric: CSSNumericValue,
    value: Cell<Finite<f64>>,
    unit: String,
}

impl CSSUnitValue {
    pub(super) fn new(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        value: Finite<f64>,
        unit: &str,
    ) -> Fallible<DomRoot<Self>> {
        // Stylo's NoCalcNumeric does not include resolution, frequency or flex.
        // These are valid CSS units even though they cannot be animation times.
        let unit = unit.to_ascii_lowercase();
        if !matches!(unit.as_str(), "hz" | "khz" | "fr")
            && NoCalcNumeric::parse_unit_value(0., &unit).is_err()
            && NoCalcResolution::parse_dimension(0., &unit).is_err()
        {
            return Err(Error::Type(c"Invalid CSS unit".to_owned()));
        }
        let object = Self {
            numeric: CSSNumericValue::new_inherited(),
            value: Cell::new(value),
            unit,
        };
        Ok(reflect_dom_object_with_proto_and_cx(
            Box::new(object),
            window,
            proto,
            cx,
        ))
    }

    pub(super) fn milliseconds(&self) -> Option<Finite<f64>> {
        match self.unit.as_str() {
            "number" | "ms" => Some(self.value.get()),
            "s" => Finite::new(*self.value.get() * 1000.),
            _ => None,
        }
    }

    pub(super) fn serialize(&self) -> DOMString {
        let suffix = match self.unit.as_str() {
            "number" => "",
            "percent" => "%",
            unit => unit,
        };
        DOMString::from(format!("{}{suffix}", *self.value.get()))
    }
}

impl CSSUnitValueMethods<crate::DomTypeHolder> for CSSUnitValue {
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        value: Finite<f64>,
        unit: USVString,
    ) -> Fallible<DomRoot<Self>> {
        Self::new(cx, window, proto, value, &unit.0)
    }

    fn Value(&self) -> Finite<f64> {
        self.value.get()
    }

    fn SetValue(&self, value: Finite<f64>) {
        self.value.set(value);
    }

    fn Unit(&self) -> USVString {
        USVString(self.unit.clone())
    }
}
