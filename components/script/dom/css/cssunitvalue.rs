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
use crate::dom::bindings::codegen::Bindings::CSSNumericValueBinding::CSSNumericBaseType;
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
        let unit = Self::parse_unit(unit).ok_or_else(|| Error::Type(c"Invalid CSS unit".to_owned()))?;
        Ok(Self::from_valid_unit(cx, window, proto, value, unit))
    }

    pub(super) fn from_valid_unit(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        value: Finite<f64>,
        unit: String,
    ) -> DomRoot<Self> {
        let object = Self {
            numeric: CSSNumericValue::new_inherited(),
            value: Cell::new(value),
            unit,
        };
        reflect_dom_object_with_proto_and_cx(Box::new(object), window, proto, cx)
    }

    pub(super) fn parse_unit(unit: &str) -> Option<String> {
        let unit = unit.to_ascii_lowercase();
        (matches!(unit.as_str(), "hz" | "khz" | "fr" | "cqw" | "cqh" | "cqi" | "cqb" | "cqmin" | "cqmax")
            || NoCalcNumeric::parse_unit_value(0., &unit).is_ok()
            || NoCalcResolution::parse_dimension(0., &unit).is_ok()).then_some(unit)
    }

    /// <https://drafts.css-houdini.org/css-typed-om-1/#create-a-type>
    pub(super) fn dimension(&self) -> Option<CSSNumericBaseType> {
        Some(match self.unit.as_str() {
            "number" => return None,
            "percent" => CSSNumericBaseType::Percent,
            "deg" | "grad" | "rad" | "turn" => CSSNumericBaseType::Angle,
            "ms" | "s" => CSSNumericBaseType::Time,
            "hz" | "khz" => CSSNumericBaseType::Frequency,
            "dpi" | "dpcm" | "dppx" | "x" => CSSNumericBaseType::Resolution,
            "fr" => CSSNumericBaseType::Flex,
            // All remaining validated units are lengths, even when conversion
            // to px would require a font, viewport or container.
            _ => CSSNumericBaseType::Length,
        })
    }

    pub(super) fn canonical(unit: &str) -> (&str, f64) {
        // Keep WebIDL doubles throughout. Relative lengths require layout context
        // and can only convert to themselves, even when their value is zero.
        match unit {
            "in" => ("px", 96.),
            "cm" => ("px", 96. / 2.54),
            "mm" => ("px", 96. / 25.4),
            "q" => ("px", 96. / 101.6),
            "pt" => ("px", 96. / 72.),
            "pc" => ("px", 16.),
            "turn" => ("deg", 360.),
            "grad" => ("deg", 0.9),
            "rad" => ("deg", 180. / std::f64::consts::PI),
            "s" => ("ms", 1000.),
            "khz" => ("hz", 1000.),
            "x" => ("dppx", 1.),
            "dpi" => ("dppx", 1. / 96.),
            "dpcm" => ("dppx", 2.54 / 96.),
            _ => (unit, 1.),
        }
    }

    pub(super) fn unit(&self) -> &str {
        &self.unit
    }

    pub(super) fn canonical_value(&self) -> (&str, f64) {
        let (unit, scale) = Self::canonical(&self.unit);
        (unit, *self.value.get() * scale)
    }

    pub(super) fn convert(&self, target: &str) -> Option<Finite<f64>> {
        let (from, a) = Self::canonical(&self.unit);
        let (to, b) = Self::canonical(target);
        if from != to {
            return None;
        }
        Finite::new(*self.value.get() * (a / b))
    }

    pub(super) fn milliseconds(&self) -> Option<Finite<f64>> {
        if self.unit == "number" { Some(self.value.get()) } else { self.convert("ms") }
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
