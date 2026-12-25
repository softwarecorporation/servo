/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use cssparser::{Parser, ParserInput, Token};
use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::inheritance::Castable;

use super::cssmathnegate::CSSMathNegate;
use super::cssstylevalue::CSSStyleValue;
use super::cssunitvalue::CSSUnitValue;
use crate::dom::bindings::codegen::Bindings::CSSNumericValueBinding::{
    CSSNumericType, CSSNumericValueMethods,
};
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::{DOMString, USVString};
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct CSSNumericValue {
    style_value: CSSStyleValue,
}

impl CSSNumericValue {
    pub(super) fn new_inherited() -> Self {
        Self {
            style_value: CSSStyleValue::new_inherited(String::new()),
        }
    }

    // Walk live operands without recursing on script-controlled nesting depth.
    fn unit_and_negations(&self) -> Option<(&CSSUnitValue, usize)> {
        let mut operand = self;
        let mut depth = 0;
        while let Some(negate) = operand.downcast::<CSSMathNegate>() {
            operand = negate.operand();
            depth += 1;
        }
        Some((operand.downcast::<CSSUnitValue>()?, depth))
    }

    fn evaluate(
        &self,
        convert: impl FnOnce(&CSSUnitValue) -> Option<Finite<f64>>,
    ) -> Option<Finite<f64>> {
        let (unit, depth) = self.unit_and_negations()?;
        let number = convert(unit)?;
        if depth % 2 == 0 {
            Some(number)
        } else {
            Finite::new(-*number)
        }
    }

    pub(super) fn serialize(&self) -> DOMString {
        let Some((unit, depth)) = self.unit_and_negations() else {
            return DOMString::new();
        };
        if depth == 0 {
            return unit.serialize();
        }
        DOMString::from(format!(
            "calc{}{}{}",
            "(-".repeat(depth),
            unit.serialize(),
            ")".repeat(depth)
        ))
    }

    pub(crate) fn milliseconds(&self) -> Fallible<Finite<f64>> {
        self.evaluate(CSSUnitValue::milliseconds)
            .ok_or_else(|| Error::Type(c"Expected a number or time in ms or s".to_owned()))
    }
}

impl CSSNumericValueMethods<crate::DomTypeHolder> for CSSNumericValue {
    /// <https://drafts.css-houdini.org/css-typed-om-1/#dom-cssnumericvalue-type>
    fn Type(&self) -> CSSNumericType {
        self.unit_and_negations()
            .map_or_else(CSSNumericType::empty, |(unit, _)| unit.numeric_type())
    }

    /// <https://drafts.css-houdini.org/css-typed-om-1/#dom-cssnumericvalue-to>
    fn To(&self, cx: &mut JSContext, unit: USVString) -> Fallible<DomRoot<CSSUnitValue>> {
        let target = CSSUnitValue::parse_unit(&unit.0).ok_or(Error::Syntax(None))?;
        let number = self.evaluate(|value| value.convert(&target))
            .ok_or_else(|| Error::Type(c"Incompatible CSS units".to_owned()))?;
        Ok(CSSUnitValue::from_valid_unit(cx, self.global().as_window(), None, number, target))
    }

    // Simple numeric values only. Math functions require CSSMathValue objects.
    fn Parse(cx: &mut JSContext, window: &Window, text: USVString) -> Fallible<DomRoot<Self>> {
        let mut input = ParserInput::new(&text.0);
        let mut parser = Parser::new(&mut input);
        parser.skip_whitespace();
        let start = parser.position();
        let token = parser.next().map_err(|_| Error::Syntax(None))?.clone();
        let raw = parser.slice_from(start);
        parser.expect_exhausted().map_err(|_| Error::Syntax(None))?;
        // Keep the original double precision instead of rounding through CSSFloat.
        let (number, unit) = match &token {
            Token::Number { .. } => (raw, "number"),
            Token::Percentage { .. } => (&raw[..raw.len() - 1], "percent"),
            Token::Dimension { unit, .. }
                if !unit.eq_ignore_ascii_case("number")
                    && !unit.eq_ignore_ascii_case("percent") =>
            {
                let suffix = raw.find('\\').unwrap_or(raw.len());
                let end = raw[..suffix]
                    .trim_end_matches(|c: char| c.is_ascii_alphabetic())
                    .len();
                (&raw[..end], &**unit)
            }
            _ => return Err(Error::Syntax(None)),
        };
        let value = number
            .parse()
            .ok()
            .and_then(Finite::new)
            .ok_or(Error::Syntax(None))?;
        CSSUnitValue::new(cx, window, None, value, unit)
            .map(DomRoot::upcast)
            .map_err(|_| Error::Syntax(None))
    }
}
