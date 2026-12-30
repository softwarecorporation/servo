/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::rc::Rc;

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::bindings::callback::{CallbackContainer, ExceptionHandling::Rethrow};
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::codegen::Bindings::NodeFilterBinding::{NodeFilter, NodeFilterConstants};
use crate::dom::bindings::codegen::Bindings::NodeIteratorBinding::NodeIteratorMethods;
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{Dom, DomRoot, MutDom, MutNullableDom};
use crate::dom::bindings::weakref::DOMTracker;
use crate::dom::document::Document;
use crate::dom::globalscope::GlobalScope;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::{Node, NodeFlags};
use crate::dom::window::Window;
use crate::script_runtime::CanGc;

#[expect(unsafe_code)]
pub(super) fn check_filter_realm(filter: &NodeFilter) -> Fallible<()> {
    // The callback holds its object rooted. Its realm can differ from both
    // the iterator's realm and the document containing the traversed nodes.
    let global = unsafe { GlobalScope::from_object(filter.callback()) };
    if let Some(window) = global.downcast::<Window>() &&
        window.Document().browsing_context().is_none()
    {
        return Err(Error::InvalidState(None));
    }
    Ok(())
}

#[dom_struct]
pub(crate) struct NodeIterator {
    reflector_: Reflector,
    root_node: Dom<Node>,
    #[ignore_malloc_size_of = "Defined in rust-mozjs"]
    reference_node: MutDom<Node>,
    pointer_before_reference_node: Cell<bool>,
    what_to_show: u32,
    filter: Filter,
    candidate: MutNullableDom<Node>,
    candidate_before: Cell<bool>,
    tracked: Cell<bool>,
}

impl NodeIterator {
    fn new_inherited(root_node: &Node, what_to_show: u32, filter: Filter) -> NodeIterator {
        NodeIterator {
            reflector_: Reflector::new(),
            root_node: Dom::from_ref(root_node),
            reference_node: MutDom::new(root_node),
            pointer_before_reference_node: Cell::new(true),
            what_to_show,
            filter,
            candidate: Default::default(),
            candidate_before: Cell::new(false),
            tracked: Cell::new(false),
        }
    }

    pub(crate) fn new_with_filter(
        document: &Document,
        root_node: &Node,
        what_to_show: u32,
        filter: Filter,
        can_gc: CanGc,
    ) -> DomRoot<NodeIterator> {
        reflect_dom_object(
            Box::new(NodeIterator::new_inherited(root_node, what_to_show, filter)),
            document.window(),
            can_gc,
        )
    }

    fn track_position(&self, node: &Node) {
        // Removing descendants cannot move a cursor at the root. Register
        // before invoking a filter, which may remove its own candidate.
        if self.tracked.get() || self.root_node == node {
            return;
        }
        self.root_node
            .ensure_rare_data()
            .node_iterators
            .get_or_insert_with(|| Box::new(DOMTracker::new()))
            .track(self);
        self.root_node
            .owner_doc()
            .upcast::<Node>()
            .set_flag(NodeFlags::HAS_NODE_ITERATORS, true);
        self.tracked.set(true);
    }

    /// <https://dom.spec.whatwg.org/#nodeiterator-pre-removing-steps>
    pub(super) fn pre_remove(&self, node: &Node) -> bool {
        let reference = self.reference_node.get();
        let at_root = if let Some(next) =
            self.adjust(node, &reference, &self.pointer_before_reference_node)
        {
            self.reference_node.set(&next);
            self.root_node == &*next
        } else {
            self.root_node == &*reference
        };
        if let Some(candidate) = self.candidate.get() {
            if let Some(next) = self.adjust(node, &candidate, &self.candidate_before) {
                self.candidate.set(Some(&next));
            }
        } else if at_root {
            self.tracked.set(false);
            return false;
        }
        true
    }

    fn adjust(&self, node: &Node, position: &Node, before: &Cell<bool>) -> Option<DomRoot<Node>> {
        if !node.is_inclusive_ancestor_of(position) {
            return None;
        }
        if before.get() {
            if let Some(next) = node
                .following_nodes(&self.root_node, ShadowIncluding::No)
                .next_skipping_children()
            {
                return Some(next);
            }
            before.set(false);
        }
        // The removed node is strictly below this iterator's root.
        node.preceding_nodes(&self.root_node).next()
    }

    pub(crate) fn new(
        document: &Document,
        root_node: &Node,
        what_to_show: u32,
        node_filter: Option<Rc<NodeFilter>>,
        can_gc: CanGc,
    ) -> DomRoot<NodeIterator> {
        let filter = match node_filter {
            None => Filter::None,
            Some(jsfilter) => Filter::Callback(jsfilter),
        };
        NodeIterator::new_with_filter(document, root_node, what_to_show, filter, can_gc)
    }
}

impl NodeIteratorMethods<crate::DomTypeHolder> for NodeIterator {
    /// <https://dom.spec.whatwg.org/#dom-nodeiterator-root>
    fn Root(&self) -> DomRoot<Node> {
        DomRoot::from_ref(&*self.root_node)
    }

    /// <https://dom.spec.whatwg.org/#dom-nodeiterator-whattoshow>
    fn WhatToShow(&self) -> u32 {
        self.what_to_show
    }

    /// <https://dom.spec.whatwg.org/#dom-nodeiterator-filter>
    fn GetFilter(&self) -> Option<Rc<NodeFilter>> {
        match self.filter {
            Filter::None => None,
            Filter::Callback(ref nf) => Some((*nf).clone()),
        }
    }

    /// <https://dom.spec.whatwg.org/#dom-nodeiterator-referencenode>
    fn ReferenceNode(&self) -> DomRoot<Node> {
        self.reference_node.get()
    }

    /// <https://dom.spec.whatwg.org/#dom-nodeiterator-pointerbeforereferencenode>
    fn PointerBeforeReferenceNode(&self) -> bool {
        self.pointer_before_reference_node.get()
    }

    /// <https://dom.spec.whatwg.org/#dom-nodeiterator-nextnode>
    fn NextNode(&self, cx: &mut JSContext) -> Fallible<Option<DomRoot<Node>>> {
        self.traverse(cx, true)
    }

    /// <https://dom.spec.whatwg.org/#dom-nodeiterator-previousnode>
    fn PreviousNode(&self, cx: &mut JSContext) -> Fallible<Option<DomRoot<Node>>> {
        self.traverse(cx, false)
    }

    /// <https://dom.spec.whatwg.org/#dom-nodeiterator-detach>
    fn Detach(&self) {
        // This method intentionally left blank.
    }
}

impl NodeIterator {
    /// <https://dom.spec.whatwg.org/#concept-nodeiterator-traverse>
    fn traverse(&self, cx: &mut JSContext, forward: bool) -> Fallible<Option<DomRoot<Node>>> {
        if self.candidate.get().is_some() {
            return Err(Error::InvalidState(None));
        }
        let mut node = self.reference_node.get();
        let mut before = self.pointer_before_reference_node.get();
        let visible = |node: &Node| {
            self.what_to_show == NodeFilterConstants::SHOW_ALL ||
                self.what_to_show & (1 << (node.NodeType() - 1)) != 0
        };
        loop {
            if before != forward || !visible(&node) {
                // Only nodes selected by the mask can enter a script callback.
                let next = if forward {
                    node.following_nodes_unrooted(cx.no_gc(), &self.root_node, ShadowIncluding::No)
                        .find(|candidate| visible(candidate))
                } else {
                    node.preceding_nodes_unrooted(cx.no_gc(), &self.root_node)
                        .find(|candidate| visible(candidate))
                };
                let Some(next) = next else { return Ok(None) };
                node = next.as_rooted();
            }
            before = !forward;
            self.track_position(&node);
            if let Filter::Callback(callback) = &self.filter {
                check_filter_realm(callback)?;
                // Script can remove the candidate. Return the node the filter saw,
                // but resume from its adjusted position, even when skipped.
                self.candidate.set(Some(&node));
                self.candidate_before.set(before);
                let result = callback.AcceptNode__(cx, &node, Rethrow);
                let position = self.candidate.take().unwrap();
                before = self.candidate_before.get();
                if result? != NodeFilterConstants::FILTER_ACCEPT {
                    node = position;
                    continue;
                }
                self.reference_node.set(&position);
            } else {
                self.reference_node.set(&node);
            }
            self.pointer_before_reference_node.set(before);
            return Ok(Some(node));
        }
    }
}

#[derive(JSTraceable, MallocSizeOf)]
pub(crate) enum Filter {
    None,
    Callback(#[ignore_malloc_size_of = "callbacks are hard"] Rc<NodeFilter>),
}
