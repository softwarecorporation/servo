/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use super::{set_pending_exception, with_scope};
use crate::bindings_bridge::{jsval_to_v8, v8_to_jsval};
use crate::jsapi::{HandleValue, MutableHandleValue};
use crate::rust::wrappers::JsonText;
use rusty_v8 as v8;

pub fn parse<C: ?Sized>(
    _cx: &C,
    text: JsonText<'_>,
    mut out: MutableHandleValue<'_>,
) -> bool {
    with_scope(|hs| {
        v8::tc_scope!(scope, hs);
        let kind = v8::NewStringType::Normal;
        let input = match text {
            JsonText::Latin1(bytes) => v8::String::new_from_one_byte(scope, bytes, kind),
            JsonText::Utf16(units) => v8::String::new_from_two_byte(scope, units, kind),
        };
        let parsed = input.and_then(|text| v8::json::parse(scope, text));
        if let Some(value) = parsed {
            out.set(v8_to_jsval(scope, value));
            return true;
        }
        let error = scope.exception().unwrap_or_else(|| {
            let message = v8::String::new(scope, "JSON input too large").unwrap();
            v8::Exception::range_error(scope, message)
        });
        set_pending_exception(v8_to_jsval(scope, error));
        false
    })
}

/// Return None for an undefined result and Err for a pending JS exception.
pub fn to_json<C: ?Sized>(
    _cx: &C,
    value: HandleValue,
) -> Result<Option<String>, ()> {
    with_scope(|hs| {
        v8::tc_scope!(scope, hs);
        let text = jsval_to_v8(scope, value.get()).and_then(|v| v8::json::stringify(scope, v));
        let Some(text) = text else {
            if let Some(error) = scope.exception() {
                set_pending_exception(v8_to_jsval(scope, error));
                return Err(());
            }
            return Ok(None);
        };
        let text = text.to_rust_string_lossy(scope);
        // V8's C++ API converts a top-level undefined result to the bare word
        // undefined, distinct from the JSON string "undefined".
        Ok((text != "undefined").then_some(text))
    })
}
