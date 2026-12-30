/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix, local_name, ns};
use js::context::JSContext;
use js::rust::HandleObject;
use style::attr::AttrValue;
use stylo_atoms::Atom;

use crate::dom::activation::Activatable;
use crate::dom::bindings::codegen::Bindings::SVGAElementBinding::SVGAElementMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::document::Document;
use crate::dom::domtokenlist::DOMTokenList;
use crate::dom::element::Element;
use crate::dom::event::Event;
use crate::dom::eventtarget::EventTarget;
use crate::dom::node::Node;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::svg::svganimatedstring::SVGAnimatedString;
use crate::dom::svg::svggraphicselement::SVGGraphicsElement;
use crate::links::{LinkRelations, follow_hyperlink};

#[dom_struct]
pub(crate) struct SVGAElement {
    svggraphicselement: SVGGraphicsElement,
    href: MutNullableDom<SVGAnimatedString>,
    target: MutNullableDom<SVGAnimatedString>,
    rel_list: MutNullableDom<DOMTokenList>,
}

impl SVGAElement {
    fn new_inherited(
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGAElement {
        SVGAElement {
            svggraphicselement: SVGGraphicsElement::new_inherited(local_name, prefix, document),
            href: Default::default(),
            target: Default::default(),
            rel_list: Default::default(),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
    ) -> DomRoot<SVGAElement> {
        Node::reflect_node_with_proto(
            cx,
            Box::new(SVGAElement::new_inherited(local_name, prefix, document)),
            document,
            proto,
        )
    }
}

impl VirtualMethods for SVGAElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<SVGGraphicsElement>() as &dyn VirtualMethods)
    }

    fn parse_plain_attribute(&self, name: &LocalName, value: DOMString) -> AttrValue {
        match name {
            &local_name!("rel") => AttrValue::from_serialized_tokenlist(value.into()),
            _ => self
                .super_type()
                .unwrap()
                .parse_plain_attribute(name, value),
        }
    }
}

impl SVGAElementMethods<crate::DomTypeHolder> for SVGAElement {
    fn Href(&self, cx: &mut JSContext) -> DomRoot<SVGAnimatedString> {
        self.href
            .or_init(|| SVGAnimatedString::new(cx, self.upcast()))
    }

    fn Target(&self, cx: &mut JSContext) -> DomRoot<SVGAnimatedString> {
        self.target
            .or_init(|| SVGAnimatedString::for_attribute(cx, self.upcast(), local_name!("target")))
    }

    make_getter!(Hreflang, "hreflang");
    make_setter!(SetHreflang, "hreflang");
    make_getter!(Type, "type");
    make_setter!(SetType, "type");

    // https://svgwg.org/svg2-draft/linking.html#__svg__SVGAElement__rel
    make_getter!(Rel, "rel");

    /// <https://svgwg.org/svg2-draft/linking.html#__svg__SVGAElement__rel>
    fn SetRel(&self, cx: &mut JSContext, rel: DOMString) {
        self.upcast::<Element>()
            .set_tokenlist_attribute(cx, &local_name!("rel"), rel);
    }

    /// <https://svgwg.org/svg2-draft/linking.html#__svg__SVGAElement__relList>
    fn RelList(&self, cx: &mut JSContext) -> DomRoot<DOMTokenList> {
        self.rel_list.or_init(|| {
            DOMTokenList::new(
                cx,
                self.upcast(),
                &local_name!("rel"),
                Some(vec![
                    Atom::from("noopener"),
                    Atom::from("noreferrer"),
                    Atom::from("opener"),
                ]),
            )
        })
    }
}

impl Activatable for SVGAElement {
    fn as_element(&self) -> &Element {
        self.upcast()
    }

    fn is_instance_activatable(&self) -> bool {
        let element = self.as_element();
        element.has_attribute(&local_name!("href")) ||
            element.with_attribute(&ns!(xlink), &local_name!("href"), |_| ()).is_some()
    }

    /// <https://svgwg.org/svg2-draft/linking.html#AElement>
    fn activation_behavior(&self, cx: &mut JSContext, _event: &Event, _target: &EventTarget) {
        let element = self.as_element();
        follow_hyperlink(cx, element, LinkRelations::for_element(element), None);
    }
}
