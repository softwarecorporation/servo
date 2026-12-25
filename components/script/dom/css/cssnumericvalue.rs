/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use cssparser::{Parser, ParserInput, Token};
use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::inheritance::Castable;

use super::cssstylevalue::CSSStyleValue;
use super::cssunitvalue::CSSUnitValue;
use crate::dom::bindings::codegen::Bindings::CSSNumericValueBinding::{
    CSSNumericType, CSSNumericValueMethods,
};
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::USVString;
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

    pub(crate) fn milliseconds(&self) -> Fallible<Finite<f64>> {
        self.downcast::<CSSUnitValue>()
            .and_then(CSSUnitValue::milliseconds)
            .ok_or_else(|| Error::Type(c"Expected a number or time in ms or s".to_owned()))
    }
}

impl CSSNumericValueMethods<crate::DomTypeHolder> for CSSNumericValue {
    /// <https://drafts.css-houdini.org/css-typed-om-1/#dom-cssnumericvalue-type>
    fn Type(&self) -> CSSNumericType {
        self.downcast::<CSSUnitValue>().unwrap().numeric_type()
    }

    /// <https://drafts.css-houdini.org/css-typed-om-1/#dom-cssnumericvalue-to>
    fn To(&self, cx: &mut JSContext, unit: USVString) -> Fallible<DomRoot<CSSUnitValue>> {
        let value = self.downcast::<CSSUnitValue>().unwrap();
        let target = CSSUnitValue::parse_unit(&unit.0).ok_or(Error::Syntax(None))?;
        let number = value.convert(&target)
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
