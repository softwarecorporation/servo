/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, Ref, RefCell};

use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix, local_name, ns};
use js::context::JSContext;
use js::gc::RootedVec;
use js::rust::HandleObject;
use script_bindings::codegen::InheritTypes::{CharacterDataTypeId, NodeTypeId};
use script_bindings::reflector::DomObject;

use crate::ScriptThread;
use crate::dom::bindings::codegen::Bindings::HTMLSlotElementBinding::{
    AssignedNodesOptions, HTMLSlotElementMethods,
};
use crate::dom::bindings::codegen::Bindings::NodeBinding::{NodeConstants, NodeMethods};
use crate::dom::bindings::codegen::Bindings::ShadowRootBinding::ShadowRoot_Binding::ShadowRootMethods;
use crate::dom::bindings::codegen::Bindings::ShadowRootBinding::{
    ShadowRootMode, SlotAssignmentMode,
};
use crate::dom::bindings::codegen::UnionTypes::ElementOrText;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::document::Document;
use crate::dom::element::attributes::storage::AttrRef;
use crate::dom::element::{AttributeMutation, Element};
use crate::dom::html::htmlelement::HTMLElement;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{
    BindContext, IsShadowTree, Node, NodeDamage, NodeTraits, UnbindContext,
};

/// <https://html.spec.whatwg.org/multipage/#the-slot-element>
#[dom_struct]
pub(crate) struct HTMLSlotElement {
    htmlelement: HTMLElement,

    /// <https://dom.spec.whatwg.org/#slot-assigned-nodes>
    assigned_nodes: RefCell<Vec<Slottable>>,

    /// <https://html.spec.whatwg.org/multipage/#manually-assigned-nodes>
    manually_assigned_nodes: RefCell<Vec<Slottable>>,

    /// Whether there is a queued signal change for this element
    ///
    /// Necessary to avoid triggering too many slotchange events
    is_in_agents_signal_slots: Cell<bool>,
}

impl HTMLSlotElementMethods<crate::DomTypeHolder> for HTMLSlotElement {
    // https://html.spec.whatwg.org/multipage/#dom-slot-name
    make_getter!(Name, "name");

    // https://html.spec.whatwg.org/multipage/#dom-slot-name
    make_atomic_setter!(SetName, "name");

    /// <https://html.spec.whatwg.org/multipage/#dom-slot-assignednodes>
    fn AssignedNodes(&self, cx: &JSContext, options: &AssignedNodesOptions) -> Vec<DomRoot<Node>> {
        self.direct_assigned_roots(options, |node| Some(node))
            .unwrap_or_else(|| self.find_flattened_slottables(cx))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-slot-assignedelements>
    fn AssignedElements(
        &self,
        cx: &JSContext,
        options: &AssignedNodesOptions,
    ) -> Vec<DomRoot<Element>> {
        if let Some(elements) = self.direct_assigned_roots(options, |node| node.downcast::<Element>()) {
            return elements;
        }
        self.find_flattened_slottables(cx)
            .into_iter()
            .filter_map(DomRoot::downcast::<Element>)
            .collect()
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-slot-assign>
    fn Assign(&self, cx: &JSContext, nodes: Vec<ElementOrText>) {
        // Step 1. For each node of this's manually assigned nodes, set node's manual slot assignment to null.
        for slottable in self.manually_assigned_nodes.borrow().iter() {
            slottable.set_manual_slot_assignment(None);
        }

        // Step 2. Let nodesSet be a new ordered set.
        rooted_vec!(let mut nodes_set);
        rooted_vec!(let mut affected_slots);
        affected_slots.push(Dom::from_ref(self));

        // Step 3. For each node of nodes:
        for element_or_text in nodes.into_iter() {
            rooted!(&in(cx) let node = match element_or_text {
                ElementOrText::Element(element) => Slottable(Dom::from_ref(element.upcast())),
                ElementOrText::Text(text) => Slottable(Dom::from_ref(text.upcast())),
            });

            // Step 3.1 If node's manual slot assignment refers to a slot,
            // then remove node from that slot's manually assigned nodes.
            if let Some(slot) = node.manual_slot_assignment() {
                let mut manually_assigned_nodes = slot.manually_assigned_nodes.borrow_mut();
                if let Some(position) = manually_assigned_nodes
                    .iter()
                    .position(|value| *value == *node)
                {
                    manually_assigned_nodes.remove(position);
                }
                let previous_slot = Dom::from_ref(&*slot);
                if !affected_slots.contains(&previous_slot) {
                    affected_slots.push(previous_slot);
                }
            }

            // Step 3.2 Set node's manual slot assignment to this.
            node.set_manual_slot_assignment(Some(self));

            // Step 3.3 Append node to nodesSet.
            if !nodes_set.contains(&*node) {
                nodes_set.push(node.clone());
            }
        }

        // Step 4. Set this's manually assigned nodes to nodesSet.
        *self.manually_assigned_nodes.borrow_mut() = nodes_set.iter().cloned().collect();

        Self::reconcile_slots(cx, &mut affected_slots);
    }
}

impl HTMLSlotElement {
    // Signal changes in tree order, regardless of how the affected slots were found.
    fn reconcile_slots(cx: &JSContext, affected_slots: &mut [Dom<Self>]) {
        affected_slots.sort_by(|a, b| {
            let position = a.upcast::<Node>().CompareDocumentPosition(b.upcast());
            if position & NodeConstants::DOCUMENT_POSITION_FOLLOWING != 0 {
                std::cmp::Ordering::Less
            } else if position & NodeConstants::DOCUMENT_POSITION_PRECEDING != 0 {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Equal
            }
        });
        for slot in affected_slots.iter() {
            slot.assign_slottables(cx);
        }
    }
}

/// <https://dom.spec.whatwg.org/#concept-slotable>
///
/// The contained node is assumed to be either `Element` or `Text`
///
/// This field is public to make it easy to construct slottables.
/// As such, it is possible to put Nodes that are not slottables
/// in there. Using a [Slottable] like this will quickly lead to
/// a panic.
#[derive(Clone, JSTraceable, MallocSizeOf, PartialEq)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
#[repr(transparent)]
pub(crate) struct Slottable(pub Dom<Node>);
/// Data shared between all [slottables](https://dom.spec.whatwg.org/#concept-slotable)
///
/// Note that the [slottable name](https://dom.spec.whatwg.org/#slotable-name) is not
/// part of this. While the spec says that all slottables have a name, only Element's
/// can ever have a non-empty name, so they store it separately
#[derive(Default, JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub struct SlottableData {
    /// <https://dom.spec.whatwg.org/#slotable-assigned-slot>
    pub(crate) assigned_slot: Option<Dom<HTMLSlotElement>>,

    /// <https://dom.spec.whatwg.org/#slottable-manual-slot-assignment>
    pub(crate) manual_slot_assignment: Option<Dom<HTMLSlotElement>>,
}

impl HTMLSlotElement {
    fn new_inherited(
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> HTMLSlotElement {
        HTMLSlotElement {
            htmlelement: HTMLElement::new_inherited(local_name, prefix, document),
            assigned_nodes: Default::default(),
            manually_assigned_nodes: Default::default(),
            is_in_agents_signal_slots: Default::default(),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
    ) -> DomRoot<HTMLSlotElement> {
        Node::reflect_node_with_proto(
            cx,
            Box::new(HTMLSlotElement::new_inherited(local_name, prefix, document)),
            document,
            proto,
        )
    }

    pub(crate) fn has_assigned_nodes(&self) -> bool {
        !self.assigned_nodes.borrow().is_empty()
    }

    fn direct_assigned_roots<T: DomObject>(
        &self,
        options: &AssignedNodesOptions,
        select: impl Fn(&Node) -> Option<&T>,
    ) -> Option<Vec<DomRoot<T>>> {
        // Assigned nodes share a host. Outside a shadow tree none can expand.
        let assigned = self.assigned_nodes();
        if options.flatten && assigned.first().is_none_or(|item| item.node().is_in_a_shadow_tree()) {
            return None;
        }

        // RootCollection searches from the end, while Vec drops in forward order.
        // Register in reverse so each drop finds the newest root first.
        let mut roots = Vec::with_capacity(assigned.len());
        for item in assigned.iter().rev() {
            if let Some(node) = select(item.node()) {
                roots.push(DomRoot::from_ref(node));
            }
        }
        roots.reverse();
        Some(roots)
    }

    /// <https://dom.spec.whatwg.org/#find-flattened-slotables>
    fn find_flattened_slottables(&self, cx: &JSContext) -> Vec<DomRoot<Node>> {
        let mut result = Vec::new();
        if !self.upcast::<Node>().is_in_a_shadow_tree() {
            return result;
        }

        // Mutations synchronously maintain each assigned list. Expand nested slots
        // in tree order without rescanning the host or recursing through fallback.
        let mut pending = vec![DomRoot::from_ref(self.upcast::<Node>())];
        while let Some(node) = pending.pop() {
            let Some(slot) = node.downcast::<HTMLSlotElement>().filter(|_| node.is_in_a_shadow_tree()) else {
                result.push(node);
                continue;
            };
            let assigned = slot.assigned_nodes();
            if assigned.is_empty() {
                let start = pending.len();
                for child in node.children_unrooted(cx) {
                    if matches!(child.type_id(), NodeTypeId::Element(_) |
                        NodeTypeId::CharacterData(CharacterDataTypeId::Text(_))) {
                        pending.push(DomRoot::from_ref(&*child));
                    }
                }
                pending[start..].reverse();
            } else {
                pending.extend(assigned.iter().rev().map(|item| DomRoot::from_ref(item.node())));
            }
        }
        result
    }

    /// <https://dom.spec.whatwg.org/#find-slotables>
    ///
    /// To avoid rooting shenanigans, this writes the returned slottables
    /// into the `result` argument
    fn find_slottables(&self, cx: &JSContext, result: &mut RootedVec<Slottable>) {
        // Step 1. Let result be an empty list.
        debug_assert!(result.is_empty());

        // Step 2. Let root be slot’s root.
        // Step 3. If root is not a shadow root, then return result.
        let Some(root) = self.upcast::<Node>().containing_shadow_root() else {
            return;
        };

        // Step 4. Let host be root’s host.
        let host = root.Host();

        // Step 5. If root’s slot assignment is "manual":
        if root.SlotAssignment() == SlotAssignmentMode::Manual {
            // Step 5.1 Let result be « ».
            // NOTE: redundant.

            // Step 5.2 For each slottable slottable of slot’s manually assigned nodes,
            // if slottable’s parent is host, append slottable to result.
            for slottable in self.manually_assigned_nodes.borrow().iter() {
                if slottable
                    .node()
                    .GetParentNode()
                    .is_some_and(|node| &*node == host.upcast::<Node>())
                {
                    result.push(slottable.clone());
                }
            }
        }
        // Step 6. Otherwise, for each slottable child slottable of host, in tree order:
        else {
            // All children share this host. Only the first slot of this name can match.
            let name = self.Name();
            if root.slot_for_name(&name).as_deref() != Some(self) {
                return;
            }
            for child in host.upcast::<Node>().children_unrooted(cx) {
                let matches = if let Some(element) = child.downcast::<Element>() {
                    element
                        .with_attribute(&ns!(), &local_name!("slot"), |attr| {
                            name.str() == &**attr.value()
                        })
                        .unwrap_or_else(|| name.is_empty())
                } else {
                    name.is_empty() &&
                        matches!(child.type_id(), NodeTypeId::CharacterData(CharacterDataTypeId::Text(_)))
                };
                if matches {
                    result.push(Slottable(Dom::from_ref(&*child)));
                }
            }
        }

        // Step 7. Return result.
    }

    /// Removing one light child leaves the other named assignments in tree order.
    pub(crate) fn remove_assigned_node(&self, cx: &JSContext, node: &Node, parent: &Node) {
        if let Some(root) = self.upcast::<Node>().containing_shadow_root() &&
            root.SlotAssignment() == SlotAssignmentMode::Named &&
            root.Host().upcast::<Node>() == parent
        {
            let index = self.assigned_nodes().iter().position(|item| item.node() == node);
            if let Some(index) = index {
                node.remove_style_and_layout_data_from_subtree(cx);
                node.dirty(NodeDamage::Other);
                self.signal_a_slot_change();
                node.set_assigned_slot(None);
                self.assigned_nodes.borrow_mut().remove(index);
                return;
            }
        }
        self.assign_slottables(cx);
    }

    /// <https://dom.spec.whatwg.org/#assign-slotables>
    pub(crate) fn assign_slottables(&self, cx: &JSContext) {
        // Step 1. Let slottables be the result of finding slottables for slot.
        rooted_vec!(let mut slottables);
        self.find_slottables(cx, &mut slottables);

        // Step 2. If slottables and slot’s assigned nodes are not identical,
        // then run signal a slot change for slot.
        // NOTE: If the slottables *are* identical then the rest of this algorithm
        // won't have any effect, so we return early.
        if self.assigned_nodes.borrow().iter().eq(slottables.iter()) {
            return;
        }

        // Clear the style and layout data for all previously assigned slottables as well as
        // marking them as dirty, as they need a full restyle and layout.
        for slottable in self.assigned_nodes().iter() {
            slottable
                .node()
                .remove_style_and_layout_data_from_subtree(cx);
            slottable.node().dirty(NodeDamage::Other);
        }

        self.signal_a_slot_change();

        // If we don't disconnect the old slottables from this slot then they'll stay implicitily
        // connected, which causes problems later on. Only do this for slottables that have not
        // already been reassigned to a different slot.
        //
        // NOTE: This is not written in the spec, which is likely a bug. See:
        // <https://github.com/whatwg/dom/issues/1352>.
        for slottable in self.assigned_nodes().iter() {
            if slottable
                .assigned_slot()
                .is_some_and(|assigned_slot| &*assigned_slot == self)
            {
                slottable.set_assigned_slot(None);
            }
        }

        // Step 3. Set slot’s assigned nodes to slottables.
        *self.assigned_nodes.borrow_mut() = slottables.iter().cloned().collect();

        // Step 4. For each slottable in slottables, set slottable’s assigned slot to slot.
        for slottable in slottables.iter() {
            slottable.set_assigned_slot(Some(self));
        }

        // Also clear the style and layout data for all currently assigned slottables
        // as well as marking them as dirty, as they need a full restyle and layout.
        for slottable in slottables.iter() {
            slottable
                .node()
                .remove_style_and_layout_data_from_subtree(cx);
            slottable.node().dirty(NodeDamage::Other);
        }
    }

    /// <https://dom.spec.whatwg.org/#signal-a-slot-change>
    pub(crate) fn signal_a_slot_change(&self) {
        self.upcast::<Node>().dirty(NodeDamage::ContentOrHeritage);

        if self.is_in_agents_signal_slots.get() {
            return;
        }
        self.is_in_agents_signal_slots.set(true);

        let mutation_observers = ScriptThread::mutation_observers();
        // Step 1. Append slot to slot’s relevant agent’s signal slots.
        mutation_observers.add_signal_slot(self);

        // Step 2. Queue a mutation observer microtask.
        mutation_observers.queue_mutation_observer_microtask();
    }

    pub(crate) fn remove_from_signal_slots(&self) {
        debug_assert!(self.is_in_agents_signal_slots.get());
        self.is_in_agents_signal_slots.set(false);
    }

    /// Returns the slot's assigned nodes if the root's slot assignment mode
    /// is "named", or the manually assigned nodes otherwise
    pub(crate) fn assigned_nodes(&self) -> Ref<'_, [Slottable]> {
        Ref::map(self.assigned_nodes.borrow(), Vec::as_slice)
    }
}

impl Slottable {
    /// <https://dom.spec.whatwg.org/#find-a-slot>
    pub(crate) fn find_a_slot(&self, open_flag: bool) -> Option<DomRoot<HTMLSlotElement>> {
        // Step 1. If slottable’s parent is null, then return null.
        let parent = self.node().GetParentNode()?;

        // Step 2. Let shadow be slottable’s parent’s shadow root.
        // Step 3. If shadow is null, then return null.
        let shadow_root = parent
            .downcast::<Element>()
            .and_then(Element::shadow_root)?;

        // Step 4. If the open flag is set and shadow’s mode is not "open", then return null.
        if open_flag && shadow_root.Mode() != ShadowRootMode::Open {
            return None;
        }

        // Step 5. If shadow’s slot assignment is "manual", then return the slot in shadow’s descendants whose
        // manually assigned nodes contains slottable, if any; otherwise null.
        if shadow_root.SlotAssignment() == SlotAssignmentMode::Manual {
            let slot = self.manual_slot_assignment()?;
            let slot_root = slot.upcast::<Node>().containing_shadow_root()?;
            return (&*slot_root == &*shadow_root).then_some(slot);
        }

        // Step 6. Return the first slot in tree order in shadow’s descendants whose
        // name is slottable’s name, if any; otherwise null.
        shadow_root.slot_for_name(&self.name())
    }

    /// A new last child in named mode extends the matching list without
    /// changing any existing slottable's position or assigned slot.
    pub(crate) fn assign_appended_slot(&self, cx: &JSContext) {
        let Some(slot) = self.find_a_slot(false) else {
            return;
        };
        slot.signal_a_slot_change();
        slot.assigned_nodes.borrow_mut().push(self.clone());
        self.set_assigned_slot(Some(&slot));
        self.node().remove_style_and_layout_data_from_subtree(cx);
        self.node().dirty(NodeDamage::Other);
    }

    /// <https://dom.spec.whatwg.org/#assign-a-slot>
    pub(crate) fn assign_a_slot(&self, cx: &JSContext) {
        // Step 1. Let slot be the result of finding a slot with slottable.
        let slot = self.find_a_slot(false);

        // Step 2. If slot is non-null, then run assign slottables for slot.
        if let Some(slot) = slot {
            slot.assign_slottables(cx);
        }
    }

    pub(crate) fn node(&self) -> &Node {
        &self.0
    }

    pub(crate) fn assigned_slot(&self) -> Option<DomRoot<HTMLSlotElement>> {
        self.node().assigned_slot()
    }

    pub(crate) fn set_assigned_slot(&self, assigned_slot: Option<&HTMLSlotElement>) {
        self.node().set_assigned_slot(assigned_slot);
    }

    pub(crate) fn set_manual_slot_assignment(
        &self,
        manually_assigned_slot: Option<&HTMLSlotElement>,
    ) {
        self.node()
            .set_manual_slot_assignment(manually_assigned_slot);
    }

    pub(crate) fn manual_slot_assignment(&self) -> Option<DomRoot<HTMLSlotElement>> {
        self.node().manual_slot_assignment()
    }

    fn name(&self) -> DOMString {
        // NOTE: Only elements have non-empty names
        let Some(element) = self.0.downcast::<Element>() else {
            return DOMString::new();
        };

        element.get_string_attribute(&local_name!("slot"))
    }
}

impl VirtualMethods for HTMLSlotElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<HTMLElement>() as &dyn VirtualMethods)
    }

    /// <https://dom.spec.whatwg.org/#shadow-tree-slots>
    fn attribute_mutated(
        &self,
        cx: &mut JSContext,
        attr: AttrRef<'_>,
        mutation: AttributeMutation,
    ) {
        self.super_type()
            .unwrap()
            .attribute_mutated(cx, attr, mutation);

        if attr.local_name() == &local_name!("name") && attr.namespace() == &ns!() {
            if let Some(shadow_root) = self.containing_shadow_root() {
                // Shadow roots keep a list of slot descendants, so we need to tell it
                // about our name change
                let old_value: DOMString = match mutation {
                    AttributeMutation::Set(old, _) => old
                        .map(|value| value.to_string().into())
                        .unwrap_or_default(),
                    AttributeMutation::Removed => attr.value().to_string().into(),
                };

                let name = self.Name();
                if name == old_value {
                    return;
                }
                let previous = shadow_root.slot_for_name(&name);
                shadow_root.unregister_slot(old_value.clone(), self);
                shadow_root.register_slot(self);
                if shadow_root.SlotAssignment() == SlotAssignmentMode::Named {
                    // Only this slot and the first slots losing or gaining children can change.
                    rooted_vec!(let mut affected_slots);
                    affected_slots.push(Dom::from_ref(self));
                    if !self.assigned_nodes.borrow().is_empty() &&
                        let Some(next) = shadow_root.slot_for_name(&old_value)
                    {
                        affected_slots.push(Dom::from_ref(&*next));
                    }
                    if let Some(previous) = previous &&
                        shadow_root.slot_for_name(&name).as_deref() == Some(self)
                    {
                        affected_slots.push(Dom::from_ref(&*previous));
                    }
                    Self::reconcile_slots(cx, &mut affected_slots);
                }
            }
        }
    }

    fn bind_to_tree(&self, cx: &mut JSContext, context: &BindContext) {
        if let Some(s) = self.super_type() {
            s.bind_to_tree(cx, context);
        }

        let was_already_in_shadow_tree = context.is_shadow_tree == IsShadowTree::Yes;
        if !was_already_in_shadow_tree && let Some(shadow_root) = self.containing_shadow_root() {
            shadow_root.register_slot(self);
        }
    }

    fn unbind_from_tree(&self, cx: &mut JSContext, context: &UnbindContext) {
        if let Some(s) = self.super_type() {
            s.unbind_from_tree(cx, context);
        }

        if !self.upcast::<Node>().is_in_a_shadow_tree() &&
            let Some(old_shadow_root) = self.containing_shadow_root()
        {
            // If we used to be in a shadow root, but aren't anymore, then unregister this slot
            old_shadow_root.unregister_slot(self.Name(), self);
        }
    }
}

impl js::gc::Rootable for Slottable {}

impl js::gc::Initialize for Slottable {
    #[expect(unsafe_code)]
    unsafe fn initial() -> Option<Self> {
        None
    }
}
