// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix};
use js::context::JSContext;
use js::rust::HandleObject;

use crate::dom::bindings::codegen::Bindings::HTMLLegendElementBinding::HTMLLegendElementMethods;
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::html::htmlelement::HTMLElement;
use crate::dom::html::htmlfieldsetelement::HTMLFieldSetElement;
use crate::dom::html::htmlformelement::{FormControl, HTMLFormElement};
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{BindContext, MoveContext, Node, UnbindContext};

#[dom_struct]
pub(crate) struct HTMLLegendElement {
    htmlelement: HTMLElement,
    form_owner: MutNullableDom<HTMLFormElement>,
}

impl HTMLLegendElement {
    fn update_first_legend(cx: &mut JSContext, parent: &Node) {
        if parent.is::<HTMLFieldSetElement>() && parent.downcast::<Element>().unwrap().disabled_state() &&
            let Some(first) = parent.children().find(|child| child.is::<Self>())
        {
            HTMLFieldSetElement::update_disabled_subtree(cx, &first, false);
        }
    }

    fn disable_displaced_legend(&self, cx: &mut JSContext, parent: &Node) {
        let node = self.upcast::<Node>();
        if parent.is::<HTMLFieldSetElement>() && parent.downcast::<Element>().unwrap().disabled_state() &&
            parent.children().find(|child| child.is::<Self>()).as_deref() == Some(node) &&
            let Some(next) = node.following_siblings().find(|child| child.is::<Self>())
        {
            HTMLFieldSetElement::update_disabled_subtree(cx, &next, true);
        }
    }

    fn new_inherited(
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> HTMLLegendElement {
        HTMLLegendElement {
            htmlelement: HTMLElement::new_inherited(local_name, prefix, document),
            form_owner: Default::default(),
        }
    }

    pub(crate) fn new(
        cx: &mut js::context::JSContext,
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
    ) -> DomRoot<HTMLLegendElement> {
        Node::reflect_node_with_proto(
            cx,
            Box::new(HTMLLegendElement::new_inherited(
                local_name, prefix, document,
            )),
            document,
            proto,
        )
    }
}

impl VirtualMethods for HTMLLegendElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<HTMLElement>() as &dyn VirtualMethods)
    }

    fn bind_to_tree(&self, cx: &mut JSContext, context: &BindContext) {
        if let Some(s) = self.super_type() {
            s.bind_to_tree(cx, context);
        }

        self.disable_displaced_legend(cx, context.parent);
    }

    fn moving_steps(&self, cx: &mut JSContext, context: &MoveContext) {
        self.super_type().unwrap().moving_steps(cx, context);
        if let Some(old_parent) = context.old_parent {
            Self::update_first_legend(cx, old_parent);
            let node = self.upcast::<Node>();
            if let Some(parent) = node.GetParentNode() {
                self.disable_displaced_legend(cx, &parent);
            }
            HTMLFieldSetElement::update_disabled_subtree(cx, node, false);
        }
    }

    fn unbind_from_tree(&self, cx: &mut JSContext, context: &UnbindContext) {
        self.super_type().unwrap().unbind_from_tree(cx, context);

        let node = self.upcast::<Node>();
        if !node.has_parent() {
            Self::update_first_legend(cx, context.parent);
        }
    }
}

impl HTMLLegendElementMethods<crate::DomTypeHolder> for HTMLLegendElement {
    make_getter!(Align, "align");
    make_setter!(SetAlign, "align");

    /// <https://html.spec.whatwg.org/multipage/#dom-legend-form>
    fn GetForm(&self) -> Option<DomRoot<HTMLFormElement>> {
        let parent = self.upcast::<Node>().GetParentElement()?;
        if parent.is::<HTMLFieldSetElement>() {
            return self.form_owner();
        }
        None
    }
}

impl FormControl for HTMLLegendElement {
    fn form_owner(&self) -> Option<DomRoot<HTMLFormElement>> {
        self.form_owner.get()
    }

    fn set_form_owner(&self, _: &mut JSContext, form: Option<&HTMLFormElement>) {
        self.form_owner.set(form);
    }

    fn to_element(&self) -> &Element {
        self.upcast::<Element>()
    }
}
