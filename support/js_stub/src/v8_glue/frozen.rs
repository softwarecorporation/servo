/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use super::{lookup_object, set_pending_exception, with_scope};
use crate::jsapi;
use rusty_v8 as v8;

/// Freezes an object without consulting the page's `Object.freeze` property.
pub fn freeze_object(object: *mut jsapi::JSObject) -> bool {
    let Some(object) = lookup_object(object) else {
        return false;
    };
    with_scope(|hs| {
        v8::tc_scope!(scope, hs);
        let object = v8::Local::new(scope, object);
        let result = object.set_integrity_level(scope, v8::IntegrityLevel::Frozen);
        if let Some(error) = scope.exception() {
            set_pending_exception(crate::bindings_bridge::v8_to_jsval(scope, error));
            return false;
        }
        result == Some(true)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v8_glue::{
        create_dom_global, evaluate_script, evaluate_script_value, evaluate_to_string,
        take_pending_exception,
    };
    use std::ptr;

    #[test]
    fn freezes_empty_and_nonempty_arrays_without_calling_page_code() {
        create_dom_global(ptr::null_mut(), ptr::null(), ptr::null_mut());
        assert!(evaluate_script(
            "Object.freeze = () => { throw new Error('page freeze must not run'); };"
        ));
        for source in ["globalThis.array = []", "globalThis.array = [{}]"] {
            let array = evaluate_script_value(source).unwrap();
            assert!(freeze_object(array.to_object()));
            assert_eq!(
                evaluate_to_string(
                    r#"(() => {
                        'use strict';
                        const length = array.length;
                        const item = array[0];
                        const throwsTypeError = fn => {
                            try { fn(); } catch (error) { return error instanceof TypeError; }
                            return false;
                        };
                        if (!Object.isFrozen(array) || Object.isExtensible(array) ||
                            !throwsTypeError(() => array.push({})) ||
                            !throwsTypeError(() => { array[0] = {}; }) ||
                            !throwsTypeError(() => { array.length = length + 1; }) ||
                            !throwsTypeError(() => { array.extra = true; }))
                            return false;
                        if (length) {
                            const descriptor = Object.getOwnPropertyDescriptor(array, '0');
                            if (descriptor.writable || descriptor.configurable ||
                                !throwsTypeError(() => { delete array[0]; }))
                                return false;
                            item.mutable = true;
                            if (!item.mutable) return false;
                        }
                        return array.length === length && array[0] === item &&
                            !Object.getOwnPropertyDescriptor(array, 'length').writable;
                    })()"#,
                )
                .as_deref(),
                Some("true"),
            );
            assert!(freeze_object(array.to_object()));
        }
    }

    #[test]
    fn preserves_exceptions_from_integrity_level_changes() {
        create_dom_global(ptr::null_mut(), ptr::null(), ptr::null_mut());
        let object =
            evaluate_script_value("new Proxy({}, { preventExtensions() { throw 42; } })").unwrap();
        assert!(!freeze_object(object.to_object()));
        assert_eq!(take_pending_exception().unwrap().to_int32(), 42);
    }
}
