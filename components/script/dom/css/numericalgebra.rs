/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::BTreeMap;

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

// Conversion to a single unit cannot succeed once a sum contains distinct
// unit maps. Multiplication shifts both maps equally, and inversion requires
// a single term. Keep exact canonical units here: em / px is not a number.
#[derive(Clone)]
pub(super) struct Term<'a> {
    value: f64,
    units: BTreeMap<&'a str, i32>,
}

impl<'a> Term<'a> {
    pub(super) fn unit(value: &'a CSSUnitValue) -> Self {
        let (unit, value) = value.canonical_value();
        let mut units = BTreeMap::new();
        if unit != "number" {
            units.insert(unit, 1);
        }
        Self { value, units }
    }

    pub(super) fn negate(&mut self) {
        self.value = -self.value;
    }

    pub(super) fn invert(&mut self) {
        self.value = self.value.recip();
        for power in self.units.values_mut() {
            *power = -*power;
        }
    }

    pub(super) fn combine_like(&mut self, other: &Self, op: fn(f64, f64) -> f64) -> Option<()> {
        if self.units != other.units {
            return None;
        }
        self.value = op(self.value, other.value);
        Some(())
    }

    pub(super) fn multiply(&mut self, other: &Self) -> Option<()> {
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

    pub(super) fn convert(&self, target: &str) -> Option<Finite<f64>> {
        let (unit, scale) = CSSUnitValue::canonical(target);
        if unit == "number" {
            if !self.units.is_empty() {
                return None;
            }
        } else if self.units.len() != 1 || self.units.get(unit) != Some(&1) {
            return None;
        }
        Finite::new(self.value / scale)
    }
}
