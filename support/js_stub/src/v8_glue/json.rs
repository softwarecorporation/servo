/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use super::{set_pending_exception, with_scope};
use crate::bindings_bridge::{jsval_to_v8, v8_to_jsval};
use crate::jsapi::{HandleObject, HandleValue, SetJsapiValOut};
use rusty_v8 as v8;
use std::ffi::c_void;

/// # Safety
/// `chars` must point to `len` readable UTF-16 code units when `len` is nonzero.
pub unsafe fn parse<C: ?Sized>(
    _cx: &C,
    chars: *const u16,
    len: u32,
    out: impl SetJsapiValOut,
) -> bool {
    let units = if len == 0 {
        &[][..]
    } else {
        unsafe { std::slice::from_raw_parts(chars, len as usize) }
    };
    with_scope(|hs| {
        v8::tc_scope!(scope, hs);
        let parsed = v8::String::new_from_two_byte(scope, units, v8::NewStringType::Normal)
            .and_then(|text| v8::json::parse(scope, text));
        if let Some(value) = parsed {
            out.set_jsapi_val_out(v8_to_jsval(scope, value));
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

/// Serialize with the default replacer and spacing used by Servo's JSON bytes algorithm.
///
/// # Safety
/// `data` must be valid for `write`, which must consume the UTF-16 slice synchronously.
pub unsafe fn to_json<C: ?Sized>(
    _cx: &C,
    value: HandleValue,
    _replacer: HandleObject,
    _space: HandleValue,
    write: Option<unsafe extern "C" fn(*const u16, u32, *mut c_void) -> bool>,
    data: *mut c_void,
) -> bool {
    with_scope(|hs| {
        v8::tc_scope!(scope, hs);
        let text = jsval_to_v8(scope, value.get()).and_then(|v| v8::json::stringify(scope, v));
        let Some(text) = text else {
            if let Some(error) = scope.exception() {
                set_pending_exception(v8_to_jsval(scope, error));
                return false;
            }
            return true;
        };
        let mut units = vec![0; text.length()];
        text.write_v2(scope, 0, &mut units, v8::WriteFlags::empty());
        // V8's C++ API converts a top-level undefined result to the bare word
        // undefined. Servo expects no callback in that case, not the JSON string "undefined".
        if units.iter().copied().eq("undefined".encode_utf16()) {
            return true;
        }
        write.is_some_and(|write| unsafe { write(units.as_ptr(), units.len() as u32, data) })
    })
}
