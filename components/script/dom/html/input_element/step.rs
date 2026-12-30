/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

/// Whether `value - base` is not a multiple of `step` in shortest decimal notation.
pub(super) fn step_mismatch(value: f64, base: f64, step: f64) -> bool {
    debug_assert!(value.is_finite() && base.is_finite() && step > 0.0);
    if value == base {
        return false;
    }
    // The scale factor for a date or time can overflow an otherwise finite step.
    if step.is_infinite() {
        return true;
    }
    if [value, base, step]
        .iter()
        .all(|n| n.abs() < (1u64 << 53) as f64 && n.fract() == 0.0)
    {
        return (value as i64 - base as i64) % step as i64 != 0;
    }

    let (divisor, unit) = decimal(step);
    let (value, value_exp) = decimal(value);
    let (base, base_exp) = decimal(base);

    // Digits below the step's last decimal place must cancel. Nonzero coefficients
    // have no trailing zeros, so this is possible only at equal exponents.
    if value_exp.min(base_exp) < unit {
        if value_exp != base_exp {
            return true;
        }
        let mut difference = value - base;
        for _ in value_exp..unit {
            if difference % 10 != 0 {
                return true;
            }
            difference /= 10;
        }
        return difference % divisor != 0;
    }

    // Scale modulo the divisor to avoid constructing powers as large as 10^632.
    // A shortest f64 coefficient has at most 17 digits, so even 10 * remainder fits.
    let remainder = |mut coefficient: i64, exponent| {
        if coefficient == 0 {
            return 0;
        }
        for _ in unit..exponent {
            coefficient = coefficient * 10 % divisor;
        }
        coefficient.rem_euclid(divisor)
    };
    remainder(value, value_exp) != remainder(base, base_exp)
}

/// Return the signed coefficient and power of ten. Zero has no lowest digit.
fn decimal(number: f64) -> (i64, i32) {
    if number == 0.0 {
        return (0, i32::MAX);
    }
    let scientific = format!("{:e}", number.abs());
    let (digits, exponent) = scientific.split_once('e').expect("scientific notation");
    let mut coefficient = 0;
    let mut power = exponent.parse::<i32>().expect("decimal exponent");
    for digit in digits.bytes().filter(|&b| b != b'.') {
        coefficient = coefficient * 10 + i64::from(digit - b'0');
        power -= 1;
    }
    if number.is_sign_negative() {
        coefficient = -coefficient;
    }
    (coefficient, power + 1)
}
