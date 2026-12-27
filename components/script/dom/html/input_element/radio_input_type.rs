/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
use std::cell::Cell;

use html5ever::local_name;
use js::context::JSContext;
use keyboard_types::{Key, Modifiers, NamedKey};
use rustc_hash::{FxHashMap, FxHashSet};
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::HTMLInputElementBinding::HTMLInputElementMethods;
use script_bindings::codegen::GenericBindings::NodeBinding::NodeMethods;
use script_bindings::domstring::DOMString;
use script_bindings::root::DomRoot;
use style::dom::OpaqueNode;
use stylo_atoms::Atom;
use stylo_dom::ElementState;

use crate::dom::bindings::codegen::Bindings::NodeBinding::GetRootNodeOptions;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::document::Document;
use crate::dom::element::attributes::storage::AttrRef;
use crate::dom::element::{AttributeMutation, Element};
use crate::dom::event::{Event, EventBubbles, EventCancelable, EventComposed};
use crate::dom::eventtarget::EventTarget;
use crate::dom::htmlformelement::{FormControl, HTMLFormElement};
use crate::dom::htmlinputelement::input_type::InputType;
use crate::dom::htmlinputelement::text_value_widget::TextValueWidget;
use crate::dom::input_element::input_type::{SpecificInputActivationType, SpecificInputType};
use crate::dom::input_element::{HTMLInputElement, InputActivationState};
use crate::dom::iterators::ShadowIncluding;
use crate::dom::keyboardevent::KeyboardEvent;
use crate::dom::node::{Node, UnbindContext};
use crate::dom::validation::Validatable;
use crate::dom::validitystate::ValidationFlags;

#[derive(Default, JSTraceable, MallocSizeOf, PartialEq)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct RadioInputType {
    text_value_widget: DomRefCell<TextValueWidget>,
    // Computed once per group update, not by rescanning the group for each member.
    value_missing: Cell<bool>,
}

#[derive(Clone, Copy)]
pub(crate) struct RadioInputActivation;

impl SpecificInputType for RadioInputType {
    /// <https://html.spec.whatwg.org/multipage/#radio-button-state-(type=radio):suffering-from-being-missing>
    fn suffers_from_being_missing(&self, _input: &HTMLInputElement, _value: &DOMString) -> bool {
        self.value_missing.get()
    }

    /// <https://html.spec.whatwg.org/multipage/#the-input-element:legacy-pre-activation-behavior>
    fn legacy_pre_activation_behavior(
        &self,
        cx: &mut JSContext,
        input: &HTMLInputElement,
    ) -> Option<InputActivationState> {
        let root = input
            .upcast::<Node>()
            .GetRootNode(&GetRootNodeOptions::empty());
        let form_owner = input.form_owner();
        let checked_member = radio_group_members(
            Some(input),
            input.radio_group_name().as_ref(),
            form_owner.as_deref(),
            &root,
        )
        .find(|r| r.Checked());
        input.SetChecked(cx, true);
        Some(InputActivationState::Radio(checked_member))
    }

    fn update_shadow_tree(&self, cx: &mut JSContext, input: &HTMLInputElement) {
        self.text_value_widget
            .borrow()
            .update_shadow_tree(cx, input)
    }

    fn attribute_mutated(
        &self,
        cx: &mut JSContext,
        input: &HTMLInputElement,
        attr: AttrRef<'_>,
        mutation: AttributeMutation,
    ) {
        if *attr.local_name() == local_name!("name") {
            let old_name = match mutation {
                AttributeMutation::Set(Some(old), _) => old.as_atom().clone(),
                AttributeMutation::Removed => attr.value().as_atom().clone(),
                AttributeMutation::Set(None, _) => return,
            };
            if !old_name.is_empty() && input.radio_group_name().as_ref() != Some(&old_name) {
                input.update_previous_radio_group(
                    cx,
                    Some(&old_name),
                    input.form_owner().as_deref(),
                );
            }
        }
    }

    fn unbind_from_tree(
        &self,
        cx: &mut JSContext,
        input: &HTMLInputElement,
        form_owner: Option<DomRoot<HTMLFormElement>>,
        context: &UnbindContext,
    ) {
        let root = context.parent.GetRootNode(&GetRootNodeOptions::empty());
        update_radio_group(
            cx,
            None,
            input.radio_group_name().as_ref(),
            form_owner.as_deref(),
            &root,
        );
        input.update_radio_group_state(cx);
    }
}

impl SpecificInputActivationType for RadioInputActivation {
    /// <https://html.spec.whatwg.org/multipage/#radio-button-state-(type=radio):input-activation-behavior>
    fn activation_behavior(
        &self,
        cx: &mut js::context::JSContext,
        input: &HTMLInputElement,
        _event: &Event,
        _target: &EventTarget,
    ) {
        // Step 1: If the element is not connected, then return.
        if !input.upcast::<Node>().is_connected() {
            return;
        }

        let target = input.upcast::<EventTarget>();

        // Step 2: Fire an event named input at the element with the bubbles and composed
        // attributes initialized to true.
        target.fire_event_with_params(
            cx,
            atom!("input"),
            EventBubbles::Bubbles,
            EventCancelable::NotCancelable,
            EventComposed::Composed,
        );

        // Step 3: Fire an event named change at the element with the bubbles attribute
        // initialized to true.
        target.fire_bubbling_event(cx, atom!("change"));
    }
}

/// Shared by nested focus scopes for a single search. Slots can revisit the same DOM tree.
#[derive(Default)]
pub(crate) struct RadioTabStops {
    trees: FxHashSet<OpaqueNode>,
    stops: FxHashSet<OpaqueNode>,
}

impl RadioTabStops {
    pub(crate) fn should_skip(&mut self, input: &HTMLInputElement) -> bool {
        if !matches!(*input.input_type(), InputType::Radio(_)) || input.radio_group_name().is_none() {
            return false;
        }
        let node = input.upcast::<Node>();
        let root = node.GetRootNode(&GetRootNodeOptions::empty());
        if self.trees.insert(root.to_opaque()) {
            let mut groups = FxHashMap::default();
            for node in root.traverse_preorder(ShadowIncluding::No) {
                let Some(radio) = node.downcast::<HTMLInputElement>() else {
                    continue;
                };
                if !matches!(*radio.input_type(), InputType::Radio(_)) {
                    continue;
                }
                let Some(name) = radio.radio_group_name() else {
                    continue;
                };
                let element = radio.upcast::<Element>();
                if !element.is_sequentially_focusable() {
                    continue;
                }
                let owner = radio.form_owner().map(|form| form.upcast::<Node>().to_opaque());
                // Prefer checked, then focused. Equal priority keeps the first in tree order.
                let priority = (radio.Checked(), element.focus_state());
                let candidate = (priority, node.to_opaque());
                let best = groups.entry((owner, name)).or_insert(candidate);
                if priority > best.0 {
                    *best = candidate;
                }
            }
            self.stops.extend(groups.into_values().map(|(_, stop)| stop));
        }
        !self.stops.contains(&node.to_opaque())
    }
}

impl HTMLInputElement {
    pub(super) fn navigate_radio_group(&self, cx: &mut JSContext, key: &KeyboardEvent) {
        let element = self.upcast::<Element>();
        if !element.focus_state() || element.disabled_state() ||
            key.modifiers().intersects(Modifiers::CONTROL | Modifiers::ALT | Modifiers::META)
        {
            return;
        }
        let forward = match key.key() {
            Key::Named(NamedKey::ArrowDown) => true,
            Key::Named(NamedKey::ArrowUp) => false,
            Key::Named(NamedKey::ArrowRight) => element.directionality() != "rtl",
            Key::Named(NamedKey::ArrowLeft) => element.directionality() == "rtl",
            _ => return,
        };
        key.upcast::<Event>().mark_as_handled();
        let Some(name) = self.radio_group_name() else {
            return;
        };
        let root = self.upcast::<Node>().GetRootNode(&GetRootNodeOptions::empty());
        let form = self.form_owner();
        // Passing self would put it first instead of at its tree position.
        let members: Vec<_> = radio_group_members(None, Some(&name), form.as_deref(), &root)
            .collect();
        let Some(current) = members.iter().position(|radio| &**radio == self) else {
            return;
        };
        let mut others = (current + 1..members.len()).chain(0..current);
        let focusable = |index: &usize| members[*index].upcast::<Element>().is_focusable_area();
        let next = if forward {
            others.find(focusable)
        } else {
            others.rfind(focusable)
        };
        let Some(index) = next else {
            return;
        };
        let next = &members[index];
        let node = next.upcast::<Node>();
        // Focus listeners can remove or disable the destination.
        if node.run_the_focusing_steps(cx, None) && node.is_connected() &&
            !next.upcast::<Element>().disabled_state()
        {
            node.fire_synthetic_pointer_event(cx, atom!("click"), Some(key));
        }
    }

    pub(super) fn uncheck_radio_peers(&self) {
        if !self.Checked() || !matches!(*self.input_type(), InputType::Radio(_)) {
            return;
        }
        let Some(name) = self.radio_group_name() else {
            return;
        };
        let root = self
            .upcast::<Node>()
            .GetRootNode(&GetRootNodeOptions::empty());
        let form = self.form_owner();
        for peer in radio_group_members(None, Some(&name), form.as_deref(), &root) {
            if &*peer != self && peer.Checked() {
                // The caller validates the group once, after selection settles.
                peer.update_checked_state(false, true);
            }
        }
    }

    pub(super) fn update_radio_group_state(&self, cx: &mut JSContext) {
        let root = self
            .upcast::<Node>()
            .GetRootNode(&GetRootNodeOptions::empty());
        update_radio_group(
            cx,
            Some(self),
            self.radio_group_name().as_ref(),
            self.form_owner().as_deref(),
            &root,
        );
    }

    pub(super) fn update_previous_radio_group(
        &self,
        cx: &mut JSContext,
        group: Option<&Atom>,
        form: Option<&HTMLFormElement>,
    ) {
        let root = self
            .upcast::<Node>()
            .GetRootNode(&GetRootNodeOptions::empty());
        update_radio_group(cx, None, group, form, &root);
    }
}

fn radio_group_members<'a>(
    input: Option<&'a HTMLInputElement>,
    group: Option<&'a Atom>,
    form: Option<&'a HTMLFormElement>,
    root: &'a Node,
) -> impl Iterator<Item = DomRoot<HTMLInputElement>> + 'a {
    // Form association may run before the input is in the document name index.
    let document = root.downcast::<Document>();
    let indexed = document.zip(group).into_iter().flat_map(|(doc, name)| {
        (0..doc.elements_by_name_count(name))
            .filter_map(move |index| doc.nth_element_by_name(index, name))
    });
    let unindexed = group
        .filter(|_| document.is_none())
        .into_iter()
        .flat_map(move |_| root.traverse_preorder(ShadowIncluding::No));
    let peers = indexed
        .chain(unindexed)
        .filter_map(DomRoot::downcast::<HTMLInputElement>)
        .filter(move |radio| {
            Some(&**radio) != input && in_same_group(radio, form, group, Some(root))
        });
    input.into_iter().map(DomRoot::from_ref).chain(peers)
}

fn update_radio_group(
    cx: &mut JSContext,
    input: Option<&HTMLInputElement>,
    group: Option<&Atom>,
    form: Option<&HTMLFormElement>,
    root: &Node,
) {
    let members = || radio_group_members(input, group, form, root);
    let mut required = false;
    let indeterminate = !members().any(|radio| {
        required |= radio.Required();
        radio.Checked()
    });
    let missing = indeterminate && group.is_some() && required;
    for radio in members() {
        radio
            .upcast::<Element>()
            .set_state(ElementState::INDETERMINATE, indeterminate);
        if let InputType::Radio(state) = &*radio.input_type() {
            state.value_missing.set(missing);
        }
        let validity = radio.validity_state(cx);
        if Some(&*radio) == input
            || validity
                .invalid_flags()
                .contains(ValidationFlags::VALUE_MISSING)
                != missing
        {
            validity.perform_validation_and_update(cx, ValidationFlags::all());
        }
    }
}

/// <https://html.spec.whatwg.org/multipage/#radio-button-group>
pub(crate) fn in_same_group(
    other: &HTMLInputElement,
    owner: Option<&HTMLFormElement>,
    group: Option<&Atom>,
    tree_root: Option<&Node>,
) -> bool {
    if group.is_none() {
        // Radio input elements with a missing or empty name are alone in their own group.
        return false;
    }

    if !matches!(*other.input_type(), InputType::Radio(_))
        || other.form_owner().as_deref() != owner
        || other.radio_group_name().as_ref() != group
    {
        return false;
    }

    match tree_root {
        Some(tree_root) => {
            let other_root = other
                .upcast::<Node>()
                .GetRootNode(&GetRootNodeOptions::empty());
            tree_root == &*other_root
        },
        None => {
            // Skip check if the tree root isn't provided.
            true
        },
    }
}
