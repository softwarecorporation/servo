/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::HashMap;

use cssparser::{ParseError, Parser, ParserInput, Token};
use js::context::JSContext;

use super::cssmathclamp::CSSMathClamp;
use super::cssmathinvert::CSSMathInvert;
use super::cssmathmax::CSSMathMax;
use super::cssmathmin::CSSMathMin;
use super::cssmathnegate::CSSMathNegate;
use super::cssmathproduct::CSSMathProduct;
use super::cssmathsum::CSSMathSum;
use super::cssnumericvalue::CSSNumericValue;
use super::cssunitvalue::CSSUnitValue;
use crate::dom::bindings::codegen::Bindings::CSSMathClampBinding::CSSMathClampMethods;
use crate::dom::bindings::codegen::Bindings::CSSMathInvertBinding::CSSMathInvertMethods;
use crate::dom::bindings::codegen::Bindings::CSSMathMaxBinding::CSSMathMaxMethods;
use crate::dom::bindings::codegen::Bindings::CSSMathMinBinding::CSSMathMinMethods;
use crate::dom::bindings::codegen::Bindings::CSSMathNegateBinding::CSSMathNegateMethods;
use crate::dom::bindings::codegen::Bindings::CSSMathProductBinding::CSSMathProductMethods;
use crate::dom::bindings::codegen::Bindings::CSSMathSumBinding::CSSMathSumMethods;
use crate::dom::bindings::codegen::Bindings::CSSMathValueBinding::CSSMathOperator as Op;
use crate::dom::bindings::codegen::UnionTypes::DoubleOrCSSNumericValue as CSSNumberish;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::root::DomRoot;
use crate::dom::window::Window;

// Simplify before allocating live DOM objects. Flat operator chains do not
// recurse; bound nested blocks during both parsing and reification.
enum Expr {
    Unit(f64, String),
    Math(Op, Vec<Expr>),
}

type Parsed<'i> = Result<Expr, ParseError<'i, ()>>;

pub(super) fn parse(
    cx: &mut JSContext,
    window: &Window,
    text: &str,
) -> Fallible<DomRoot<CSSNumericValue>> {
    let mut input = ParserInput::new(text);
    let expr = Parser::new(&mut input)
        .parse_entirely(|p| Expr::atom(p, 0))
        .map_err(|_| Error::Syntax(None))?;
    // Incompatible types are SyntaxError here, unlike explicit constructors.
    expr.reify(cx, window).map_err(|_| Error::Syntax(None))
}

impl Expr {
    fn atom<'i>(p: &mut Parser<'i, '_>, depth: usize) -> Parsed<'i> {
        if depth > 32 {
            return Err(p.new_custom_error(()));
        }
        p.skip_whitespace();
        let start = p.position();
        let token = p.next()?.clone();
        let raw = p.slice_from(start);
        let (number, unit) = match &token {
            Token::Function(name) => {
                if name.eq_ignore_ascii_case("calc") {
                    let expr = p.parse_nested_block(|p| Self::sum(p, depth + 1))?;
                    return Ok(if depth == 0 && matches!(expr, Self::Unit(..)) {
                        Self::Math(Op::Sum, vec![expr])
                    } else {
                        expr
                    });
                }
                let op = match name.to_ascii_lowercase().as_str() {
                    "min" => Op::Min,
                    "max" => Op::Max,
                    "clamp" => Op::Clamp,
                    _ => return Err(p.new_custom_error(())),
                };
                let args =
                    p.parse_nested_block(|p| p.parse_comma_separated(|p| Self::sum(p, depth + 1)))?;
                if op == Op::Clamp && args.len() != 3 {
                    return Err(p.new_custom_error(()));
                }
                return Ok(Self::comparison(op, args));
            }
            Token::ParenthesisBlock if depth > 0 => {
                return p.parse_nested_block(|p| Self::sum(p, depth + 1));
            }
            // Read the original digits rather than the tokenizer's f32.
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
            _ => return Err(p.new_custom_error(())),
        };
        let value = number.parse::<f64>().map_err(|_| p.new_custom_error(()))?;
        let unit = CSSUnitValue::parse_unit(unit).ok_or_else(|| p.new_custom_error(()))?;
        if depth == 0 {
            return Ok(Self::Unit(value, unit));
        }
        let (unit, scale) = CSSUnitValue::canonical(&unit);
        // CSS serializes canonical times in seconds; the evaluator uses ms.
        let (value, unit) = if unit == "ms" {
            (value * (scale / 1000.), "s")
        } else {
            (value * scale, unit)
        };
        Ok(Self::Unit(value, unit.to_owned()))
    }

    /// <https://drafts.csswg.org/css-values-4/#simplify-a-calculation-tree>
    fn sum<'i>(p: &mut Parser<'i, '_>, depth: usize) -> Parsed<'i> {
        let mut term = Self::product(p, depth)?;
        if p.is_exhausted() {
            return Ok(term);
        }
        // Keep the first position of each canonical unit, even if its total
        // reaches zero. A zero coefficient still contributes to the type.
        let mut positions = HashMap::<String, usize>::new();
        let mut args = Vec::new();
        let mut append = |child: Self, subtract: bool| match child {
            Self::Unit(n, unit) => {
                let n = if subtract { -n } else { n };
                if let Some(&index) = positions.get(&unit)
                    && let Self::Unit(total, _) = &mut args[index]
                {
                    *total += n;
                } else {
                    positions.insert(unit.clone(), args.len());
                    args.push(Self::Unit(n, unit));
                }
            }
            Self::Math(Op::Negate, mut children) if subtract => args.push(children.remove(0)),
            other if subtract => args.push(Self::Math(Op::Negate, vec![other])),
            other => args.push(other),
        };
        let mut subtract = false;
        loop {
            match term {
                Self::Math(Op::Sum, children) => {
                    for child in children {
                        append(child, subtract);
                    }
                }
                other => append(other, subtract),
            }
            if p.is_exhausted() {
                break;
            }
            p.expect_whitespace()?;
            subtract = match p.next()? {
                Token::Delim('+') => false,
                Token::Delim('-') => true,
                _ => return Err(p.new_custom_error(())),
            };
            p.expect_whitespace()?;
            term = Self::product(p, depth)?;
        }
        Ok(Self::chain(Op::Sum, args))
    }

    fn product<'i>(p: &mut Parser<'i, '_>, depth: usize) -> Parsed<'i> {
        let mut args = vec![Self::atom(p, depth)?];
        loop {
            let start = p.state();
            let divide = match p.next() {
                Ok(Token::Delim('*')) => false,
                Ok(Token::Delim('/')) => true,
                _ => {
                    p.reset(&start);
                    break;
                }
            };
            let rhs = Self::atom(p, depth)?;
            if let (Some(Self::Unit(a, u)), Self::Unit(b, v)) = (args.last_mut(), &rhs) {
                if v == "number" {
                    *a = if divide { *a / *b } else { *a * *b };
                    continue;
                }
                if !divide && u == "number" {
                    *a *= *b;
                    u.clone_from(v);
                    continue;
                }
            }
            args.push(if divide {
                Self::Math(Op::Invert, vec![rhs])
            } else {
                rhs
            });
        }
        Ok(Self::chain(Op::Product, args))
    }

    fn chain(op: Op, mut args: Vec<Self>) -> Self {
        if args.len() == 1 {
            args.remove(0)
        } else {
            Self::Math(op, args)
        }
    }

    fn comparison(op: Op, args: Vec<Self>) -> Self {
        if let Some(Self::Unit(first, unit)) = args.first() {
            let value = match (op, args.as_slice()) {
                (Op::Clamp, [_, Self::Unit(mid, v), Self::Unit(hi, w)])
                    if unit == v && unit == w =>
                {
                    Some(first.max(mid.min(*hi)))
                }
                (Op::Min | Op::Max, _) => args[1..].iter().try_fold(*first, |acc, arg| match arg {
                    Self::Unit(n, u) if u == unit => Some(if op == Op::Min {
                        acc.min(*n)
                    } else {
                        acc.max(*n)
                    }),
                    _ => None,
                }),
                _ => None,
            };
            if let Some(n) = value {
                return Self::Unit(n, unit.clone());
            }
        }
        Self::Math(op, args)
    }

    fn reify(self, cx: &mut JSContext, window: &Window) -> Fallible<DomRoot<CSSNumericValue>> {
        let (op, children) = match self {
            Self::Unit(n, unit) => {
                let n = Finite::new(n).ok_or(Error::Syntax(None))?;
                return Ok(DomRoot::upcast(CSSUnitValue::from_valid_unit(
                    cx, window, None, n, unit,
                )));
            }
            Self::Math(op, children) => (op, children),
        };
        // Delay subtraction nodes until enclosing sums have combined signed coefficients.
        let mut args = children
            .into_iter()
            .enumerate()
            .map(|(index, child)| {
                let child = match child {
                    Self::Unit(n, unit) if op == Op::Sum && index > 0 && n < 0. => {
                        Self::Math(Op::Negate, vec![Self::Unit(-n, unit)])
                    }
                    other => other,
                };
                child.reify(cx, window).map(CSSNumberish::CSSNumericValue)
            })
            .collect::<Fallible<Vec<_>>>()?;
        Ok(match op {
            Op::Sum => DomRoot::upcast(CSSMathSum::Constructor(cx, window, None, args)?),
            Op::Product => DomRoot::upcast(CSSMathProduct::Constructor(cx, window, None, args)?),
            Op::Min => DomRoot::upcast(CSSMathMin::Constructor(cx, window, None, args)?),
            Op::Max => DomRoot::upcast(CSSMathMax::Constructor(cx, window, None, args)?),
            Op::Negate => {
                DomRoot::upcast(CSSMathNegate::Constructor(cx, window, None, args.remove(0)))
            }
            Op::Invert => {
                DomRoot::upcast(CSSMathInvert::Constructor(cx, window, None, args.remove(0)))
            }
            Op::Clamp => {
                let [lo, value, hi] = args.try_into().map_err(|_| Error::Syntax(None))?;
                DomRoot::upcast(CSSMathClamp::Constructor(cx, window, None, lo, value, hi)?)
            }
        })
    }
}
