/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use html5ever::{LocalName, local_name, ns};
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_cx};

use crate::dom::bindings::codegen::Bindings::SVGAnimatedStringBinding::SVGAnimatedStringMethods;
use crate::dom::bindings::codegen::UnionTypes::{
    StringOrTrustedScriptURL,
    TrustedHTMLOrTrustedScriptOrTrustedScriptURLOrString as TrustedTypeOrString,
};
use crate::dom::bindings::error::ErrorResult;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::element::Element;
use crate::dom::node::NodeTraits;
use crate::dom::trustedtypes::trustedtypepolicyfactory::TrustedTypePolicyFactory;

/// A live attribute reflection. Animation currently leaves animVal equal to baseVal.
#[dom_struct]
pub(crate) struct SVGAnimatedString {
    reflector_: Reflector,
    element: Dom<Element>,
    #[no_trace]
    name: LocalName,
}

impl SVGAnimatedString {
    pub(crate) fn new(cx: &mut JSContext, element: &Element) -> DomRoot<Self> {
        Self::for_attribute(cx, element, local_name!("href"))
    }

    pub(super) fn for_attribute(
        cx: &mut JSContext,
        element: &Element,
        name: LocalName,
    ) -> DomRoot<Self> {
        reflect_dom_object_with_cx(
            Box::new(Self {
                reflector_: Reflector::new(),
                element: Dom::from_ref(element),
                name,
            }),
            &*element.owner_window(),
            cx,
        )
    }

    pub(crate) fn href_value(element: &Element) -> Option<String> {
        element
            .get_attribute_string_value(&local_name!("href"))
            .or_else(|| {
                element.get_attribute_string_value_with_namespace(&ns!(xlink), &local_name!("href"))
            })
    }

    fn value(&self) -> DOMString {
        if self.name == local_name!("href") {
            Self::href_value(&self.element).unwrap_or_default().into()
        } else {
            self.element.get_string_attribute(&self.name)
        }
    }
}

impl SVGAnimatedStringMethods<crate::DomTypeHolder> for SVGAnimatedString {
    fn BaseVal(&self) -> StringOrTrustedScriptURL {
        StringOrTrustedScriptURL::String(self.value())
    }

    fn SetBaseVal(&self, cx: &mut JSContext, value: StringOrTrustedScriptURL) -> ErrorResult {
        let value = match value {
            StringOrTrustedScriptURL::String(value) => TrustedTypeOrString::String(value),
            StringOrTrustedScriptURL::TrustedScriptURL(value) => {
                TrustedTypeOrString::TrustedScriptURL(value)
            },
        };
        // Both href namespaces use the same SVGScriptElement TrustedScriptURL sink.
        let value = TrustedTypePolicyFactory::get_trusted_types_compliant_attribute_value(
            cx,
            self.element.namespace(),
            self.element.local_name(),
            &self.name,
            None,
            value,
            &self.element.owner_global(),
        )?;

        // A default Trusted Types policy can mutate attributes, so select the namespace now.
        let name = self.name.clone();
        let namespace = if name == local_name!("href")
            && self.element.with_attribute(&ns!(), &name, |_| ()).is_none()
            && self
                .element
                .with_attribute(&ns!(xlink), &name, |_| ())
                .is_some()
        {
            ns!(xlink)
        } else {
            ns!()
        };
        let value = self.element.parse_attribute(&namespace, &name, value);
        // The namespace-aware path also preserves an existing attribute's prefix.
        self.element
            .set_attribute_with_namespace(cx, name.clone(), value, name, namespace, None);
        Ok(())
    }

    fn AnimVal(&self) -> DOMString {
        self.value()
    }
}
