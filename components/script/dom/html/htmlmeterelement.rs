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

use crate::dom::bindings::codegen::Bindings::HTMLMeterElementBinding::HTMLMeterElementMethods;
use crate::dom::bindings::codegen::Bindings::NodeBinding::Node_Binding::NodeMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::root::{Dom, DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::document::Document;
use crate::dom::element::attributes::storage::AttrRef;
use crate::dom::element::{AttributeMutation, Element};
use crate::dom::html::htmlelement::HTMLElement;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{BindContext, ChildrenMutation, Node, NodeTraits};
use crate::dom::nodelist::NodeList;
use crate::script_runtime::CanGc;

#[dom_struct]
pub(crate) struct HTMLMeterElement {
    htmlelement: HTMLElement,
    labels_node_list: MutNullableDom<NodeList>,
    shadow_tree: DomRefCell<Option<ShadowTree>>,
}

/// Holds handles to all slots in the UA shadow tree
#[derive(Clone, JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct ShadowTree {
    meter_value: Dom<Element>,
    position: Cell<Option<f64>>,
}

/// <https://html.spec.whatwg.org/multipage/#the-meter-element>
impl HTMLMeterElement {
    fn new_inherited(
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> HTMLMeterElement {
        HTMLMeterElement {
            htmlelement: HTMLElement::new_inherited(local_name, prefix, document),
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
    ) -> DomRoot<HTMLMeterElement> {
        Node::reflect_node_with_proto(
            cx,
            Box::new(HTMLMeterElement::new_inherited(
                local_name, prefix, document,
            )),
            document,
            proto,
        )
    }

    fn create_shadow_tree(&self, cx: &mut JSContext) {
        let document = self.owner_document();
        let root = self.upcast::<Element>().attach_ua_shadow_root(cx, true);

        let meter_value = Element::create(
            cx,
            QualName::new(None, ns!(html), local_name!("div")),
            None,
            &document,
            crate::dom::element::ElementCreator::ScriptCreated,
            crate::dom::element::CustomElementCreationMode::Asynchronous,
            None,
        );
        root.upcast::<Node>()
            .AppendChild(cx, meter_value.upcast::<Node>())
            .unwrap();

        let _ = self.shadow_tree.borrow_mut().insert(ShadowTree {
            meter_value: meter_value.as_traced(),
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

    fn bounds(&self) -> (f64, f64) {
        let min = *self.Min();
        let max = self
            .upcast::<Element>()
            .get_float_attribute(&local_name!("max"))
            .unwrap_or(1.0)
            .max(min);
        (min, max)
    }

    fn bounded(&self, name: &LocalName, default: f64, min: f64, max: f64) -> f64 {
        self.upcast::<Element>()
            .get_float_attribute(name)
            .unwrap_or(default)
            .clamp(min, max)
    }

    fn update_state(&self, cx: &mut JSContext) {
        let (min, max) = self.bounds();
        let value = self.bounded(&local_name!("value"), 0.0, min, max);
        let low = self.bounded(&local_name!("low"), min, min, max);
        let high = self.bounded(&local_name!("high"), max, low, max);
        let optimum = self.bounded(&local_name!("optimum"), min.midpoint(max), min, max);

        // If the optimum point is less than the low boundary, then the region between the minimum value and
        // the low boundary must be treated as the optimum region, the region from the low boundary up to the
        // high boundary must be treated as a suboptimal region, and the remaining region must be treated as
        // an even less good region
        let element_state = if optimum < low {
            if value < low {
                ElementState::OPTIMUM
            } else if value <= high {
                ElementState::SUB_OPTIMUM
            } else {
                ElementState::SUB_SUB_OPTIMUM
            }
        }
        // If the optimum point is higher than the high boundary, then the situation is reversed; the region between
        // the high boundary and the maximum value must be treated as the optimum region, the region from the high
        // boundary down to the low boundary must be treated as a suboptimal region, and the remaining region must
        // be treated as an even less good region.
        else if optimum > high {
            if value > high {
                ElementState::OPTIMUM
            } else if value >= low {
                ElementState::SUB_OPTIMUM
            } else {
                ElementState::SUB_SUB_OPTIMUM
            }
        }
        // If the optimum point is equal to the low boundary or the high boundary, or anywhere in between them,
        // then the region between the low and high boundaries of the gauge must be treated as the optimum region,
        // and the low and high parts, if any, must be treated as suboptimal.
        else if (low..=high).contains(&value) {
            ElementState::OPTIMUM
        } else {
            ElementState::SUB_OPTIMUM
        };

        let element = self.upcast::<Element>();
        let changed_region = !element.state().contains(element_state);
        if changed_region {
            element.set_state(ElementState::METER_OPTIMUM_STATES, false);
            element.set_state(element_state, true);
        }
        if !element.is_connected() && !element.is_shadow_host() {
            return;
        }

        // Update the visual width of the meter
        let shadow_tree = self.shadow_tree(cx);
        let span = max - min;
        let position = if span == 0.0 {
            0.0
        } else if span.is_infinite() {
            (value * 0.5 - min * 0.5) / (max * 0.5 - min * 0.5)
        } else {
            (value - min) / span
        };
        if let Some(previous) = shadow_tree.position.replace(Some(position))
            && !changed_region
        {
            if previous != position {
                shadow_tree.meter_value.set_fill_width(cx, position);
            }
            return;
        }
        // A descendant selector on the host cannot reach the UA shadow tree.
        let stops = if element_state == ElementState::OPTIMUM {
            "#ad7, #ad7, #cea 20%, #7a3 45%, #7a3 55%"
        } else if element_state == ElementState::SUB_OPTIMUM {
            "#fe7, #fe7, #ffc 20%, #db3 45%, #db3 55%"
        } else {
            "#f77, #f77, #fcc 20%, #d44 45%, #d44 55%"
        };
        let style = format!(
            "width:{}%;height:100%;background:linear-gradient({stops})",
            position * 100.0
        );
        shadow_tree
            .meter_value
            .set_string_attribute(cx, &local_name!("style"), style.into());
    }
}

impl HTMLMeterElementMethods<crate::DomTypeHolder> for HTMLMeterElement {
    // https://html.spec.whatwg.org/multipage/#dom-lfe-labels
    make_labels_getter!(Labels, labels_node_list);

    /// <https://html.spec.whatwg.org/multipage/#concept-meter-actual>
    fn Value(&self) -> Finite<f64> {
        let (min, max) = self.bounds();
        Finite::wrap(self.bounded(&local_name!("value"), 0.0, min, max))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-meter-value>
    fn SetValue(&self, cx: &mut js::context::JSContext, value: Finite<f64>) {
        let string_value = DOMString::from_number(*value);
        self.upcast::<Element>()
            .set_string_attribute(cx, &local_name!("value"), string_value);
    }

    /// <https://html.spec.whatwg.org/multipage/#concept-meter-minimum>
    fn Min(&self) -> Finite<f64> {
        Finite::wrap(
            self.upcast::<Element>()
                .get_float_attribute(&local_name!("min"))
                .unwrap_or(0.0),
        )
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-meter-min>
    fn SetMin(&self, cx: &mut js::context::JSContext, value: Finite<f64>) {
        let string_value = DOMString::from_number(*value);
        self.upcast::<Element>()
            .set_string_attribute(cx, &local_name!("min"), string_value);
    }

    /// <https://html.spec.whatwg.org/multipage/#concept-meter-maximum>
    fn Max(&self) -> Finite<f64> {
        Finite::wrap(self.bounds().1)
    }

    /// <https://html.spec.whatwg.org/multipage/#concept-meter-maximum>
    fn SetMax(&self, cx: &mut js::context::JSContext, value: Finite<f64>) {
        let string_value = DOMString::from_number(*value);
        self.upcast::<Element>()
            .set_string_attribute(cx, &local_name!("max"), string_value);
    }

    /// <https://html.spec.whatwg.org/multipage/#concept-meter-low>
    fn Low(&self) -> Finite<f64> {
        let (min, max) = self.bounds();
        Finite::wrap(self.bounded(&local_name!("low"), min, min, max))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-meter-low>
    fn SetLow(&self, cx: &mut js::context::JSContext, value: Finite<f64>) {
        let string_value = DOMString::from_number(*value);
        self.upcast::<Element>()
            .set_string_attribute(cx, &local_name!("low"), string_value);
    }

    /// <https://html.spec.whatwg.org/multipage/#concept-meter-high>
    fn High(&self) -> Finite<f64> {
        let (min, max) = self.bounds();
        let low = self.bounded(&local_name!("low"), min, min, max);
        Finite::wrap(self.bounded(&local_name!("high"), max, low, max))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-meter-high>
    fn SetHigh(&self, cx: &mut js::context::JSContext, value: Finite<f64>) {
        let string_value = DOMString::from_number(*value);
        self.upcast::<Element>()
            .set_string_attribute(cx, &local_name!("high"), string_value);
    }

    /// <https://html.spec.whatwg.org/multipage/#concept-meter-optimum>
    fn Optimum(&self) -> Finite<f64> {
        let (min, max) = self.bounds();
        Finite::wrap(self.bounded(&local_name!("optimum"), min.midpoint(max), min, max))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-meter-optimum>
    fn SetOptimum(&self, cx: &mut js::context::JSContext, value: Finite<f64>) {
        let string_value = DOMString::from_number(*value);
        self.upcast::<Element>()
            .set_string_attribute(cx, &local_name!("optimum"), string_value);
    }
}

impl VirtualMethods for HTMLMeterElement {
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
            &local_name!("high")
                | &local_name!("low")
                | &local_name!("min")
                | &local_name!("max")
                | &local_name!("optimum")
                | &local_name!("value")
        );
        if is_important_attribute {
            self.update_state(cx);
        }
    }

    fn children_changed(&self, cx: &mut JSContext, mutation: &ChildrenMutation) {
        self.super_type().unwrap().children_changed(cx, mutation);

        self.update_state(cx);
    }

    fn bind_to_tree(&self, cx: &mut JSContext, context: &BindContext) {
        self.super_type().unwrap().bind_to_tree(cx, context);

        self.update_state(cx);
    }
}
