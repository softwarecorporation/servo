/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use html5ever::{local_name, ns};
use style::str::split_html_space_chars;

use crate::dom::bindings::str::DOMString;
use crate::dom::element::Element;

/// The IDL-exposed value, not the effective autofill field name inherited from a form.
/// <https://html.spec.whatwg.org/multipage/#autofill-processing-model>
pub(crate) fn autocomplete(element: &Element, anchor_mantle: bool) -> DOMString {
    element
        .with_attribute(&ns!(), &local_name!("autocomplete"), |attr| {
            serialize_autocomplete(&attr.value(), anchor_mantle).into()
        })
        .unwrap_or_default()
}

fn serialize_autocomplete(value: &str, anchor_mantle: bool) -> String {
    let lowercase = value.to_ascii_lowercase();
    // Section, address, contact, field and credential are the longest valid sequence.
    let tokens: Vec<_> = split_html_space_chars(&lowercase).take(6).collect();
    let Some((&field, mut remaining)) = tokens.split_last() else {
        return String::new();
    };

    if matches!(field, "on" | "off") {
        return if remaining.is_empty() && !anchor_mantle {
            field.to_owned()
        } else {
            String::new()
        };
    }

    let field = if field == "webauthn" {
        // The processing model accepts a credential token alone, too.
        let Some((&field, rest)) = remaining.split_last() else {
            return field.to_owned();
        };
        remaining = rest;
        field
    } else {
        field
    };

    let contact = match field {
        "tel" | "tel-country-code" | "tel-national" | "tel-area-code" | "tel-local"
        | "tel-local-prefix" | "tel-local-suffix" | "tel-extension" | "email" | "impp" => true,
        "name"
        | "honorific-prefix"
        | "given-name"
        | "additional-name"
        | "family-name"
        | "honorific-suffix"
        | "nickname"
        | "organization-title"
        | "username"
        | "new-password"
        | "current-password"
        | "one-time-code"
        | "organization"
        | "street-address"
        | "address-line1"
        | "address-line2"
        | "address-line3"
        | "address-level4"
        | "address-level3"
        | "address-level2"
        | "address-level1"
        | "country"
        | "country-name"
        | "postal-code"
        | "cc-name"
        | "cc-given-name"
        | "cc-additional-name"
        | "cc-family-name"
        | "cc-number"
        | "cc-exp"
        | "cc-exp-month"
        | "cc-exp-year"
        | "cc-csc"
        | "cc-type"
        | "transaction-currency"
        | "transaction-amount"
        | "language"
        | "bday"
        | "bday-day"
        | "bday-month"
        | "bday-year"
        | "sex"
        | "url"
        | "photo" => false,
        _ => return String::new(),
    };

    if contact
        && matches!(
            remaining.last(),
            Some(&"home" | &"work" | &"mobile" | &"fax" | &"pager")
        )
    {
        remaining = &remaining[..remaining.len() - 1];
    }
    if matches!(remaining.last(), Some(&"shipping" | &"billing")) {
        remaining = &remaining[..remaining.len() - 1];
    }

    // Consuming every prefix enforces order, uniqueness, and the category's token limit.
    match remaining {
        [] => tokens.join(" "),
        [section] if section.starts_with("section-") => tokens.join(" "),
        _ => String::new(),
    }
}
