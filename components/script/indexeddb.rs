/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ffi::CString;
use std::ptr;
use std::sync::LazyLock;

use js::context::JSContext;
use js::conversions::{ToJSValConvertible, jsstr_to_string};
use js::jsapi::{
    IsArrayBufferObject, IsDetachedArrayBufferObject, JS_GetArrayBufferViewBuffer,
    JS_GetStringLength, JS_IsArrayBufferViewObject,
};
use js::jsval::{DoubleValue, ObjectValue, UndefinedValue};
use js::rust::wrappers2::{IsArrayObject, JS_NewObject};
use js::rust::{HandleValue, MutableHandleValue};
use js::typedarray::{ArrayBuffer, CreateWith};
use storage_traits::indexeddb::{BackendError, IndexedDBKeyRange, IndexedDBKeyType};

use crate::dom::bindings::codegen::Bindings::BlobBinding::BlobMethods;
use crate::dom::bindings::codegen::Bindings::FileBinding::FileMethods;
use crate::dom::bindings::codegen::UnionTypes::StringOrStringSequence as StrOrStringSequence;
use crate::dom::bindings::conversions::{
    get_property_jsval, root_from_handlevalue, root_from_object,
};
use crate::dom::bindings::error::Error;
use crate::dom::bindings::str::DOMString;
use crate::dom::bindings::utils::{define_dictionary_property, has_own_property};
use crate::dom::blob::Blob;
use crate::dom::file::File;
use crate::dom::idbkeyrange::IDBKeyRange;
use crate::dom::idbobjectstore::KeyPath;

// https://www.w3.org/TR/IndexedDB-3/#convert-key-to-value
#[expect(unsafe_code)]
pub fn key_type_to_jsval(
    cx: &mut JSContext,
    key: &IndexedDBKeyType,
    mut result: MutableHandleValue,
) {
    // Step 1. Let type be key’s type.
    // Step 2. Let value be key’s value.
    // Step 3. Switch on type:
    match key {
        // Step 3. If type is number, return an ECMAScript Number value equal to value.
        IndexedDBKeyType::Number(n) => result.set(DoubleValue(*n)),

        // Step 3. If type is string, return an ECMAScript String value equal to value.
        IndexedDBKeyType::String(s) => s.safe_to_jsval(cx, result),

        IndexedDBKeyType::Date(d) => {
            // Step 3.1. Let date be the result of executing the ECMAScript Date
            // constructor with the single argument value.
            let date = js::v8_glue::new_date_object(*d);

            // Step 3.2. Assert: date is not an abrupt completion.
            assert!(
                !date.is_null(),
                "Failed to convert IndexedDB date key into a Date"
            );

            // Step 3.3. Return date.
            date.safe_to_jsval(cx, result);
        },

        IndexedDBKeyType::Binary(b) => unsafe {
            // Initialize V8's backing store, not a mutable snapshot of its bytes.
            rooted!(&in(cx) let mut buffer = ptr::null_mut::<js::jsapi::JSObject>());
            assert!(
                ArrayBuffer::create(cx.raw_cx(), CreateWith::Slice(b), buffer.handle_mut())
                    .is_ok(),
                "Failed to convert IndexedDB binary key into an ArrayBuffer"
            );
            result.set(ObjectValue(buffer.get()));
        },

        IndexedDBKeyType::Array(a) => {
            let mut values = Vec::with_capacity(a.len());
            for key in a {
                rooted!(&in(cx) let mut entry = UndefinedValue());
                key_type_to_jsval(cx, key, entry.handle_mut());
                values.push(entry.get());
            }
            result.set(js::v8_glue::sequence_to_jsval(values));
        },
    }
}

/// <https://www.w3.org/TR/IndexedDB-3/#valid-key-path>
pub(crate) fn is_valid_key_path(key_path: &StrOrStringSequence) -> bool {
    // <https://tc39.es/ecma262/#prod-IdentifierName>
    static IDENTIFIER: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"\A[$_\p{ID_Start}][$\p{ID_Continue}\u200C\u200D]*\z").unwrap()
    });
    let is_valid = |path: &DOMString| {
        path.is_empty() || path.str().split('.').all(|part| IDENTIFIER.is_match(part))
    };

    match key_path {
        StrOrStringSequence::StringSequence(paths) => {
            !paths.is_empty() && paths.iter().all(is_valid)
        },
        StrOrStringSequence::String(path) => is_valid(path),
    }
}

pub(crate) enum ConversionResult {
    Valid(IndexedDBKeyType),
    Invalid,
}

impl ConversionResult {
    pub fn into_result(self) -> Result<IndexedDBKeyType, Error> {
        match self {
            ConversionResult::Valid(key) => Ok(key),
            ConversionResult::Invalid => Err(Error::Data(None)),
        }
    }
}

// https://www.w3.org/TR/IndexedDB-3/#convert-value-to-key
#[expect(unsafe_code)]
pub fn convert_value_to_key(
    cx: &mut JSContext,
    input: HandleValue,
    seen: Option<&mut Vec<*mut js::jsapi::JSObject>>,
) -> Result<ConversionResult, Error> {
    // Step 3. Jump to the appropriate step below.

    // If Type(input) is Number:
    if input.is_number() {
        // 3.1. If input is NaN then return "invalid value".
        if input.to_number().is_nan() {
            return Ok(ConversionResult::Invalid);
        }
        // 3.2. Otherwise, return a new key with type number and value input.
        return Ok(ConversionResult::Valid(IndexedDBKeyType::Number(
            input.to_number(),
        )));
    }

    // If Type(input) is String:
    if input.is_string() {
        // 3.1. Return a new key with type string and value input.
        let string_ptr = std::ptr::NonNull::new(input.to_string()).unwrap();
        let key = unsafe { jsstr_to_string(cx, string_ptr) };
        return Ok(ConversionResult::Valid(IndexedDBKeyType::String(key)));
    }

    if input.is_object() {
        rooted!(&in(cx) let object = input.to_object());
        // If input has a [[DateValue]] internal slot, reject invalid dates.
        if let Some(ms) = js::v8_glue::date_value(*object) {
            if ms.is_nan() {
                return Ok(ConversionResult::Invalid);
            }
            return Ok(ConversionResult::Valid(IndexedDBKeyType::Date(ms)));
        }
        unsafe {
            // If input is a buffer source type:
            if IsArrayBufferObject(*object) || JS_IsArrayBufferViewObject(*object) {
                let is_detached = if IsArrayBufferObject(*object) {
                    IsDetachedArrayBufferObject(*object)
                } else {
                    // Shared ArrayBuffers are not supported here, so this stays false.
                    let mut is_shared = false;
                    rooted!(
                        in (cx.raw_cx()) let view_buffer =
                            JS_GetArrayBufferViewBuffer(
                                cx.raw_cx(),
                                object.handle().into(),
                                &mut is_shared
                            )
                    );
                    !is_shared && IsDetachedArrayBufferObject(*view_buffer.handle())
                };
                // 3.1. If input is detached then return "invalid value".
                if is_detached {
                    return Ok(ConversionResult::Invalid);
                }
                // 3.2. Let bytes be the result of getting a copy of the bytes held
                // by the buffer source input.
                let bytes = js::v8_glue::array_view_bytes(*object);
                // 3.3. Return a new key with type binary and value bytes.
                return Ok(ConversionResult::Valid(IndexedDBKeyType::Binary(bytes)));
            }

            if let Some(len) = js::v8_glue::native_array_length(*object) {
                let mut ancestors = Vec::new();
                let seen = seen.unwrap_or(&mut ancestors);
                // Bound recursion through getters that keep returning fresh arrays.
                if seen.len() >= 128 || seen.iter().any(|&v| js::v8_glue::same_object(v, *object)) {
                    return Ok(ConversionResult::Invalid);
                }
                seen.push(*object);
                let mut keys = vec![];
                for index in 0..len {
                    let Some(value) = js::v8_glue::own_array_element(*object, index)
                        .map_err(|()| Error::JSFailed)? else {
                        return Ok(ConversionResult::Invalid);
                    };
                    rooted!(&in(cx) let entry = value);

                    // 3.5.4. Let key be the result of converting a value to a key
                    //        with arguments entry and seen.
                    // 3.5.5. ReturnIfAbrupt(key).
                    let key = match convert_value_to_key(cx, entry.handle(), Some(seen))? {
                        ConversionResult::Valid(key) => key,
                        // 3.5.6. If key is "invalid value" or "invalid type"
                        //        abort these steps and return "invalid value".
                        ConversionResult::Invalid => return Ok(ConversionResult::Invalid),
                    };
                    // 3.5.7. Append key to keys.
                    keys.push(key);
                }
                seen.pop();
                // 3.6. Return a new array key with value keys.
                return Ok(ConversionResult::Valid(IndexedDBKeyType::Array(keys)));
            }
        }
    }

    // Otherwise, return "invalid type".
    Ok(ConversionResult::Invalid)
}

/// <https://www.w3.org/TR/IndexedDB-3/#convert-a-value-to-a-key-range>
#[expect(unsafe_code)]
pub fn convert_value_to_key_range(
    cx: &mut JSContext,
    input: HandleValue,
    null_disallowed: Option<bool>,
) -> Result<IndexedDBKeyRange, Error> {
    // Step 1. If value is a key range, return value.
    if input.is_object() {
        rooted!(&in(cx) let object = input.to_object());
        unsafe {
            if let Ok(obj) = root_from_object::<IDBKeyRange>(object.get(), cx.raw_cx()) {
                let obj = obj.inner().clone();
                return Ok(obj);
            }
        }
    }

    // Step 2. If value is undefined or is null, then throw a "DataError" DOMException if null
    // disallowed flag is set, or return an unbounded key range otherwise.
    if input.get().is_undefined() || input.get().is_null() {
        if null_disallowed.is_some_and(|flag| flag) {
            return Err(Error::Data(None));
        } else {
            return Ok(IndexedDBKeyRange {
                lower: None,
                upper: None,
                lower_open: Default::default(),
                upper_open: Default::default(),
            });
        }
    }

    // Step 3. Let key be the result of running the steps to convert a value to a key with value.
    // Rethrow any exceptions.
    let key = convert_value_to_key(cx, input, None)?;

    // Step 4. If key is invalid, throw a "DataError" DOMException.
    let key = key.into_result()?;

    // Step 5. Return a key range containing only key.
    Ok(IndexedDBKeyRange::only(key))
}

pub(crate) fn map_backend_error_to_dom_error(error: BackendError) -> Error {
    match error {
        BackendError::QuotaExceeded => Error::QuotaExceeded {
            quota: None,
            requested: None,
        },
        BackendError::DbErr(details) => {
            Error::Operation(Some(format!("IndexedDB open failed: {details}")))
        },
        other => Error::Operation(Some(format!("IndexedDB open failed: {other:?}"))),
    }
}

/// The result of steps in
/// <https://www.w3.org/TR/IndexedDB-3/#evaluate-a-key-path-on-a-value>
pub(crate) enum EvaluationResult {
    Success,
    Failure,
}

/// <https://www.w3.org/TR/IndexedDB-3/#evaluate-a-key-path-on-a-value>
#[expect(unsafe_code)]
pub(crate) fn evaluate_key_path_on_value(
    cx: &mut JSContext,
    value: HandleValue,
    key_path: &KeyPath,
    mut return_val: MutableHandleValue,
) -> Result<EvaluationResult, Error> {
    match key_path {
        // Step 1. If keyPath is a list of strings, then:
        KeyPath::StringSequence(key_path) => {
            let mut result = Vec::with_capacity(key_path.len());
            for item in key_path {
                // Step 1.3.1. Let key be the result of recursively running the steps to evaluate a key
                // path on a value using item as keyPath and value as value.
                // Step 1.3.2. Assert: key is not an abrupt completion.
                // Step 1.3.3. If key is failure, abort the overall algorithm and return failure.
                rooted!(&in(cx) let mut key = UndefinedValue());
                if let EvaluationResult::Failure = evaluate_key_path_on_value(
                    cx,
                    value,
                    &KeyPath::String(item.clone()),
                    key.handle_mut(),
                )? {
                    return Ok(EvaluationResult::Failure);
                };

                result.push(key.get());
            }
            return_val.set(js::v8_glue::sequence_to_jsval(result));
        },
        KeyPath::String(key_path) => {
            // Step 2. If keyPath is the empty string, return value and skip the remaining steps.
            if key_path.is_empty() {
                return_val.set(*value);
                return Ok(EvaluationResult::Success);
            }

            // NOTE: Use current_value, instead of value described in spec, in the following steps.
            rooted!(&in(cx) let mut current_value = *value);

            // Step 3. Let identifiers be the result of strictly splitting keyPath on U+002E
            // FULL STOP characters (.).
            // Step 4. For each identifier of identifiers, jump to the appropriate step below:
            for identifier in key_path.str().split('.') {
                // If Type(value) is String, and identifier is "length"
                if identifier == "length" && current_value.is_string() {
                    // Let value be a Number equal to the number of elements in value.
                    rooted!(&in(cx) let string_value = current_value.to_string());
                    unsafe {
                        let string_length = JS_GetStringLength(*string_value) as u64;
                        string_length.safe_to_jsval(cx, current_value.handle_mut());
                    }
                    continue;
                }

                // If value is an Array and identifier is "length"
                if identifier == "length" {
                    let mut is_array = false;
                    if unsafe { !IsArrayObject(cx, current_value.handle(), &mut is_array) } {
                        return Err(Error::JSFailed);
                    }
                    if is_array {
                        // Let value be ! ToLength(! Get(value, "length")).
                        rooted!(&in(cx) let object = current_value.to_object());
                        get_property_jsval(
                            cx,
                            object.handle(),
                            c"length",
                            current_value.handle_mut(),
                        )?;

                        continue;
                    }
                }

                // If value is a Blob and identifier is "size"
                if identifier == "size" &&
                    let Ok(blob) =
                        root_from_handlevalue::<Blob>(current_value.handle(), cx.into())
                {
                    // Let value be a Number equal to value’s size.
                    blob.Size().safe_to_jsval(cx, current_value.handle_mut());

                    continue;
                }

                // If value is a Blob and identifier is "type"
                if identifier == "type" &&
                    let Ok(blob) =
                        root_from_handlevalue::<Blob>(current_value.handle(), cx.into())
                {
                    // Let value be a String equal to value’s type.
                    blob.Type().safe_to_jsval(cx, current_value.handle_mut());

                    continue;
                }

                // If value is a File and identifier is "name"
                if identifier == "name" &&
                    let Ok(file) =
                        root_from_handlevalue::<File>(current_value.handle(), cx.into())
                {
                    // Let value be a String equal to value’s name.
                    file.name().safe_to_jsval(cx, current_value.handle_mut());

                    continue;
                }

                // If value is a File and identifier is "lastModified"
                if identifier == "lastModified" &&
                    let Ok(file) =
                        root_from_handlevalue::<File>(current_value.handle(), cx.into())
                {
                    // Let value be a Number equal to value’s lastModified.
                    file.LastModified()
                        .safe_to_jsval(cx, current_value.handle_mut());

                    continue;
                }

                // If value is a File and identifier is "lastModifiedDate"
                if identifier == "lastModifiedDate" &&
                    let Ok(file) =
                        root_from_handlevalue::<File>(current_value.handle(), cx.into())
                {
                    // Let value be a new Date object with [[DateValue]] internal slot equal to value’s lastModified.
                    js::v8_glue::new_date_object(file.LastModified() as f64)
                        .safe_to_jsval(cx, current_value.handle_mut());

                    continue;
                }

                // Otherwise
                // If Type(value) is not Object, return failure.
                if !current_value.is_object() {
                    return Ok(EvaluationResult::Failure);
                }

                rooted!(&in(cx) let object = current_value.to_object());
                let identifier_name =
                    CString::new(identifier).expect("Failed to convert str to CString");

                // Let hop be ! HasOwnProperty(value, identifier).
                let hop = has_own_property(cx, object.handle(), identifier_name.as_c_str())
                    .map_err(|_| Error::JSFailed)?;

                // If hop is false, return failure.
                if !hop {
                    return Ok(EvaluationResult::Failure);
                }

                // Let value be ! Get(value, identifier).
                get_property_jsval(
                    cx,
                    object.handle(),
                    identifier_name.as_c_str(),
                    current_value.handle_mut(),
                )?;

                // If value is undefined, return failure.
                if current_value.get().is_undefined() {
                    return Ok(EvaluationResult::Failure);
                }
            }

            // Step 5. Assert: value is not an abrupt completion.
            // Done within Step 4.

            // Step 6. Return value.
            return_val.set(*current_value);
        },
    }
    Ok(EvaluationResult::Success)
}

/// The result of steps in
/// <https://www.w3.org/TR/IndexedDB-3/#extract-a-key-from-a-value-using-a-key-path>
pub(crate) enum ExtractionResult {
    Key(IndexedDBKeyType),
    Invalid,
    Failure,
}

/// <https://w3c.github.io/IndexedDB/#check-that-a-key-could-be-injected-into-a-value>
pub(crate) fn can_inject_key_into_value(
    cx: &mut JSContext,
    value: HandleValue,
    key_path: &DOMString,
) -> Result<bool, Error> {
    // Step 1. Let identifiers be the result of strictly splitting keyPath on U+002E FULL STOP
    // characters (.).
    let key_path_string = key_path.str();
    let mut identifiers: Vec<&str> = key_path_string.split('.').collect();

    // Step 2. Assert: identifiers is not empty.
    let Some(_) = identifiers.pop() else {
        return Ok(false);
    };

    rooted!(&in(cx) let mut current_value = *value);

    // Step 3. For each remaining identifier of identifiers:
    for identifier in identifiers {
        // Step 3.1. If value is not an Object or an Array, return false.
        if !current_value.is_object() {
            return Ok(false);
        }

        rooted!(&in(cx) let current_object = current_value.to_object());
        let identifier_name =
            CString::new(identifier).expect("Failed to convert key path identifier to CString");

        // Step 3.2. Let hop be ? HasOwnProperty(value, identifier).
        let hop = has_own_property(cx, current_object.handle(), identifier_name.as_c_str())
            .map_err(|_| Error::JSFailed)?;

        // Step 3.3. If hop is false, set value to a new Object created as if by the expression
        // ({}).
        // We avoid mutating `value` during this check and can return true immediately because the
        // remaining path can be created from scratch.
        if !hop {
            return Ok(true);
        }

        // Step 3.4. Set value to ? Get(value, identifier).
        get_property_jsval(
            cx,
            current_object.handle(),
            identifier_name.as_c_str(),
            current_value.handle_mut(),
        )?;
    }

    // Step 4. Return true if value is an Object or an Array, and false otherwise.
    Ok(current_value.is_object())
}

/// <https://w3c.github.io/IndexedDB/#inject-a-key-into-a-value-using-a-key-path>
#[expect(unsafe_code)]
pub(crate) fn inject_key_into_value(
    cx: &mut JSContext,
    value: HandleValue,
    key: &IndexedDBKeyType,
    key_path: &DOMString,
) -> Result<bool, Error> {
    // Step 1. Let identifiers be the result of strictly splitting keyPath on U+002E FULL STOP characters (.).
    let key_path_string = key_path.str();
    let mut identifiers: Vec<&str> = key_path_string.split('.').collect();

    // Step 2. Assert: identifiers is not empty.
    let Some(last) = identifiers.pop() else {
        return Ok(false);
    };

    // Step 3. Let last be the last item of identifiers and remove it from the list.
    // Done by `pop()` above.

    rooted!(&in(cx) let mut current_value = *value);

    // Step 4. For each remaining identifier of identifiers:
    for identifier in identifiers {
        // Step 4.1 Assert: value is an Object or an Array.
        if !current_value.is_object() {
            return Ok(false);
        }

        rooted!(&in(cx) let current_object = current_value.to_object());
        let identifier_name =
            CString::new(identifier).expect("Failed to convert key path identifier to CString");

        // Step 4.2 Let hop be ! HasOwnProperty(value, identifier).
        let hop = has_own_property(cx, current_object.handle(), identifier_name.as_c_str())
            .map_err(|_| Error::JSFailed)?;

        // Step 4.3 If hop is false, then:
        if !hop {
            // Step 4.3.1 Let o be a new Object created as if by the expression ({}).
            rooted!(&in(cx) let o = unsafe { JS_NewObject(cx, ptr::null()) });
            rooted!(&in(cx) let mut o_value = UndefinedValue());
            o.safe_to_jsval(cx, o_value.handle_mut());

            // Step 4.3.2 Let status be CreateDataProperty(value, identifier, o).
            define_dictionary_property(
                cx,
                current_object.handle(),
                identifier_name.as_c_str(),
                o_value.handle(),
            )
            .map_err(|_| Error::JSFailed)?;

            // Step 4.3.3 Assert: status is true.
        }

        // Step 4.3 Let value be ! Get(value, identifier).
        get_property_jsval(
            cx,
            current_object.handle(),
            identifier_name.as_c_str(),
            current_value.handle_mut(),
        )?;

        // Step 5 "Assert: value is an Object or an Array."
        if !current_value.is_object() {
            return Ok(false);
        }
    }

    // Step 6. Let keyValue be the result of converting a key to a value with key.
    rooted!(&in(cx) let mut key_value = UndefinedValue());
    key_type_to_jsval(cx, key, key_value.handle_mut());

    // `current_value` is the parent object where `last` will be defined.
    if !current_value.is_object() {
        return Ok(false);
    }
    rooted!(&in(cx) let parent_object = current_value.to_object());
    let last_name = CString::new(last).expect("Failed to convert final key path identifier");

    // Step 7. Let status be CreateDataProperty(value, last, keyValue).
    define_dictionary_property(
        cx,
        parent_object.handle(),
        last_name.as_c_str(),
        key_value.handle(),
    )
    .map_err(|_| Error::JSFailed)?;

    // Step 8. Assert: status is true.
    // The JS_DefineProperty success check above enforces this assertion.
    // "NOTE: Assertions can be made in the above steps because this algorithm is only applied to values that are the output of StructuredDeserialize, and the steps to check that a key could be injected into a value have been run."
    Ok(true)
}

/// <https://www.w3.org/TR/IndexedDB-3/#extract-a-key-from-a-value-using-a-key-path>
pub(crate) fn extract_key(
    cx: &mut JSContext,
    value: HandleValue,
    key_path: &KeyPath,
    multi_entry: Option<bool>,
) -> Result<ExtractionResult, Error> {
    // Step 1. Let r be the result of running the steps to evaluate a key path on a value with
    // value and keyPath. Rethrow any exceptions.
    // Step 2. If r is failure, return failure.
    rooted!(&in(cx) let mut r = UndefinedValue());
    if let EvaluationResult::Failure =
        evaluate_key_path_on_value(cx, value, key_path, r.handle_mut())?
    {
        return Ok(ExtractionResult::Failure);
    }

    // Step 3. Let key be the result of running the steps to convert a value to a key with r if the
    // multiEntry flag is unset, and the result of running the steps to convert a value to a
    // multiEntry key with r otherwise. Rethrow any exceptions.
    let key = match multi_entry {
        Some(true) => {
            // TODO: implement convert_value_to_multientry_key
            unimplemented!("multiEntry keys are not yet supported");
        },
        _ => match convert_value_to_key(cx, r.handle(), None)? {
            ConversionResult::Valid(key) => key,
            // Step 4. If key is invalid, return invalid.
            ConversionResult::Invalid => return Ok(ExtractionResult::Invalid),
        },
    };

    // Step 5. Return key.
    Ok(ExtractionResult::Key(key))
}
