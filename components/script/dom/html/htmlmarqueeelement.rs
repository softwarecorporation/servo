/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix, ns};
use js::context::JSContext;
use js::rust::HandleObject;
use style::attr::parse_unsigned_integer;

use crate::dom::bindings::codegen::Bindings::HTMLMarqueeElementBinding::HTMLMarqueeElementMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::html::htmlelement::HTMLElement;
use crate::dom::node::Node;
use crate::dom::values::UNSIGNED_LONG_MAX;

const DEFAULT_SCROLL_AMOUNT: u32 = 6;
const DEFAULT_SCROLL_DELAY: u32 = 85;

#[dom_struct]
pub(crate) struct HTMLMarqueeElement {
    htmlelement: HTMLElement,
}

impl HTMLMarqueeElement {
    fn new_inherited(local_name: LocalName, prefix: Option<Prefix>, document: &Document) -> Self {
        Self {
            htmlelement: HTMLElement::new_inherited(local_name, prefix, document),
        }
    }

    pub(crate) fn new(
        cx: &mut js::context::JSContext,
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
    ) -> DomRoot<Self> {
        Node::reflect_node_with_proto(
            cx,
            Box::new(Self::new_inherited(local_name, prefix, document)),
            document,
            proto,
        )
    }
}

// https://html.spec.whatwg.org/multipage/obsolete.html#the-marquee-element
impl HTMLMarqueeElementMethods<crate::DomTypeHolder> for HTMLMarqueeElement {
    make_getter!(BgColor, "bgcolor");
    make_setter!(SetBgColor, "bgcolor");
    make_getter!(Height, "height");
    make_setter!(SetHeight, "height");
    make_getter!(Width, "width");
    make_setter!(SetWidth, "width");

    // Parse the content string, including values supplied by markup or setAttribute().
    make_dimension_uint_getter!(Hspace, "hspace");
    make_uint_setter!(SetHspace, "hspace");
    make_dimension_uint_getter!(Vspace, "vspace");
    make_uint_setter!(SetVspace, "vspace");
    make_dimension_uint_getter!(ScrollDelay, "scrolldelay", DEFAULT_SCROLL_DELAY);
    make_uint_setter!(SetScrollDelay, "scrolldelay", DEFAULT_SCROLL_DELAY);

    // Neither scrollamount nor truespeed is a static html5ever local name.
    fn ScrollAmount(&self) -> u32 {
        self.upcast::<Element>()
            .with_attribute(&ns!(), &LocalName::from("scrollamount"), |attr| {
                parse_unsigned_integer(attr.value().chars()).ok()
            })
            .flatten()
            .filter(|&value| value <= UNSIGNED_LONG_MAX)
            .unwrap_or(DEFAULT_SCROLL_AMOUNT)
    }

    fn SetScrollAmount(&self, cx: &mut JSContext, value: u32) {
        let value = if value > UNSIGNED_LONG_MAX {
            DEFAULT_SCROLL_AMOUNT
        } else {
            value
        };
        self.upcast::<Element>()
            .set_attribute(cx, &LocalName::from("scrollamount"), value.into());
    }

    fn TrueSpeed(&self) -> bool {
        self.upcast::<Element>()
            .has_attribute(&LocalName::from("truespeed"))
    }

    fn SetTrueSpeed(&self, cx: &mut JSContext, value: bool) {
        // Setting true must also replace a nonempty attribute with the empty string.
        self.upcast::<Element>().set_nullable_string_attribute(
            cx,
            &LocalName::from("truespeed"),
            value.then(DOMString::new),
        );
    }
}
