/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, LazyCell};
use std::collections::HashMap;
use std::rc::Rc;

use dom_struct::dom_struct;
use html5ever::{LocalName, Namespace, ns};
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_proto_and_cx};
use style::attr::AttrValue;

use crate::dom::bindings::codegen::Bindings::CharacterDataBinding::CharacterDataMethods;
use crate::dom::bindings::codegen::Bindings::MutationObserverBinding::MutationObserver_Binding::MutationObserverMethods;
use crate::dom::bindings::codegen::Bindings::MutationObserverBinding::{
    MutationCallback, MutationObserverInit,
};
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::characterdata::{AppendSnapshots, CharacterData};
use crate::dom::globalscope::GlobalScope;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::mutationrecord::{MutationRecord, OldValue};
use crate::dom::node::Node;
use crate::dom::window::Window;
use crate::script_mutation_observers::ScriptMutationObservers;
use crate::script_runtime::CanGc;
use crate::script_thread::ScriptThread;

#[dom_struct]
pub(crate) struct MutationObserver {
    reflector_: Reflector,
    #[conditional_malloc_size_of]
    callback: Rc<MutationCallback>,
    record_queue: DomRefCell<Vec<Dom<MutationRecord>>>,
    pending: Cell<bool>,
    creation_index: u64,
    node_list: DomRefCell<Vec<Dom<Node>>>,
    transient_nodes: DomRefCell<Vec<Dom<Node>>>,
}

// Checking the kind must not force a lazy old value.
pub(crate) enum MutationKind {
    Attribute,
    CharacterData,
    ChildList,
}

pub(crate) enum Mutation<'a> {
    Attribute {
        name: LocalName,
        namespace: Namespace,
        old_value: Option<&'a AttrValue>,
        old_units: Option<&'a DOMString>,
    },
    CharacterData {
        data: &'a CharacterData,
        snapshots: Option<&'a AppendSnapshots>,
    },
    ChildList {
        added: Option<&'a [&'a Node]>,
        removed: Option<&'a [&'a Node]>,
        prev: Option<&'a Node>,
        next: Option<&'a Node>,
    },
}

#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct RegisteredObserver {
    pub(crate) observer: Dom<MutationObserver>,
    options: ObserverOptions,
    // The original observe() target, even after another removal inside a detached tree.
    transient_source: Option<Dom<Node>>,
}

#[derive(Clone, JSTraceable, MallocSizeOf)]
pub(crate) struct ObserverOptions {
    attribute_old_value: bool,
    attributes: bool,
    character_data: bool,
    character_data_old_value: bool,
    child_list: bool,
    subtree: bool,
    // Transient registrations share the filter snapshot until delivery.
    #[conditional_malloc_size_of]
    attribute_filter: Option<Rc<Vec<DOMString>>>,
}

impl ObserverOptions {
    fn update_subtree_counts(&self, observers: &ScriptMutationObservers, add: bool) {
        if !self.subtree {
            return;
        }
        for (enabled, count) in [
            (self.attributes, &observers.subtree_attributes),
            (self.character_data, &observers.subtree_character_data),
            (self.child_list, &observers.subtree_child_list),
        ] {
            if enabled {
                count.set(if add { count.get() + 1 } else { count.get() - 1 });
            }
        }
    }
}

impl MutationObserver {
    fn new_with_proto(
        cx: &mut JSContext,
        global: &Window,
        proto: Option<HandleObject>,
        callback: Rc<MutationCallback>,
    ) -> DomRoot<MutationObserver> {
        let boxed_observer = Box::new(MutationObserver::new_inherited(callback));
        reflect_dom_object_with_proto_and_cx(boxed_observer, global, proto, cx)
    }

    fn new_inherited(callback: Rc<MutationCallback>) -> MutationObserver {
        MutationObserver {
            reflector_: Reflector::new(),
            callback,
            record_queue: DomRefCell::new(vec![]),
            pending: Cell::new(false),
            creation_index: ScriptThread::mutation_observers().allocate_creation_index(),
            node_list: DomRefCell::new(vec![]),
            transient_nodes: DomRefCell::new(vec![]),
        }
    }

    // https://dom.spec.whatwg.org/#concept-node-remove step 15
    pub(crate) fn register_transients(parent: &Node, removed: &Node) {
        let observers = ScriptThread::mutation_observers();
        // Removal can expose later edits of any kind in the detached subtree.
        if observers.subtree_attributes.get() == 0 &&
            observers.subtree_character_data.get() == 0 &&
            observers.subtree_child_list.get() == 0
        {
            return;
        }
        let mut added = false;
        let cx = GlobalScope::get_cx();
        for ancestor in parent.inclusive_ancestors_unrooted(cx.no_gc(), ShadowIncluding::No) {
            let Some(list) = ancestor.registered_mutation_observers() else {
                continue;
            };
            for entry in list.iter().filter(|entry| entry.options.subtree) {
                let source = entry.transient_source.as_deref().unwrap_or(&**ancestor);
                let mut registrations = removed.registered_mutation_observers_mut();
                if registrations.iter().any(|r| {
                    r.observer == entry.observer && r.transient_source.as_deref() == Some(source)
                }) {
                    continue;
                }
                let observer = &*entry.observer;
                if !registrations.iter().any(|r| r.observer == observer && r.transient_source.is_some()) {
                    observer.transient_nodes.borrow_mut().push(Dom::from_ref(removed));
                }
                registrations.push(RegisteredObserver {
                    observer: entry.observer.clone(),
                    options: entry.options.clone(),
                    transient_source: Some(Dom::from_ref(source)),
                });
                observers.add_mutation_observer(observer);
                added = true;
            }
        }
        // Even an attributes-only observer needs cleanup without a childList record.
        if added {
            observers.queue_mutation_observer_microtask();
        }
    }

    pub(crate) fn clear_transients(&self, source: Option<&Node>) {
        self.transient_nodes.borrow_mut().retain(|node| {
            let mut registrations = node.registered_mutation_observers_mut();
            registrations.retain(|r| {
                r.observer != self || r.transient_source.is_none() ||
                    (source.is_some() && r.transient_source.as_deref() != source)
            });
            registrations.iter().any(|r| r.observer == self && r.transient_source.is_some())
        });
    }

    pub(crate) fn creation_index(&self) -> u64 {
        self.creation_index
    }

    pub(crate) fn replace_pending(&self, pending: bool) -> bool {
        self.pending.replace(pending)
    }

    pub(crate) fn record_queue(&self) -> &DomRefCell<Vec<Dom<MutationRecord>>> {
        &self.record_queue
    }

    pub(crate) fn callback(&self) -> &Rc<MutationCallback> {
        &self.callback
    }

    /// <https://dom.spec.whatwg.org/#queueing-a-mutation-record>
    pub(crate) fn queue_a_mutation_record<'a, F>(
        target: &Node,
        kind: MutationKind,
        attr_type: LazyCell<Mutation<'a>, F>,
    ) where
        F: FnOnce() -> Mutation<'a>,
    {
        let mutation_observers = ScriptThread::mutation_observers();
        if mutation_observers.registrations.get() == 0 {
            return;
        }
        // Step 1 Let interestedObservers be an empty map.
        let mut interested_observers: HashMap<DomRoot<MutationObserver>, bool> = HashMap::new();
        let mut requesters = 0usize;

        // Step 2 Let nodes be the inclusive ancestors of target.
        // Step 3 For each node in nodes ...
        let cx = GlobalScope::get_cx();
        let subtree_count = match kind {
            MutationKind::Attribute => mutation_observers.subtree_attributes.get(),
            MutationKind::CharacterData => mutation_observers.subtree_character_data.get(),
            MutationKind::ChildList => mutation_observers.subtree_child_list.get(),
        };
        let limit = if subtree_count == 0 { 1 } else { usize::MAX };
        for node in target
            .inclusive_ancestors_unrooted(cx.no_gc(), ShadowIncluding::No)
            .take(limit)
        {
            let Some(registered) = node.registered_mutation_observers() else {
                continue;
            };

            // Step 3 ... and then for each registered of node’s registered observer list:
            for registered in &*registered {
                // 3.2 "1": node is not target and options["subtree"] is false
                if &**node != target && !registered.options.subtree {
                    continue;
                }

                let wants_old = match *attr_type {
                    // 3.2 "2", "3"
                    Mutation::Attribute {
                        ref name,
                        ref namespace,
                        ..
                    } => {
                        // 3.1.2 "2": type is "attributes" and options["attributes"] either does not exist or is false
                        if !registered.options.attributes {
                            continue;
                        }
                        // 3.1.2 "3": type is "attributes", options["attributeFilter"] exists,
                        // and options["attributeFilter"] does not contain name or namespace is non-null
                        if let Some(filter) = &registered.options.attribute_filter {
                            if *namespace != ns!() {
                                continue;
                            }
                            if !filter.iter().any(|s| s.matches_attribute_name(name)) {
                                continue;
                            }
                        }
                        registered.options.attribute_old_value
                    },
                    // 3.2 "4"
                    Mutation::CharacterData { .. } => {
                        // 3.2 "4": type is "characterData" and options["characterData"] either does not exist or is false
                        if !registered.options.character_data {
                            continue;
                        }
                        registered.options.character_data_old_value
                    },
                    // 3.2 "5"
                    Mutation::ChildList { .. } => {
                        // 3.2 "5": type is "childList" and options["childList"] is false
                        if !registered.options.child_list {
                            continue;
                        }
                        false
                    },
                };
                // Overlapping registrations still enqueue one record per observer.
                let mo = registered.observer.as_rooted();
                let requested = interested_observers.entry(mo).or_default();
                if wants_old && !*requested {
                    *requested = true;
                    requesters += 1;
                }
            }
        }

        if interested_observers.is_empty() {
            return;
        }
        let mut prefix = None;
        let mut snapshot = match *attr_type {
            _ if requesters == 0 => None,
            Mutation::Attribute {
                old_value, old_units, ..
            } => old_units.cloned().or_else(|| old_value.map(|value| DOMString::from(&**value))),
            Mutation::CharacterData { data, snapshots } => {
                prefix = snapshots.and_then(|run| run.snapshot(data));
                prefix.is_none().then(|| data.Data())
            },
            Mutation::ChildList { .. } => None,
        };
        // Outside shared prefixes, a sole requester owns the snapshot directly.
        let shared = if requesters > 1 {
            snapshot.take().map(Rc::new)
        } else {
            None
        };
        // Step 4 For each observer → mappedOldValue of interestedObservers:
        for (observer, wants_old) in interested_observers {
            let old = if !wants_old {
                None
            } else if let Some((buffer, end)) = &prefix {
                Some(OldValue::Prefix(Rc::clone(buffer), *end))
            } else if let Some(value) = &shared {
                Some(OldValue::Shared(Rc::clone(value)))
            } else {
                snapshot.take().map(OldValue::Owned)
            };
            // Step 4.1 Let record be a new MutationRecord object ...
            let record = match *attr_type {
                Mutation::Attribute {
                    ref name,
                    ref namespace,
                    ..
                } => {
                    let namespace = if *namespace != ns!() {
                        Some(namespace)
                    } else {
                        None
                    };
                    MutationRecord::attribute_mutated(
                        target,
                        name,
                        namespace,
                        old,
                        CanGc::deprecated_note(),
                    )
                },
                Mutation::CharacterData { .. } => MutationRecord::character_data_mutated(
                    target,
                    old,
                    CanGc::deprecated_note(),
                ),
                Mutation::ChildList {
                    ref added,
                    ref removed,
                    ref next,
                    ref prev,
                } => MutationRecord::child_list_mutated(
                    target,
                    *added,
                    *removed,
                    *next,
                    *prev,
                    CanGc::deprecated_note(),
                ),
            };
            // Step 4.2 Enqueue record to observer’s record queue.
            observer
                .record_queue
                .borrow_mut()
                .push(Dom::from_ref(&*record));
            // Step 4.3 Append observer to the surrounding agent’s pending mutation observers.
            mutation_observers.add_mutation_observer(&observer);
        }

        // Step 5 Queue a mutation observer microtask.
        mutation_observers.queue_mutation_observer_microtask();
    }
}

impl MutationObserverMethods<crate::DomTypeHolder> for MutationObserver {
    /// <https://dom.spec.whatwg.org/#dom-mutationobserver-mutationobserver>
    fn Constructor(
        cx: &mut JSContext,
        global: &Window,
        proto: Option<HandleObject>,
        callback: Rc<MutationCallback>,
    ) -> Fallible<DomRoot<MutationObserver>> {
        Ok(MutationObserver::new_with_proto(cx, global, proto, callback))
    }

    /// <https://dom.spec.whatwg.org/#dom-mutationobserver-observe>
    fn Observe(&self, target: &Node, options: &MutationObserverInit) -> Fallible<()> {
        let attribute_old_value = options.attributeOldValue.unwrap_or(false);
        let mut attributes = options.attributes.unwrap_or(false);
        let mut character_data = options.characterData.unwrap_or(false);
        let character_data_old_value = options.characterDataOldValue.unwrap_or(false);
        let child_list = options.childList;
        let subtree = options.subtree;

        // Step 1
        if (options.attributeOldValue.is_some() || options.attributeFilter.is_some()) &&
            options.attributes.is_none()
        {
            attributes = true;
        }

        // Step 2
        if options.characterDataOldValue.is_some() && options.characterData.is_none() {
            character_data = true;
        }

        // Step 3
        if !child_list && !attributes && !character_data {
            return Err(Error::Type(
                c"One of childList, attributes, or characterData must be true".into(),
            ));
        }

        // Step 4
        if attribute_old_value && !attributes {
            return Err(Error::Type(
                c"attributeOldValue is true but attributes is false".into(),
            ));
        }

        // Step 5
        if options.attributeFilter.is_some() && !attributes {
            return Err(Error::Type(
                c"attributeFilter is present but attributes is false".into(),
            ));
        }

        // Step 6
        if character_data_old_value && !character_data {
            return Err(Error::Type(
                c"characterDataOldValue is true but characterData is false".into(),
            ));
        }

        // Step 7
        let options = ObserverOptions {
            attributes,
            attribute_old_value,
            character_data,
            character_data_old_value,
            subtree,
            attribute_filter: options.attributeFilter.clone().map(Rc::new),
            child_list,
        };
        let observers = ScriptThread::mutation_observers();
        let mut registrations = target.registered_mutation_observers_mut();
        if let Some(entry) = registrations
            .iter_mut()
            .find(|entry| entry.transient_source.is_none() && entry.observer == self)
        {
            entry.options.update_subtree_counts(&observers, false);
            options.update_subtree_counts(&observers, true);
            entry.options = options;
            // The target may itself carry another source's transient.
            drop(registrations);
            self.clear_transients(Some(target));
        } else {
            // Step 8
            drop(registrations);
            options.update_subtree_counts(&observers, true);
            target.add_mutation_observer(RegisteredObserver {
                observer: Dom::from_ref(self),
                transient_source: None,
                options,
            });

            self.node_list.borrow_mut().push(Dom::from_ref(target));
            observers.registrations.set(observers.registrations.get() + 1);
        }

        Ok(())
    }

    /// <https://dom.spec.whatwg.org/#dom-mutationobserver-takerecords>
    fn TakeRecords(&self) -> Vec<DomRoot<MutationRecord>> {
        let records: Vec<DomRoot<MutationRecord>> = self
            .record_queue
            .borrow()
            .iter()
            .map(|record| record.as_rooted())
            .collect();
        self.record_queue.borrow_mut().clear();
        records
    }

    /// <https://dom.spec.whatwg.org/#dom-mutationobserver-disconnect>
    fn Disconnect(&self) {
        // Step 1
        self.clear_transients(None);
        let mut nodes = self.node_list.borrow_mut();
        let observers = ScriptThread::mutation_observers();
        observers.registrations.set(observers.registrations.get() - nodes.len());
        for node in nodes.iter() {
            node.registered_mutation_observers_mut().retain(|entry| {
                if entry.observer != self {
                    return true;
                }
                entry.options.update_subtree_counts(&observers, false);
                false
            });
        }
        nodes.clear();

        // Step 2
        self.record_queue.borrow_mut().clear();
    }
}
