/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix};
use js::context::JSContext;
use js::rust::HandleObject;

use crate::dom::bindings::codegen::Bindings::SVGStyleElementBinding::SVGStyleElementMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::css::styleblock::StyleBlock;
use crate::dom::css::stylesheet::StyleSheet;
use crate::dom::document::Document;
use crate::dom::element::ElementCreator;
use crate::dom::node::Node;
use crate::dom::svg::svgelement::SVGElement;

#[dom_struct]
pub(crate) struct SVGStyleElement {
    svgelement: SVGElement,
    block: StyleBlock,
}

impl SVGStyleElement {
    pub(crate) fn block(&self) -> &StyleBlock {
        &self.block
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
        creator: ElementCreator,
    ) -> DomRoot<Self> {
        Node::reflect_node_with_proto(
            cx,
            Box::new(Self {
                svgelement: SVGElement::new_inherited(local_name, prefix, document),
                block: StyleBlock::new(creator),
            }),
            document,
            proto,
        )
    }

    pub(crate) fn explicitly_render_blocking(&self) -> bool {
        // SVG style elements have no HTML blocking token list.
        false
    }
}

impl SVGStyleElementMethods<crate::DomTypeHolder> for SVGStyleElement {
    make_getter!(Type, "type");
    make_setter!(SetType, "type");
    make_getter!(Media, "media");
    make_setter!(SetMedia, "media");
    make_getter!(Title, "title");
    make_setter!(SetTitle, "title");

    fn GetSheet(&self) -> Option<DomRoot<StyleSheet>> {
        self.block
            .get_cssom_stylesheet(self.upcast())
            .map(DomRoot::upcast)
    }

    fn Disabled(&self) -> bool {
        self.block
            .get_cssom_stylesheet(self.upcast())
            .is_some_and(|sheet| sheet.disabled())
    }

    fn SetDisabled(&self, _cx: &mut JSContext, value: bool) {
        if let Some(sheet) = self.block.get_cssom_stylesheet(self.upcast()) {
            sheet.set_disabled(value);
        }
    }
}
