/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::BTreeMap;

use smallvec::{SmallVec, smallvec};

use super::cssunitvalue::CSSUnitValue;
use crate::dom::bindings::codegen::Bindings::CSSNumericValueBinding::{
    CSSNumericBaseType as Base, CSSNumericType,
};
use crate::dom::bindings::num::Finite;

// Types depend only on immutable units, not on a leaf's current magnitude.
#[derive(Clone, Copy, Default, JSTraceable, MallocSizeOf)]
pub(super) struct Dimensions {
    #[ignore_malloc_size_of = "inline exponents"]
    powers: [i32; 7],
    hint: Option<Base>,
}

// Repeatedly multiplying a shared subexpression can double an exponent
// at each level. Keep both the exponent and its inverse representable.
fn combine(a: i32, b: i32) -> Option<i32> {
    a.checked_add(b).filter(|&n| n != i32::MIN)
}

impl Dimensions {
    pub(super) fn unit(base: Option<Base>) -> Self {
        let mut result = Self::default();
        if let Some(base) = base {
            result.powers[base as usize] = 1;
        }
        result
    }

    pub(super) fn invert(mut self) -> Self {
        self.powers = self.powers.map(|n| -n);
        self
    }

    fn with_hint(mut self, hint: Base) -> Option<Self> {
        let percent = std::mem::take(&mut self.powers[Base::Percent as usize]);
        let power = &mut self.powers[hint as usize];
        *power = combine(*power, percent)?;
        self.hint = Some(hint);
        Some(self)
    }

    fn align(self, other: Self) -> Option<(Self, Self)> {
        match (self.hint, other.hint) {
            (Some(a), Some(b)) if a != b => None,
            (Some(hint), None) => Some((self, other.with_hint(hint)?)),
            (None, Some(hint)) => Some((self.with_hint(hint)?, other)),
            _ => Some((self, other)),
        }
    }

    /// <https://drafts.css-houdini.org/css-typed-om-1/#add-two-types>
    pub(super) fn add(self, other: Self) -> Option<Self> {
        let (left, right) = self.align(other)?;
        if left.powers == right.powers {
            return Some(left);
        }
        if left.powers[Base::Percent as usize] == right.powers[Base::Percent as usize] {
            return None;
        }
        for hint in [
            Base::Length,
            Base::Angle,
            Base::Time,
            Base::Frequency,
            Base::Resolution,
            Base::Flex,
        ] {
            let (Some(a), Some(b)) = (left.with_hint(hint), right.with_hint(hint)) else {
                continue;
            };
            if a.powers == b.powers {
                return Some(a);
            }
        }
        None
    }

    /// <https://drafts.css-houdini.org/css-typed-om-1/#cssnumericvalue-multiply-two-types>
    pub(super) fn multiply(self, other: Self) -> Option<Self> {
        let (mut left, right) = self.align(other)?;
        for (power, n) in left.powers.iter_mut().zip(right.powers) {
            *power = combine(*power, n)?;
        }
        Some(left)
    }

    pub(super) fn dictionary(self) -> CSSNumericType {
        let power = |base: Base| {
            let n = self.powers[base as usize];
            (n != 0).then_some(n)
        };
        CSSNumericType {
            length: power(Base::Length),
            angle: power(Base::Angle),
            time: power(Base::Time),
            frequency: power(Base::Frequency),
            resolution: power(Base::Resolution),
            flex: power(Base::Flex),
            percent: power(Base::Percent),
            percentHint: self.hint,
        }
    }
}

// Keep one term per canonical unit map, including zero coefficients.
// The usual single-term case stays inline.
#[derive(Clone)]
pub(super) struct SumValue<'a>(SmallVec<[Term<'a>; 1]>);

impl<'a> SumValue<'a> {
    pub(super) fn unit(value: &'a CSSUnitValue) -> Self {
        Self(smallvec![Term::unit(value)])
    }

    pub(super) fn negate(&mut self) {
        for term in &mut self.0 {
            term.value = -term.value;
        }
    }

    pub(super) fn invert(&mut self) -> Option<()> {
        let [term] = self.0.as_mut_slice() else {
            return None;
        };
        term.invert();
        Some(())
    }

    pub(super) fn combine_like(&mut self, other: &Self, op: fn(f64, f64) -> f64) -> Option<()> {
        let ([a], [b]) = (self.0.as_mut_slice(), other.0.as_slice()) else {
            return None;
        };
        if a.units != b.units {
            return None;
        }
        a.value = op(a.value, b.value);
        Some(())
    }

    pub(super) fn add(&mut self, other: &Self, limit: usize) -> Option<()> {
        for rhs in &other.0 {
            if let Some(lhs) = self.0.iter_mut().find(|lhs| lhs.units == rhs.units) {
                lhs.value += rhs.value;
            } else if self.0.len() < limit {
                self.0.push(rhs.clone());
            } else {
                return None;
            }
        }
        Some(())
    }

    pub(super) fn multiply(&mut self, other: &Self) -> Option<()> {
        // Two distinct maps in each factor would produce a parallelogram
        // (or three collinear maps). No common exponent shift can turn all
        // of those into simple units or numbers. Never form a cross product.
        if let [factor] = other.0.as_slice() {
            for term in &mut self.0 {
                term.multiply(factor)?;
            }
        } else {
            let [factor] = self.0.as_slice() else {
                return None;
            };
            let mut product = other.clone();
            for term in &mut product.0 {
                term.multiply(factor)?;
            }
            *self = product;
        }
        Some(())
    }

    pub(super) fn is_single(&self) -> bool {
        self.0.len() == 1
    }

    pub(super) fn convert(&self, target: &str) -> Option<Finite<f64>> {
        if !self.is_single() {
            return None;
        }
        self.0[0].convert(target)
    }

    pub(super) fn into_units(self, mut targets: Vec<String>) -> Option<Vec<(String, Finite<f64>)>> {
        let mut remaining = BTreeMap::new();
        for term in self.0 {
            remaining.insert(term.simple_unit()?, term);
        }
        if targets.is_empty() {
            // The evaluator uses milliseconds, CSS canonical time is seconds.
            targets = remaining
                .keys()
                .map(|&u| if u == "ms" { "s" } else { u }.to_owned())
                .collect();
            targets.sort_unstable();
        }
        let mut result = Vec::with_capacity(targets.len());
        for target in targets {
            let (unit, _) = CSSUnitValue::canonical(&target);
            let value = match remaining.remove(unit) {
                Some(term) => term.convert(&target)?,
                None => Finite::new(0.)?,
            };
            result.push((target, value));
        }
        remaining.is_empty().then_some(result)
    }
}

#[derive(Clone)]
struct Term<'a> {
    value: f64,
    units: BTreeMap<&'a str, i32>,
}

impl<'a> Term<'a> {
    fn unit(value: &'a CSSUnitValue) -> Self {
        let (unit, value) = value.canonical_value();
        let mut units = BTreeMap::new();
        if unit != "number" {
            units.insert(unit, 1);
        }
        Self { value, units }
    }

    fn invert(&mut self) {
        self.value = self.value.recip();
        for power in self.units.values_mut() {
            *power = -*power;
        }
    }

    fn multiply(&mut self, other: &Self) -> Option<()> {
        self.value *= other.value;
        for (&unit, &n) in &other.units {
            let power = self.units.entry(unit).or_default();
            *power = combine(*power, n)?;
            if *power == 0 {
                self.units.remove(unit);
            }
        }
        Some(())
    }

    fn simple_unit(&self) -> Option<&'a str> {
        if self.units.is_empty() {
            return Some("number");
        }
        let (&unit, &power) = self.units.first_key_value()?;
        (self.units.len() == 1 && power == 1).then_some(unit)
    }

    fn convert(&self, target: &str) -> Option<Finite<f64>> {
        let (unit, scale) = CSSUnitValue::canonical(target);
        if self.simple_unit()? != unit {
            return None;
        }
        Finite::new(self.value / scale)
    }
}
