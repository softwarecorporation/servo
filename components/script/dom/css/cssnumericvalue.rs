/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::{HashMap, HashSet};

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
use super::cssmathvalue::CSSMathValue;
use super::cssnumericarray::CSSNumericArray;
use super::cssstylevalue::CSSStyleValue;
use super::cssunitvalue::CSSUnitValue;
use super::numericalgebra::{Dimensions, SumValue};
use crate::dom::bindings::codegen::Bindings::CSSMathInvertBinding::CSSMathInvertMethods;
use crate::dom::bindings::codegen::Bindings::CSSMathMaxBinding::CSSMathMaxMethods;
use crate::dom::bindings::codegen::Bindings::CSSMathMinBinding::CSSMathMinMethods;
use crate::dom::bindings::codegen::Bindings::CSSMathNegateBinding::CSSMathNegateMethods;
use crate::dom::bindings::codegen::Bindings::CSSMathProductBinding::CSSMathProductMethods;
use crate::dom::bindings::codegen::Bindings::CSSMathSumBinding::CSSMathSumMethods;
use crate::dom::bindings::codegen::Bindings::CSSMathValueBinding::CSSMathValueMethods;
use crate::dom::bindings::codegen::Bindings::CSSNumericValueBinding::{
    CSSNumericType, CSSNumericValueMethods,
};
use crate::dom::bindings::codegen::Bindings::CSSUnitValueBinding::CSSUnitValueMethods;
use crate::dom::bindings::codegen::UnionTypes::DoubleOrCSSNumericValue as CSSNumberish;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::{DOMString, USVString};
use crate::dom::window::Window;

#[derive(Clone, Copy)]
enum Arithmetic {
    Add,
    Sub,
    Mul,
    Div,
    Min,
    Max,
}

impl Arithmetic {
    // Subtraction and division transform only the arguments, never the receiver.
    fn argument(
        self,
        cx: &mut JSContext,
        window: &Window,
        arg: CSSNumberish,
    ) -> Fallible<DomRoot<CSSNumericValue>> {
        let value = CSSNumericValue::rectify(cx, window, arg);
        match self {
            Self::Sub => {
                if let Some(negate) = value.downcast::<CSSMathNegate>() {
                    return Ok(negate.Value());
                }
                if let Some(unit) = value.downcast::<CSSUnitValue>() {
                    return Ok(DomRoot::upcast(CSSUnitValue::from_valid_unit(
                        cx,
                        window,
                        None,
                        Finite::wrap(-*unit.Value()),
                        unit.Unit().0,
                    )));
                }
                Ok(DomRoot::upcast(CSSMathNegate::Constructor(
                    cx,
                    window,
                    None,
                    CSSNumberish::CSSNumericValue(value),
                )))
            }
            Self::Div => {
                if let Some(invert) = value.downcast::<CSSMathInvert>() {
                    return Ok(invert.Value());
                }
                if let Some(unit) = value.downcast::<CSSUnitValue>()
                    && unit.unit() == "number"
                {
                    let reciprocal = Finite::new(unit.Value().recip()).ok_or_else(|| {
                        Error::Range(c"CSS divisor has no finite reciprocal".to_owned())
                    })?;
                    return Ok(DomRoot::upcast(CSSUnitValue::from_valid_unit(
                        cx,
                        window,
                        None,
                        reciprocal,
                        "number".into(),
                    )));
                }
                Ok(DomRoot::upcast(CSSMathInvert::Constructor(
                    cx,
                    window,
                    None,
                    CSSNumberish::CSSNumericValue(value),
                )))
            }
            _ => Ok(value),
        }
    }

    // Only identical units simplify, except for multiplication by numbers.
    // Fold in input order, including the receiver, for WebIDL double rounding.
    fn simplify(self, values: &[DomRoot<CSSNumericValue>]) -> Option<(f64, String)> {
        let (first, rest) = values.split_first()?;
        let first = first.downcast::<CSSUnitValue>()?;
        let mut unit = first.unit();
        let mut result = *first.Value();
        for value in rest {
            let next = value.downcast::<CSSUnitValue>()?;
            let next_unit = next.unit();
            let number = *next.Value();
            match self {
                Self::Mul | Self::Div => {
                    if unit == "number" {
                        unit = next_unit;
                    } else if next_unit != "number" {
                        return None;
                    }
                    result *= number;
                }
                _ if unit != next_unit => return None,
                Self::Add | Self::Sub => result += number,
                Self::Min => result = result.min(number),
                Self::Max => result = result.max(number),
            }
        }
        Some((result, unit.to_owned()))
    }
}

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

    fn arithmetic(
        &self,
        cx: &mut JSContext,
        op: Arithmetic,
        args: Vec<CSSNumberish>,
    ) -> Fallible<DomRoot<Self>> {
        let global = self.global();
        let window = global.as_window();
        // Flatten only a receiver of the matching class. Nested arguments keep
        // their grouping and the constructors validate their combined type.
        let prefix = match op {
            Arithmetic::Add | Arithmetic::Sub => {
                self.downcast::<CSSMathSum>().map(CSSMathSum::operands)
            }
            Arithmetic::Mul | Arithmetic::Div => self
                .downcast::<CSSMathProduct>()
                .map(CSSMathProduct::operands),
            Arithmetic::Min => self.downcast::<CSSMathMin>().map(CSSMathMin::operands),
            Arithmetic::Max => self.downcast::<CSSMathMax>().map(CSSMathMax::operands),
        };
        let mut values = Vec::with_capacity(prefix.map_or(1, |items| items.len()) + args.len());
        if let Some(items) = prefix {
            values.extend(items.iter().map(Dom::as_rooted));
        } else {
            values.push(DomRoot::from_ref(self));
        }
        for arg in args {
            values.push(op.argument(cx, window, arg)?);
        }
        if let Some((number, unit)) = op.simplify(&values) {
            let number = Finite::new(number)
                .ok_or_else(|| Error::Range(c"Non-finite CSS arithmetic result".to_owned()))?;
            return Ok(DomRoot::upcast(CSSUnitValue::from_valid_unit(
                cx, window, None, number, unit,
            )));
        }
        let args = values
            .into_iter()
            .map(CSSNumberish::CSSNumericValue)
            .collect();
        match op {
            Arithmetic::Add | Arithmetic::Sub => {
                CSSMathSum::Constructor(cx, window, None, args).map(DomRoot::upcast)
            }
            Arithmetic::Mul | Arithmetic::Div => {
                CSSMathProduct::Constructor(cx, window, None, args).map(DomRoot::upcast)
            }
            Arithmetic::Min => CSSMathMin::Constructor(cx, window, None, args).map(DomRoot::upcast),
            Arithmetic::Max => CSSMathMax::Constructor(cx, window, None, args).map(DomRoot::upcast),
        }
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

    fn unary_operand(&self) -> Option<&Self> {
        self.downcast::<CSSMathNegate>()
            .map(CSSMathNegate::operand)
            .or_else(|| self.downcast::<CSSMathInvert>().map(CSSMathInvert::operand))
    }

    fn evaluate(&self, term_limit: usize) -> Option<SumValue<'_>> {
        // Postorder preserves grouping. Cache only for this read: a shared
        // subexpression can occur exponentially often, and its leaves are live.
        let mut results = HashMap::<*const Self, SumValue<'_>>::new();
        let mut stack = vec![(self, false)];
        while let Some((value, visited)) = stack.pop() {
            let key = std::ptr::from_ref(value);
            if results.contains_key(&key) {
                continue;
            }
            let term = if let Some(unit) = value.downcast::<CSSUnitValue>() {
                SumValue::unit(unit)
            } else if let Some(operand) = value.unary_operand() {
                if !visited {
                    stack.push((value, true));
                    stack.push((operand, false));
                    continue;
                }
                let mut term = results.get(&std::ptr::from_ref(operand))?.clone();
                if value.is::<CSSMathInvert>() {
                    term.invert()?;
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
                } else if value.is::<CSSMathSum>() {
                    for term in terms {
                        total.add(term?, term_limit)?;
                    }
                } else {
                    // Even a one-argument min/max requires a single term.
                    if !total.is_single() {
                        return None;
                    }
                    let op: fn(f64, f64) -> f64 = if value.is::<CSSMathMin>() {
                        f64::min
                    } else {
                        f64::max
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
            self.evaluate(1)
                .and_then(|term| term.convert("ms").or_else(|| term.convert("number")))
        };
        number.ok_or_else(|| Error::Type(c"Expected a number or time in ms or s".to_owned()))
    }
}

impl CSSNumericValueMethods<crate::DomTypeHolder> for CSSNumericValue {
    fn Add(&self, cx: &mut JSContext, values: Vec<CSSNumberish>) -> Fallible<DomRoot<Self>> {
        self.arithmetic(cx, Arithmetic::Add, values)
    }

    fn Sub(&self, cx: &mut JSContext, values: Vec<CSSNumberish>) -> Fallible<DomRoot<Self>> {
        self.arithmetic(cx, Arithmetic::Sub, values)
    }

    fn Mul(&self, cx: &mut JSContext, values: Vec<CSSNumberish>) -> Fallible<DomRoot<Self>> {
        self.arithmetic(cx, Arithmetic::Mul, values)
    }

    fn Div(&self, cx: &mut JSContext, values: Vec<CSSNumberish>) -> Fallible<DomRoot<Self>> {
        self.arithmetic(cx, Arithmetic::Div, values)
    }

    fn Min(&self, cx: &mut JSContext, values: Vec<CSSNumberish>) -> Fallible<DomRoot<Self>> {
        self.arithmetic(cx, Arithmetic::Min, values)
    }

    fn Max(&self, cx: &mut JSContext, values: Vec<CSSNumberish>) -> Fallible<DomRoot<Self>> {
        self.arithmetic(cx, Arithmetic::Max, values)
    }

    /// <https://drafts.css-houdini.org/css-typed-om-1/#dom-cssnumericvalue-equals>
    fn Equals(&self, values: Vec<CSSNumberish>) -> bool {
        // Compare structure, not evaluated results. A shared operand may be
        // paired with different nodes, so remember pairs, not individual nodes.
        let mut seen = HashSet::new();
        let mut pending = Vec::new();
        for value in &values {
            match value {
                CSSNumberish::Double(number) => {
                    let Some(unit) = self.downcast::<CSSUnitValue>() else {
                        return false;
                    };
                    if unit.unit() != "number" || unit.Value() != *number {
                        return false;
                    }
                }
                CSSNumberish::CSSNumericValue(other) => pending.push((self, &**other)),
            }
        }
        while let Some((left, right)) = pending.pop() {
            if std::ptr::eq(left, right)
                || !seen.insert((std::ptr::from_ref(left), std::ptr::from_ref(right)))
            {
                continue;
            }
            if let Some(a) = left.downcast::<CSSUnitValue>() {
                let Some(b) = right.downcast::<CSSUnitValue>() else {
                    return false;
                };
                if a.Value() != b.Value() || a.unit() != b.unit() {
                    return false;
                }
                continue;
            }
            let (Some(a), Some(b)) = (
                left.downcast::<CSSMathValue>(),
                right.downcast::<CSSMathValue>(),
            ) else {
                return false;
            };
            if a.Operator() != b.Operator() {
                return false;
            }
            if let (Some(a), Some(b)) = (left.unary_operand(), right.unary_operand()) {
                pending.push((a, b));
                continue;
            }
            let (Some(a), Some(b)) = (left.operands(), right.operands()) else {
                return false;
            };
            if a.len() != b.len() {
                return false;
            }
            pending.extend(a.iter().zip(b).map(|(x, y)| (&**x, &**y)));
        }
        true
    }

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
            self.evaluate(1).and_then(|term| term.convert(&target))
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

    /// <https://drafts.css-houdini.org/css-typed-om-1/#dom-cssnumericvalue-tosum>
    fn ToSum(&self, cx: &mut JSContext, units: Vec<USVString>) -> Fallible<DomRoot<CSSMathSum>> {
        // Validate every name before testing the expression's convertibility.
        let targets = units
            .into_iter()
            .map(|unit| match unit.0.as_str() {
                "%" => Ok("percent".to_owned()),
                name => CSSUnitValue::parse_unit(name).ok_or(Error::Syntax(None)),
            })
            .collect::<Fallible<Vec<_>>>()?;
        // More than the supported simple units combined. A common factor
        // can shift compound maps but cannot reduce their distinct count.
        const MAX_TERMS: usize = 128;
        let values = self
            .evaluate(MAX_TERMS)
            .and_then(|sum| sum.into_units(targets))
            .ok_or_else(|| Error::Type(c"Incompatible CSS sum units".to_owned()))?;
        let global = self.global();
        let window = global.as_window();
        let args = values
            .into_iter()
            .map(|(unit, n)| {
                let value = CSSUnitValue::from_valid_unit(cx, window, None, n, unit);
                CSSNumberish::CSSNumericValue(DomRoot::upcast(value))
            })
            .collect();
        CSSMathSum::Constructor(cx, window, None, args)
    }

    /// <https://drafts.css-houdini.org/css-typed-om-1/#dom-cssnumericvalue-parse>
    fn Parse(cx: &mut JSContext, window: &Window, text: USVString) -> Fallible<DomRoot<Self>> {
        super::numericparser::parse(cx, window, &text.0)
    }
}
