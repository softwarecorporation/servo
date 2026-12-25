/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix, ns};
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::str::DOMString;

use crate::dom::bindings::codegen::Bindings::MathMLElementBinding::MathMLElementMethods;
use crate::dom::bindings::root::{Dom, DomRoot, MutNullableDom};
use crate::dom::css::cssstyledeclaration::{CSSModificationAccess, CSSStyleOwner};
use crate::dom::css::cssstyleproperties::CSSStyleProperties;
use crate::dom::document::Document;
use crate::dom::domstringmap::DOMStringMap;
use crate::dom::element::Element;
use crate::dom::node::{Node, NodeTraits};

#[dom_struct]
pub(crate) struct MathMLElement {
    element: Element,
    style_decl: MutNullableDom<CSSStyleProperties>,
    dataset: MutNullableDom<DOMStringMap>,
}

impl MathMLElement {
    pub(crate) fn new(
        cx: &mut JSContext,
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
    ) -> DomRoot<Self> {
        let element = Self {
            element: Element::new_inherited(local_name, ns!(mathml), prefix, document),
            style_decl: Default::default(),
            dataset: Default::default(),
        };
        Node::reflect_node_with_proto(cx, Box::new(element), document, proto)
    }
}

impl MathMLElementMethods<crate::DomTypeHolder> for MathMLElement {
    /// <https://html.spec.whatwg.org/multipage/#dom-noncedelement-nonce>
    fn Nonce(&self) -> DOMString {
        self.element.nonce_value().into()
    }

    fn SetNonce(&self, _cx: &mut JSContext, value: DOMString) {
        self.element.update_nonce_internal_slot(value.into());
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-dataset>
    fn Dataset(&self, cx: &mut JSContext) -> DomRoot<DOMStringMap> {
        self.dataset
            .or_init(|| DOMStringMap::new(cx, &self.element))
    }

    /// <https://drafts.csswg.org/cssom/#dom-elementcssinlinestyle-style>
    fn Style(&self, cx: &mut JSContext) -> DomRoot<CSSStyleProperties> {
        self.style_decl.or_init(|| {
            CSSStyleProperties::new(
                cx,
                &self.owner_window(),
                CSSStyleOwner::Element(Dom::from_ref(&self.element)),
                None,
                CSSModificationAccess::ReadWrite,
            )
        })
    }
}
