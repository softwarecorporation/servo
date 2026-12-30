/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::rc::Rc;

use dom_struct::dom_struct;
use html5ever::{LocalName, Namespace};
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::bindings::codegen::Bindings::MutationRecordBinding::MutationRecord_Binding::MutationRecordMethods;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::node::{Node, NodeTraits};
use crate::dom::nodelist::NodeList;
use crate::script_runtime::CanGc;

#[derive(JSTraceable, MallocSizeOf)]
pub(crate) enum OldValue {
    Owned(DOMString),
    Shared(#[conditional_malloc_size_of] Rc<DOMString>),
    Prefix(#[conditional_malloc_size_of] Rc<DomRefCell<String>>, usize),
}

#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
enum RecordData {
    Attributes {
        #[no_trace]
        name: LocalName,
        #[no_trace]
        namespace: Option<Namespace>,
        old_value: Option<OldValue>,
    },
    CharacterData(Option<OldValue>),
    ChildList {
        added: Option<Dom<Node>>,
        removed: Option<Dom<Node>>,
        next: Option<Dom<Node>>,
        prev: Option<Dom<Node>>,
    },
}

#[dom_struct]
pub(crate) struct MutationRecord {
    reflector_: Reflector,
    target: Dom<Node>,
    data: RecordData,
    added_nodes: MutNullableDom<NodeList>,
    removed_nodes: MutNullableDom<NodeList>,
}

impl MutationRecord {
    pub(crate) fn attribute_mutated(
        target: &Node,
        attribute_name: &LocalName,
        attribute_namespace: Option<&Namespace>,
        old_value: Option<OldValue>,
        can_gc: CanGc,
    ) -> DomRoot<MutationRecord> {
        reflect_dom_object(
            Box::new(Self::new_inherited(
                target,
                RecordData::Attributes {
                    name: attribute_name.clone(),
                    namespace: attribute_namespace.cloned(),
                    old_value,
                },
                None,
                None,
            )),
            &*target.owner_window(),
            can_gc,
        )
    }

    pub(crate) fn character_data_mutated(
        target: &Node,
        old_value: Option<OldValue>,
        can_gc: CanGc,
    ) -> DomRoot<MutationRecord> {
        reflect_dom_object(
            Box::new(Self::new_inherited(
                target,
                RecordData::CharacterData(old_value),
                None,
                None,
            )),
            &*target.owner_window(),
            can_gc,
        )
    }

    pub(crate) fn child_list_mutated(
        target: &Node,
        added_nodes: Option<&[&Node]>,
        removed_nodes: Option<&[&Node]>,
        next_sibling: Option<&Node>,
        prev_sibling: Option<&Node>,
        can_gc: CanGc,
    ) -> DomRoot<MutationRecord> {
        let window = target.owner_window();
        // Keep singletons inline. Larger snapshots need their own storage immediately.
        let snapshot = |nodes: &[&Node]| {
            (nodes.len() > 1).then(|| NodeList::new_simple_list_slice(&window, nodes, can_gc))
        };
        let added = added_nodes.and_then(snapshot);
        let removed = removed_nodes.and_then(snapshot);

        reflect_dom_object(
            Box::new(Self::new_inherited(
                target,
                RecordData::ChildList {
                    added: match added_nodes {
                        Some([node]) => Some(Dom::from_ref(*node)),
                        _ => None,
                    },
                    removed: match removed_nodes {
                        Some([node]) => Some(Dom::from_ref(*node)),
                        _ => None,
                    },
                    next: next_sibling.map(Dom::from_ref),
                    prev: prev_sibling.map(Dom::from_ref),
                },
                added.as_deref(),
                removed.as_deref(),
            )),
            &*window,
            can_gc,
        )
    }

    #[cfg_attr(crown, expect(crown::unrooted_must_root))]
    fn new_inherited(
        target: &Node,
        data: RecordData,
        added_nodes: Option<&NodeList>,
        removed_nodes: Option<&NodeList>,
    ) -> MutationRecord {
        MutationRecord {
            reflector_: Reflector::new(),
            target: Dom::from_ref(target),
            data,
            added_nodes: MutNullableDom::new(added_nodes),
            removed_nodes: MutNullableDom::new(removed_nodes),
        }
    }

    fn snapshot_list(&self, node: Option<&Node>) -> DomRoot<NodeList> {
        // Adoption can change the target's window, but not the record's realm.
        let global = self.global();
        let window = global.as_window();
        let can_gc = CanGc::deprecated_note();
        match node {
            Some(node) => NodeList::new_simple_list_slice(window, &[node], can_gc),
            None => NodeList::empty(window, can_gc),
        }
    }
}

impl MutationRecordMethods<crate::DomTypeHolder> for MutationRecord {
    /// <https://dom.spec.whatwg.org/#dom-mutationrecord-type>
    fn Type(&self) -> DOMString {
        DOMString::from(match self.data {
            RecordData::Attributes { .. } => "attributes",
            RecordData::CharacterData(_) => "characterData",
            RecordData::ChildList { .. } => "childList",
        })
    }

    /// <https://dom.spec.whatwg.org/#dom-mutationrecord-target>
    fn Target(&self) -> DomRoot<Node> {
        DomRoot::from_ref(&*self.target)
    }

    /// <https://dom.spec.whatwg.org/#dom-mutationrecord-attributename>
    fn GetAttributeName(&self) -> Option<DOMString> {
        match &self.data {
            RecordData::Attributes { name, .. } => Some(DOMString::from(&**name)),
            _ => None,
        }
    }

    /// <https://dom.spec.whatwg.org/#dom-mutationrecord-attributenamespace>
    fn GetAttributeNamespace(&self) -> Option<DOMString> {
        match &self.data {
            RecordData::Attributes { namespace, .. } => namespace.as_deref().map(DOMString::from),
            _ => None,
        }
    }

    /// <https://dom.spec.whatwg.org/#dom-mutationrecord-oldvalue>
    fn GetOldValue(&self) -> Option<DOMString> {
        let old_value = match &self.data {
            RecordData::Attributes { old_value, .. } | RecordData::CharacterData(old_value) => {
                old_value
            }
            RecordData::ChildList { .. } => return None,
        };
        old_value.as_ref().map(|old| match old {
            OldValue::Owned(value) => value.clone(),
            OldValue::Shared(value) => value.as_ref().clone(),
            OldValue::Prefix(buffer, end) => DOMString::from(&buffer.borrow()[..*end]),
        })
    }

    /// <https://dom.spec.whatwg.org/#dom-mutationrecord-addednodes>
    fn AddedNodes(&self) -> DomRoot<NodeList> {
        self.added_nodes.or_init(|| {
            self.snapshot_list(match &self.data {
                RecordData::ChildList { added, .. } => added.as_deref(),
                _ => None,
            })
        })
    }

    /// <https://dom.spec.whatwg.org/#dom-mutationrecord-removednodes>
    fn RemovedNodes(&self) -> DomRoot<NodeList> {
        self.removed_nodes.or_init(|| {
            self.snapshot_list(match &self.data {
                RecordData::ChildList { removed, .. } => removed.as_deref(),
                _ => None,
            })
        })
    }

    /// <https://dom.spec.whatwg.org/#dom-mutationrecord-previoussibling>
    fn GetPreviousSibling(&self) -> Option<DomRoot<Node>> {
        match &self.data {
            RecordData::ChildList { prev, .. } => prev.as_ref().map(Dom::as_rooted),
            _ => None,
        }
    }

    /// <https://dom.spec.whatwg.org/#dom-mutationrecord-nextsibling>
    fn GetNextSibling(&self) -> Option<DomRoot<Node>> {
        match &self.data {
            RecordData::ChildList { next, .. } => next.as_ref().map(Dom::as_rooted),
            _ => None,
        }
    }
}
