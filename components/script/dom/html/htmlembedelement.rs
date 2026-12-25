/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix};
use js::rust::HandleObject;

use crate::dom::bindings::codegen::Bindings::HTMLEmbedElementBinding::HTMLEmbedElementMethods;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::{DOMString, USVString};
use crate::dom::document::Document;
use crate::dom::html::htmlelement::HTMLElement;
use crate::dom::node::Node;

#[dom_struct]
pub(crate) struct HTMLEmbedElement {
    htmlelement: HTMLElement,
}

impl HTMLEmbedElementMethods<crate::DomTypeHolder> for HTMLEmbedElement {
    make_getter!(Align, "align");
    make_setter!(SetAlign, "align");
    make_url_getter!(Src, "src");
    make_url_setter!(SetSrc, "src");
    make_getter!(Type, "type");
    make_setter!(SetType, "type");
    make_getter!(Width, "width");
    make_setter!(SetWidth, "width");
    make_getter!(Height, "height");
    make_setter!(SetHeight, "height");
    make_getter!(Name, "name");
    make_atomic_setter!(SetName, "name");
}

impl HTMLEmbedElement {
    fn new_inherited(
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> HTMLEmbedElement {
        HTMLEmbedElement {
            htmlelement: HTMLElement::new_inherited(local_name, prefix, document),
        }
    }

    pub(crate) fn new(
        cx: &mut js::context::JSContext,
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
    ) -> DomRoot<HTMLEmbedElement> {
        Node::reflect_node_with_proto(
            cx,
            Box::new(HTMLEmbedElement::new_inherited(
                local_name, prefix, document,
            )),
            document,
            proto,
        )
    }
}
