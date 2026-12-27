/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use itertools::Itertools;
use js::context::JSContext;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::HTMLInputElementBinding::HTMLInputElementMethods;

use crate::dom::bindings::str::{DOMString, FromInputValueString};
use crate::dom::htmlinputelement::text_input_widget::TextInputWidget;
use crate::dom::input_element::HTMLInputElement;
use crate::dom::input_element::input_type::SpecificInputType;

#[derive(Default, JSTraceable, MallocSizeOf, PartialEq)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct EmailInputType {
    text_input_widget: DomRefCell<TextInputWidget>,
}

impl SpecificInputType for EmailInputType {
    fn sanitize_value(&self, input: &HTMLInputElement, value: &mut DOMString) {
        value.strip_newlines();
        if !input.Multiple() {
            value.strip_leading_and_trailing_ascii_whitespace();
            return;
        }

        // Empty addresses are significant, including one after a trailing comma.
        let sanitized = if let Some(units) = value.wide_units() {
            let mut result = Vec::with_capacity(units.len());
            for (index, token) in units.split(|&unit| unit == 44).enumerate() {
                if index != 0 {
                    result.push(44);
                }
                result.extend_from_slice(DOMString::trim_ascii_units(token));
            }
            DOMString::from_owned_units(result)
        } else {
            DOMString::from(value.str().split(',').map(str::trim_ascii).join(","))
        };
        *value = sanitized;
    }

    /// <https://html.spec.whatwg.org/multipage/#email-state-(type=email):suffering-from-bad-input>
    /// <https://html.spec.whatwg.org/multipage/i#email-state-(type=email):suffering-from-bad-input-2>
    fn suffers_from_bad_input(&self, _value: &DOMString) -> bool {
        // TODO: Check for input that cannot be converted to punycode.
        // Currently we don't support conversion of email values to punycode
        // so always return false.
        false
    }

    /// <https://html.spec.whatwg.org/multipage/#e-mail-state-(type=email):suffering-from-a-type-mismatch>
    /// <https://html.spec.whatwg.org/multipage/#e-mail-state-(type=email):suffering-from-a-type-mismatch-2>
    fn suffers_from_type_mismatch(&self, input: &HTMLInputElement, value: &DOMString) -> bool {
        if input.Multiple() {
            !value.str().split(',').all(|string| string.is_valid_email_address_string())
        } else {
            !value.str().is_valid_email_address_string()
        }
    }

    fn update_shadow_tree(&self, cx: &mut JSContext, input: &HTMLInputElement) {
        self.text_input_widget
            .borrow()
            .update_shadow_tree(cx, input)
    }

    fn update_placeholder_contents(&self, cx: &mut JSContext, input: &HTMLInputElement) {
        self.text_input_widget
            .borrow()
            .update_placeholder_contents(cx, input)
    }
}
