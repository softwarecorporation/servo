/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::HashMap;

use cssparser::{Parser, ParserInput, Token};
use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::inheritance::Castable;

use super::cssmathclamp::CSSMathClamp;
use super::cssmathinvert::CSSMathInvert;
use super::cssmathmax::CSSMathMax;
use super::cssmathmin::CSSMathMin;
use super::cssmathnegate::CSSMathNegate;
use super::cssmathproduct::CSSMathProduct;
use super::cssmathsum::CSSMathSum;
use super::cssnumericarray::CSSNumericArray;
use super::cssstylevalue::CSSStyleValue;
use super::cssunitvalue::CSSUnitValue;
use super::numericalgebra::{Dimensions, Term};
use crate::dom::bindings::codegen::Bindings::CSSNumericValueBinding::{
    CSSNumericType, CSSNumericValueMethods,
};
use crate::dom::bindings::codegen::UnionTypes::DoubleOrCSSNumericValue as CSSNumberish;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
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

    pub(super) fn rectify(cx: &mut JSContext, window: &Window, arg: CSSNumberish) -> DomRoot<Self> {
        match arg {
            CSSNumberish::Double(number) => DomRoot::upcast(CSSUnitValue::from_valid_unit(
                cx, window, None, number, "number".into(),
            )),
            CSSNumberish::CSSNumericValue(value) => value,
        }
    }

    pub(super) fn arguments(
        cx: &mut JSContext,
        window: &Window,
        args: Vec<CSSNumberish>,
        combine: fn(Dimensions, Dimensions) -> Option<Dimensions>,
    ) -> Fallible<(DomRoot<CSSNumericArray>, Dimensions)> {
        let values: Vec<_> = args
            .into_iter()
            .map(|arg| Self::rectify(cx, window, arg))
            .collect();
        let (first, rest) = values.split_first().ok_or(Error::Syntax(None))?;
        let dimensions = rest
            .iter()
            .try_fold(first.dimensions(), |acc, value| {
                combine(acc, value.dimensions())
            })
            .ok_or_else(|| Error::Type(c"Incompatible CSS numeric types".to_owned()))?;
        Ok((CSSNumericArray::new(cx, window, &values), dimensions))
    }

    fn dimensions(&self) -> Dimensions {
        let mut operand = self;
        let mut inverse = false;
        let result = loop {
            if let Some(negate) = operand.downcast::<CSSMathNegate>() {
                operand = negate.operand();
            } else if let Some(invert) = operand.downcast::<CSSMathInvert>() {
                inverse = !inverse;
                operand = invert.operand();
            } else if let Some(sum) = operand.downcast::<CSSMathSum>() {
                break sum.dimensions();
            } else if let Some(product) = operand.downcast::<CSSMathProduct>() {
                break product.dimensions();
            } else if let Some(min) = operand.downcast::<CSSMathMin>() {
                break min.dimensions();
            } else if let Some(max) = operand.downcast::<CSSMathMax>() {
                break max.dimensions();
            } else if let Some(clamp) = operand.downcast::<CSSMathClamp>() {
                break clamp.dimensions();
            } else {
                break Dimensions::unit(
                    operand
                        .downcast::<CSSUnitValue>()
                        .and_then(CSSUnitValue::dimension),
                );
            }
        };
        if inverse { result.invert() } else { result }
    }

    fn comparison(&self) -> Option<(&'static str, &[Dom<Self>])> {
        if let Some(min) = self.downcast::<CSSMathMin>() {
            return Some(("min(", min.operands()));
        }
        if let Some(max) = self.downcast::<CSSMathMax>() {
            return Some(("max(", max.operands()));
        }
        self.downcast::<CSSMathClamp>()
            .map(|clamp| ("clamp(", clamp.operands()))
    }

    fn operands(&self) -> Option<&[Dom<Self>]> {
        if let Some(sum) = self.downcast::<CSSMathSum>() {
            return Some(sum.operands());
        }
        self.downcast::<CSSMathProduct>()
            .map(CSSMathProduct::operands)
            .or_else(|| self.comparison().map(|(_, args)| args))
    }

    fn evaluate(&self) -> Option<Term<'_>> {
        // Postorder preserves grouping. Cache only for this read: a shared
        // subexpression can occur exponentially often, and its leaves are live.
        let mut results = HashMap::<*const Self, Term<'_>>::new();
        let mut stack = vec![(self, false)];
        while let Some((value, visited)) = stack.pop() {
            let key = std::ptr::from_ref(value);
            if results.contains_key(&key) {
                continue;
            }
            let term = if let Some(unit) = value.downcast::<CSSUnitValue>() {
                Term::unit(unit)
            } else if let Some(operand) = value
                .downcast::<CSSMathNegate>()
                .map(CSSMathNegate::operand)
                .or_else(|| {
                    value
                        .downcast::<CSSMathInvert>()
                        .map(CSSMathInvert::operand)
                })
            {
                if !visited {
                    stack.push((value, true));
                    stack.push((operand, false));
                    continue;
                }
                let mut term = results.get(&std::ptr::from_ref(operand))?.clone();
                if value.is::<CSSMathInvert>() {
                    term.invert();
                } else {
                    term.negate();
                }
                term
            } else {
                let args = value.operands()?;
                if !visited {
                    stack.push((value, true));
                    stack.extend(args.iter().rev().map(|arg| (&**arg, false)));
                    continue;
                }
                let mut terms = args
                    .iter()
                    .map(|arg| results.get(&std::ptr::from_ref(&**arg)));
                let mut total = terms.next()??.clone();
                if value.is::<CSSMathClamp>() {
                    // max(lower, min(value, upper)) gives the lower bound priority.
                    let mut preferred = terms.next()??.clone();
                    preferred.combine_like(terms.next()??, f64::min)?;
                    total.combine_like(&preferred, f64::max)?;
                } else if value.is::<CSSMathProduct>() {
                    for term in terms {
                        total.multiply(term?)?;
                    }
                } else {
                    let op: fn(f64, f64) -> f64 = if value.is::<CSSMathMin>() {
                        f64::min
                    } else if value.is::<CSSMathMax>() {
                        f64::max
                    } else {
                        |a, b| a + b
                    };
                    for term in terms {
                        total.combine_like(term?, op)?;
                    }
                }
                total
            };
            results.insert(key, term);
        }
        results.remove(&std::ptr::from_ref(self))
    }

    pub(super) fn serialize(&self) -> DOMString {
        if let Some(unit) = self.downcast::<CSSUnitValue>() {
            return unit.serialize();
        }
        enum Part<'a> {
            Value(&'a CSSNumericValue, bool),
            Text(&'static str),
        }
        let mut text = String::new();
        let mut stack = vec![Part::Value(self, true)];
        while let Some(part) = stack.pop() {
            // Reusing the same sum twice at each level doubles its CSS text.
            if text.len() > 16 * 1024 * 1024 {
                return DOMString::new();
            }
            let (value, grouped) = match part {
                Part::Text(s) => {
                    text.push_str(s);
                    continue;
                },
                Part::Value(value, grouped) => (value, grouped),
            };
            if let Some(unit) = value.downcast::<CSSUnitValue>() {
                text.push_str(unit.serialize().str().as_ref());
                continue;
            }
            if let Some((prefix, args)) = value.comparison() {
                text.push_str(prefix);
                stack.push(Part::Text(")"));
                for (index, arg) in args.iter().enumerate().rev() {
                    stack.push(Part::Value(arg, false));
                    if index > 0 {
                        stack.push(Part::Text(", "));
                    }
                }
                continue;
            }
            if std::ptr::eq(self, value) {
                text.push_str("calc");
            }
            if grouped {
                text.push('(');
                stack.push(Part::Text(")"));
            }
            if let Some(negate) = value.downcast::<CSSMathNegate>() {
                text.push('-');
                stack.push(Part::Value(negate.operand(), true));
            } else if let Some(invert) = value.downcast::<CSSMathInvert>() {
                text.push_str("1 / ");
                stack.push(Part::Value(invert.operand(), true));
            } else if let Some(args) = value.operands() {
                let product = value.is::<CSSMathProduct>();
                for (index, arg) in args.iter().enumerate().rev() {
                    if index > 0
                        && product
                        && let Some(invert) = arg.downcast::<CSSMathInvert>()
                    {
                        stack.push(Part::Value(invert.operand(), true));
                        stack.push(Part::Text(" / "));
                    } else if index > 0
                        && !product
                        && let Some(negate) = arg.downcast::<CSSMathNegate>()
                    {
                        stack.push(Part::Value(negate.operand(), true));
                        stack.push(Part::Text(" - "));
                    } else {
                        stack.push(Part::Value(arg, true));
                        if index > 0 {
                            stack.push(Part::Text(if product { " * " } else { " + " }));
                        }
                    }
                }
            }
        }
        DOMString::from(text)
    }

    pub(crate) fn milliseconds(&self) -> Fallible<Finite<f64>> {
        let number = if let Some(unit) = self.downcast::<CSSUnitValue>() {
            unit.milliseconds()
        } else {
            self.evaluate()
                .and_then(|term| term.convert("ms").or_else(|| term.convert("number")))
        };
        number.ok_or_else(|| Error::Type(c"Expected a number or time in ms or s".to_owned()))
    }
}

impl CSSNumericValueMethods<crate::DomTypeHolder> for CSSNumericValue {
    /// <https://drafts.css-houdini.org/css-typed-om-1/#dom-cssnumericvalue-type>
    fn Type(&self) -> CSSNumericType {
        self.dimensions().dictionary()
    }

    /// <https://drafts.css-houdini.org/css-typed-om-1/#dom-cssnumericvalue-to>
    fn To(&self, cx: &mut JSContext, unit: USVString) -> Fallible<DomRoot<CSSUnitValue>> {
        let target = CSSUnitValue::parse_unit(&unit.0).ok_or(Error::Syntax(None))?;
        let number = if let Some(value) = self.downcast::<CSSUnitValue>() {
            value.convert(&target)
        } else {
            self.evaluate().and_then(|term| term.convert(&target))
        }
        .ok_or_else(|| Error::Type(c"Incompatible CSS units".to_owned()))?;
        Ok(CSSUnitValue::from_valid_unit(
            cx,
            self.global().as_window(),
            None,
            number,
            target,
        ))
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
