/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, Ref};

use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix, QualName, local_name, ns};
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::cell::DomRefCell;
use stylo_dom::ElementState;

use crate::dom::bindings::codegen::Bindings::HTMLProgressElementBinding::HTMLProgressElementMethods;
use crate::dom::bindings::codegen::Bindings::NodeBinding::Node_Binding::NodeMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::root::{Dom, DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::document::Document;
use crate::dom::element::attributes::storage::AttrRef;
use crate::dom::element::{AttributeMutation, CustomElementCreationMode, Element, ElementCreator};
use crate::dom::html::htmlelement::HTMLElement;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{BindContext, Node, NodeTraits};
use crate::dom::nodelist::NodeList;
use crate::script_runtime::CanGc;

#[dom_struct]
pub(crate) struct HTMLProgressElement {
    htmlelement: HTMLElement,
    labels_node_list: MutNullableDom<NodeList>,
    shadow_tree: DomRefCell<Option<ShadowTree>>,
}

/// Holds handles to all slots in the UA shadow tree
#[derive(Clone, JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct ShadowTree {
    progress_bar: Dom<Element>,
    position: Cell<Option<f64>>,
}

impl HTMLProgressElement {
    fn new_inherited(
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> HTMLProgressElement {
        HTMLProgressElement {
            htmlelement: HTMLElement::new_inherited_with_state(
                ElementState::INDETERMINATE,
                local_name,
                prefix,
                document,
            ),
            labels_node_list: MutNullableDom::new(None),
            shadow_tree: Default::default(),
        }
    }

    pub(crate) fn new(
        cx: &mut js::context::JSContext,
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
    ) -> DomRoot<HTMLProgressElement> {
        Node::reflect_node_with_proto(
            cx,
            Box::new(HTMLProgressElement::new_inherited(
                local_name, prefix, document,
            )),
            document,
            proto,
        )
    }

    fn create_shadow_tree(&self, cx: &mut JSContext) {
        let document = self.owner_document();
        let root = self.upcast::<Element>().attach_ua_shadow_root(cx, true);

        let progress_bar = Element::create(
            cx,
            QualName::new(None, ns!(html), local_name!("div")),
            None,
            &document,
            ElementCreator::ScriptCreated,
            CustomElementCreationMode::Asynchronous,
            None,
        );

        root.upcast::<Node>()
            .AppendChild(cx, progress_bar.upcast::<Node>())
            .unwrap();

        let _ = self.shadow_tree.borrow_mut().insert(ShadowTree {
            progress_bar: progress_bar.as_traced(),
            position: Cell::new(None),
        });
        self.upcast::<Node>()
            .dirty(crate::dom::node::NodeDamage::Other);
    }

    fn shadow_tree(&self, cx: &mut JSContext) -> Ref<'_, ShadowTree> {
        if !self.upcast::<Element>().is_shadow_host() {
            self.create_shadow_tree(cx);
        }

        Ref::filter_map(self.shadow_tree.borrow(), Option::as_ref)
            .ok()
            .expect("UA shadow tree was not created")
    }

    fn value_for_max(&self, max: f64) -> f64 {
        self.upcast::<Element>()
            .get_float_attribute(&local_name!("value"))
            .unwrap_or(0.0)
            .clamp(0.0, max)
    }

    fn update_state(&self, cx: &mut JSContext) {
        let element = self.upcast::<Element>();
        element.set_state(
            ElementState::INDETERMINATE,
            !element.has_attribute(&local_name!("value")),
        );
        if !element.is_connected() {
            return;
        }
        let shadow_tree = self.shadow_tree(cx);
        let position = self.Position().max(0.0);
        if let Some(previous) = shadow_tree.position.replace(Some(position)) {
            if previous != position {
                shadow_tree.progress_bar.set_fill_width(cx, position);
            }
            return;
        }
        let style = format!(
            "width:{}%;height:100%;background-color:#7a3",
            position * 100.0
        );

        shadow_tree
            .progress_bar
            .set_string_attribute(cx, &local_name!("style"), style.into());
    }
}

impl HTMLProgressElementMethods<crate::DomTypeHolder> for HTMLProgressElement {
    // https://html.spec.whatwg.org/multipage/#dom-lfe-labels
    make_labels_getter!(Labels, labels_node_list);

    /// <https://html.spec.whatwg.org/multipage/#dom-progress-value>
    fn Value(&self) -> Finite<f64> {
        Finite::wrap(self.value_for_max(*self.Max()))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-progress-value>
    fn SetValue(&self, cx: &mut JSContext, new_val: Finite<f64>) {
        if *new_val >= 0.0 {
            let string_value = DOMString::from_number(*new_val);
            self.upcast::<Element>()
                .set_string_attribute(cx, &local_name!("value"), string_value);
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-progress-max>
    fn Max(&self) -> Finite<f64> {
        Finite::wrap(
            self.upcast::<Element>()
                .get_float_attribute(&local_name!("max"))
                .filter(|max| *max > 0.0)
                .unwrap_or(1.0),
        )
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-progress-max>
    fn SetMax(&self, cx: &mut JSContext, new_val: Finite<f64>) {
        if *new_val > 0.0 {
            let string_value = DOMString::from_number(*new_val);
            self.upcast::<Element>()
                .set_string_attribute(cx, &local_name!("max"), string_value);
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-progress-position>
    fn Position(&self) -> Finite<f64> {
        if !self
            .upcast::<Element>()
            .has_attribute(&local_name!("value"))
        {
            Finite::wrap(-1.0)
        } else {
            let max = *self.Max();
            Finite::wrap(self.value_for_max(max) / max)
        }
    }
}

impl VirtualMethods for HTMLProgressElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<HTMLElement>() as &dyn VirtualMethods)
    }

    fn attribute_mutated(
        &self,
        cx: &mut js::context::JSContext,
        attr: AttrRef<'_>,
        mutation: AttributeMutation,
    ) {
        self.super_type()
            .unwrap()
            .attribute_mutated(cx, attr, mutation);

        let is_important_attribute = matches!(
            attr.local_name(),
            &local_name!("value") | &local_name!("max")
        );
        if is_important_attribute {
            self.update_state(cx);
        }
    }

    fn bind_to_tree(&self, cx: &mut JSContext, context: &BindContext) {
        self.super_type().unwrap().bind_to_tree(cx, context);

        self.update_state(cx);
    }
}
