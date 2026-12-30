/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix};
use js::context::JSContext;
use js::rust::HandleObject;

use crate::dom::bindings::codegen::Bindings::HTMLTitleElementBinding::HTMLTitleElementMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::document::Document;
use crate::dom::element::ElementCreator;
use crate::dom::html::htmlelement::HTMLElement;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{BindContext, ChildrenMutation, Node, UnbindContext};

#[dom_struct]
pub(crate) struct HTMLTitleElement {
    htmlelement: HTMLElement,
    parser_open: Cell<bool>,
}

impl HTMLTitleElement {
    fn new_inherited(
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        creator: ElementCreator,
    ) -> HTMLTitleElement {
        HTMLTitleElement {
            htmlelement: HTMLElement::new_inherited(local_name, prefix, document),
            parser_open: Cell::new(creator.is_parser_created()),
        }
    }

    pub(crate) fn new(
        cx: &mut js::context::JSContext,
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
        creator: ElementCreator,
    ) -> DomRoot<HTMLTitleElement> {
        Node::reflect_node_with_proto(
            cx,
            Box::new(HTMLTitleElement::new_inherited(
                local_name, prefix, document, creator,
            )),
            document,
            proto,
        )
    }

    pub(crate) fn notify_title_changed(&self) {
        let node = self.upcast::<Node>();
        if !self.parser_open.get() && node.is_in_a_document_tree() {
            node.owner_doc().html_title_changed(Some(self));
        }
    }
}

impl HTMLTitleElementMethods<crate::DomTypeHolder> for HTMLTitleElement {
    /// <https://html.spec.whatwg.org/multipage/#dom-title-text>
    fn Text(&self) -> DOMString {
        self.upcast::<Node>().child_text_content()
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-title-text>
    fn SetText(&self, cx: &mut JSContext, value: DOMString) {
        self.upcast::<Node>()
            .set_text_content_for_element(cx, Some(value))
    }
}

impl VirtualMethods for HTMLTitleElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<HTMLElement>() as &dyn VirtualMethods)
    }

    fn children_changed(&self, cx: &mut JSContext, mutation: &ChildrenMutation) {
        if let Some(s) = self.super_type() {
            s.children_changed(cx, mutation);
        }

        self.notify_title_changed();
    }

    fn bind_to_tree(&self, cx: &mut JSContext, context: &BindContext) {
        // Atomic moves into a connected shadow tree skip unbind_from_tree.
        if context.tree_connected || context.tree_is_in_a_document_tree {
            self.upcast::<Node>()
                .owner_doc()
                .invalidate_first_html_title_element();
        }
        if let Some(s) = self.super_type() {
            s.bind_to_tree(cx, context);
        }
        if context.tree_connected || context.tree_is_in_a_document_tree {
            self.upcast::<Node>().owner_doc().html_title_changed(None);
        }
    }

    fn unbind_from_tree(&self, cx: &mut JSContext, context: &UnbindContext) {
        if context.tree_is_in_a_document_tree {
            self.upcast::<Node>()
                .owner_doc()
                .invalidate_first_html_title_element();
        }
        if let Some(s) = self.super_type() {
            s.unbind_from_tree(cx, context);
        }
        if context.tree_is_in_a_document_tree {
            context.parent.owner_doc().html_title_changed(None);
        }
    }

    fn pop(&self, cx: &mut js::context::JSContext) {
        if let Some(s) = self.super_type() {
            s.pop(cx);
        }

        self.parser_open.set(false);

        // Initial notification of title change, once the full text
        // is available.
        self.notify_title_changed();
    }
}
