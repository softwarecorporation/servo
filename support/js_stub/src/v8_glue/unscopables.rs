/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use super::{lookup_object, set_pending_exception, with_scope};
use crate::jsapi;
use rusty_v8 as v8;
use std::ffi::CStr;

/// Defines WebIDL's unscopables object using the generated interface's member names.
pub fn define_unscopables(prototype: *mut jsapi::JSObject, names: &[&CStr]) -> bool {
    if names.is_empty() {
        return true;
    }
    let Some(prototype) = lookup_object(prototype) else {
        return false;
    };
    with_scope(|hs| {
        v8::tc_scope!(scope, hs);
        let result = (|| {
            let prototype = v8::Local::new(scope, prototype);
            let unscopables = v8::Object::new(scope);
            let null = v8::null(scope);
            if unscopables.set_prototype(scope, null.into()) != Some(true) {
                return false;
            }
            let value = v8::Boolean::new(scope, true);
            for name in names {
                let Some(key) = v8::String::new_from_utf8(
                    scope,
                    name.to_bytes(),
                    v8::NewStringType::Internalized,
                ) else {
                    return false;
                };
                if unscopables.create_data_property(scope, key.into(), value.into()) != Some(true) {
                    return false;
                }
            }
            let symbol = v8::Symbol::get_unscopables(scope);
            prototype.define_own_property(
                scope,
                symbol.into(),
                unscopables.into(),
                v8::PropertyAttribute::READ_ONLY | v8::PropertyAttribute::DONT_ENUM,
            ) == Some(true)
        })();
        if let Some(error) = scope.exception() {
            set_pending_exception(crate::bindings_bridge::v8_to_jsval(scope, error));
            return false;
        }
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v8_glue::{
        create_dom_global, evaluate_script, evaluate_to_string, js_new_object, set_property,
    };
    use std::ptr;

    fn expose_prototype() -> *mut jsapi::JSObject {
        let global = create_dom_global(ptr::null_mut(), ptr::null(), ptr::null_mut());
        let prototype = js_new_object();
        assert!(set_property(
            global,
            "prototype",
            jsapi::JSVal::from_object(prototype)
        ));
        prototype
    }

    #[test]
    fn defines_symbol_and_webidl_property_descriptors() {
        let prototype = expose_prototype();
        assert!(define_unscopables(prototype, &[c"remove", c"__proto__"]));
        assert_eq!(
            evaluate_to_string(
                r#"(() => {
                    const d = Object.getOwnPropertyDescriptor(prototype, Symbol.unscopables);
                    const u = d.value;
                    const m = Object.getOwnPropertyDescriptor(u, 'remove');
                    return !d.writable && !d.enumerable && d.configurable &&
                        Object.getPrototypeOf(u) === null && m.value === true &&
                        m.writable && m.enumerable && m.configurable &&
                        u.__proto__ === true && u.toString === undefined &&
                        !Object.hasOwn(prototype, '@@unscopables') &&
                        Reflect.ownKeys(u).join(',') === 'remove,__proto__';
                })()"#,
            )
            .as_deref(),
            Some("true"),
        );
    }

    #[test]
    fn native_symbol_controls_with_scope_lookup_and_can_be_deleted() {
        let prototype = expose_prototype();
        assert!(define_unscopables(prototype, &[c"remove"]));
        assert!(evaluate_script(
            "prototype.remove = 'method'; prototype.keep = 'visible';"
        ));
        assert_eq!(
            evaluate_to_string(
                r#"(() => {
                    const object = Object.create(prototype);
                    const remove = 'outer';
                    let hidden, visible;
                    with (object) { hidden = remove; visible = keep; }
                    if (hidden !== 'outer' || visible !== 'visible' || object.remove !== 'method')
                        return false;
                    prototype[Symbol.unscopables].remove = false;
                    with (object) { hidden = remove; }
                    return hidden === 'method' && delete prototype[Symbol.unscopables] &&
                        !Object.hasOwn(prototype, Symbol.unscopables);
                })()"#,
            )
            .as_deref(),
            Some("true"),
        );
    }

    #[test]
    fn empty_member_list_does_not_define_a_symbol() {
        let prototype = expose_prototype();
        assert!(define_unscopables(prototype, &[]));
        assert_eq!(
            evaluate_to_string("Object.hasOwn(prototype, Symbol.unscopables)").as_deref(),
            Some("false"),
        );
    }
}
