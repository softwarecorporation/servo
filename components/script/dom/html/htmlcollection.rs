/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use html5ever::{LocalName, QualName, local_name, namespace_url, ns};
use indexmap::IndexSet;
use js::context::{JSContext, NoGC};
use rustc_hash::FxBuildHasher;
use script_bindings::cell::DomRefCell;
use script_bindings::dom::UnrootedDom;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_cx};
use smallvec::SmallVec;
use style::str::split_html_space_chars;
use style::CaseSensitivityExt;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::HTMLCollectionBinding::HTMLCollectionMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{Dom, DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::bindings::trace::{HashMapTracedValues, JSTraceable};
use crate::dom::element::Element;
use crate::dom::html::htmltablecellelement::HTMLTableCellElement;
use crate::dom::html::htmltablerowelement::HTMLTableRowElement;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::{Node, NodeTraits};
use crate::dom::window::Window;

pub(crate) trait CollectionFilter: JSTraceable {
    fn filter<'a>(&self, elem: &'a Element, root: &'a Node) -> bool;
}

/// Alternative to [`CollectionFilter`] that provides elements directly via
/// a custom iterator, rather than filtering a tree traversal. This is more
/// efficient when the collection's elements can be enumerated directly
/// (e.g. `selectedOptions` iterating only the select's list of options).
pub(crate) trait CollectionSource: JSTraceable {
    fn iter<'b>(
        &'b self,
        no_gc: &'b NoGC,
        root: &'b Node,
    ) -> Box<dyn Iterator<Item = UnrootedDom<'b, Element>> + 'b>;

    /// Return the adjacent member in source order, or None to fall back to iter().
    fn adjacent(&self, _current: &Node, _forward: bool) -> Option<DomRoot<Element>> {
        None
    }
}

/// How a collection enumerates its elements.
#[derive(JSTraceable)]
enum CollectionKind {
    /// Filter elements from a subtree traversal of the root node.
    Filter(Box<dyn CollectionFilter>),
    /// Provide elements directly via a custom iterator.
    Source(Box<dyn CollectionSource>),
}

/// An optional `u32`, using `u32::MAX` to represent None.  It would be nicer
/// just to use `Option<u32>` for this, but that would produce word alignment
/// issues since `Option<u32>` uses 33 bits.
#[derive(Clone, Copy, JSTraceable, MallocSizeOf)]
struct OptionU32 {
    bits: u32,
}

impl OptionU32 {
    fn to_option(self) -> Option<u32> {
        if self.bits == u32::MAX {
            None
        } else {
            Some(self.bits)
        }
    }

    fn some(bits: u32) -> OptionU32 {
        assert_ne!(bits, u32::MAX);
        OptionU32 { bits }
    }

    fn none() -> OptionU32 {
        OptionU32 { bits: u32::MAX }
    }
}

#[derive(JSTraceable, MallocSizeOf)]
struct NamedPrefix {
    first: HashMapTracedValues<Atom, Dom<Element>, FxBuildHasher>,
    // None means the scan reached the end, including for a missing name.
    after: Option<Dom<Node>>,
}

#[dom_struct]
pub(crate) struct HTMLCollection {
    reflector_: Reflector,
    root: Dom<Node>,
    #[ignore_malloc_size_of = "Trait objects cannot be sized"]
    kind: CollectionKind,
    // Two positions let interleaved scans advance independently without
    // retaining an index of every match in the subtree.
    cached_version: Cell<u64>,
    cursor_elements: [MutNullableDom<Element>; 2],
    cursor_indices: [Cell<OptionU32>; 2],
    next_cursor: Cell<bool>,
    tag_or_class: bool,
    tracks_membership: Cell<bool>,
    cached_length: Cell<OptionU32>,
    searched_names: Cell<bool>,
    names: DomRefCell<Option<Box<NamedPrefix>>>,
}

impl HTMLCollection {
    fn new_inherited_with_kind(root: &Node, kind: CollectionKind) -> HTMLCollection {
        HTMLCollection {
            reflector_: Reflector::new(),
            root: Dom::from_ref(root),
            kind,
            // Default values for the cache
            cached_version: Cell::new(root.inclusive_descendants_version()),
            cursor_elements: Default::default(),
            cursor_indices: std::array::from_fn(|_| Cell::new(OptionU32::none())),
            next_cursor: Cell::new(false),
            tag_or_class: false,
            tracks_membership: Cell::new(false),
            cached_length: Cell::new(OptionU32::none()),
            searched_names: Cell::new(false),
            names: Default::default(),
        }
    }

    pub(crate) fn new_inherited(
        root: &Node,
        filter: Box<dyn CollectionFilter + 'static>,
    ) -> HTMLCollection {
        Self::new_inherited_with_kind(root, CollectionKind::Filter(filter))
    }

    pub(crate) fn new_inherited_with_source(
        root: &Node,
        source: Box<dyn CollectionSource + 'static>,
    ) -> HTMLCollection {
        Self::new_inherited_with_kind(root, CollectionKind::Source(source))
    }

    /// Returns a collection which is always empty.
    pub(crate) fn always_empty(
        cx: &mut js::context::JSContext,
        window: &Window,
        root: &Node,
    ) -> DomRoot<Self> {
        #[derive(JSTraceable)]
        struct NoFilter;
        impl CollectionFilter for NoFilter {
            fn filter<'a>(&self, _: &'a Element, _: &'a Node) -> bool {
                false
            }
        }

        Self::new(cx, window, root, Box::new(NoFilter))
    }

    pub(crate) fn new(
        cx: &mut js::context::JSContext,
        window: &Window,
        root: &Node,
        filter: Box<dyn CollectionFilter + 'static>,
    ) -> DomRoot<Self> {
        reflect_dom_object_with_cx(Box::new(Self::new_inherited(root, filter)), window, cx)
    }

    /// Create a new  [`HTMLCollection`] that just filters element using a static function.
    pub(crate) fn new_with_filter_fn(
        cx: &mut js::context::JSContext,
        window: &Window,
        root: &Node,
        filter_function: fn(&Element, &Node) -> bool,
    ) -> DomRoot<Self> {
        // The function *must* be static so that it never holds references to DOM objects, which
        // would cause issues with garbage collection -- since it isn't traced.
        #[derive(JSTraceable, MallocSizeOf)]
        pub(crate) struct StaticFunctionFilter(
            #[no_trace]
            #[ignore_malloc_size_of = "Static function pointer"]
            fn(&Element, &Node) -> bool,
        );
        impl CollectionFilter for StaticFunctionFilter {
            fn filter(&self, element: &Element, root: &Node) -> bool {
                (self.0)(element, root)
            }
        }
        Self::new(
            cx,
            window,
            root,
            Box::new(StaticFunctionFilter(filter_function)),
        )
    }

    pub(crate) fn create(
        cx: &mut js::context::JSContext,
        window: &Window,
        root: &Node,
        filter: Box<dyn CollectionFilter + 'static>,
    ) -> DomRoot<Self> {
        Self::new(cx, window, root, filter)
    }

    fn for_tag_or_class(
        cx: &mut JSContext,
        window: &Window,
        root: &Node,
        filter: Box<dyn CollectionFilter>,
    ) -> DomRoot<Self> {
        let mut collection = Self::new_inherited(root, filter);
        collection.tag_or_class = true;
        reflect_dom_object_with_cx(Box::new(collection), window, cx)
    }

    /// Create a new [`HTMLCollection`] backed by a custom element source.
    pub(crate) fn new_with_source(
        cx: &mut js::context::JSContext,
        window: &Window,
        root: &Node,
        source: Box<dyn CollectionSource + 'static>,
    ) -> DomRoot<Self> {
        reflect_dom_object_with_cx(
            Box::new(Self::new_inherited_with_source(root, source)),
            window,
            cx,
        )
    }

    pub(crate) fn track_tag_and_class_version(&self) {
        self.tracks_membership.set(true);
        self.cached_version.set(self.root.tag_and_class_version());
    }

    fn validate_cache(&self) {
        // Clear the cache if the root version is different from our cached version
        let cached_version = self.cached_version.get();
        let curr_version = if self.tracks_membership.get() {
            self.root.tag_and_class_version()
        } else {
            self.root.inclusive_descendants_version()
        };
        if curr_version != cached_version {
            // Tag and class queries defer root tracking until a read after a change.
            // Switching counters still invalidates, even if their values coincide.
            if self.tag_or_class && !self.tracks_membership.get() {
                self.track_tag_and_class_version();
            } else {
                self.cached_version.set(curr_version);
            }
            // ParentNode.children gets its membership invalidated at the link
            // change. Descendant edits can still change named lookups.
            if self.root.is_children_collection(self) {
                self.invalidate_names();
            } else {
                self.invalidate_membership();
            }
        }
    }

    fn invalidate_names(&self) {
        self.searched_names.set(false);
        self.names.borrow_mut().take();
    }

    pub(crate) fn invalidate_membership(&self) {
        for (element, index) in self.cursor_elements.iter().zip(&self.cursor_indices) {
            element.set(None);
            index.set(OptionU32::none());
        }
        self.cached_length.set(OptionU32::none());
        self.invalidate_names();
    }

    fn set_cached_cursor(
        &self,
        index: u32,
        element: Option<DomRoot<Element>>,
    ) -> Option<DomRoot<Element>> {
        if let Some(element) = element {
            let slot = self.next_cursor.get() as usize;
            self.cursor_indices[slot].set(OptionU32::some(index));
            self.cursor_elements[slot].set(Some(&element));
            self.next_cursor
                .set(slot == 0 && matches!(self.kind, CollectionKind::Filter(_)));
            Some(element)
        } else {
            None
        }
    }

    /// Only for a table or section's rows collection containing this row.
    pub(super) fn row_index(&self, no_gc: &NoGC, row: &HTMLTableRowElement) -> i32 {
        let target = row.upcast::<Element>();
        self.table_index(no_gc, target, || {
            self.elements_iter(no_gc)
                .position(|element| (&element as &Element) == target)
        })
    }

    /// Only for the parent row's cells collection.
    pub(super) fn cell_index(&self, no_gc: &NoGC, cell: &HTMLTableCellElement) -> i32 {
        self.table_index(no_gc, cell.upcast(), || {
            // Count direct siblings without descending into cell contents.
            let index = cell
                .upcast::<Node>()
                .inclusively_preceding_siblings_unrooted(no_gc)
                .skip(1)
                .filter(|node| node.is::<HTMLTableCellElement>())
                .count();
            Some(index)
        })
    }

    fn table_index(
        &self,
        no_gc: &NoGC,
        target: &Element,
        fallback: impl FnOnce() -> Option<usize>,
    ) -> i32 {
        self.validate_cache();
        // Adjacent sibling rows stay adjacent in table order. Never skip a
        // section between direct rows: its body rows may intervene.
        let node = target.upcast::<Node>();
        let cursors = || {
            self.cursor_elements
                .iter()
                .zip(&self.cursor_indices)
                .filter_map(|(cursor, index)| {
                    let position = index.get().to_option()?;
                    Some((cursor.get_unrooted(no_gc)?, position))
                })
        };
        let mut previous = None;
        let mut adjacent = None;
        for (element, position) in cursors() {
            if element == *target {
                return position as i32;
            }
            let sibling = previous.get_or_insert_with(|| {
                node.inclusively_preceding_siblings_unrooted(no_gc)
                    .skip(1)
                    .find_map(UnrootedDom::downcast::<Element>)
            });
            if sibling.as_ref() == Some(&element) {
                adjacent = Some(position + 1);
            }
        }
        // Only a populated cursor that missed in the forward direction can
        // help a reverse walk. A cold or invalidated collection skips both.
        if adjacent.is_none() && previous.is_some() {
            let following = node
                .inclusively_following_siblings_unrooted(no_gc)
                .skip(1)
                .find_map(UnrootedDom::downcast::<Element>);
            adjacent = cursors()
                .find(|(element, _)| following.as_ref() == Some(element))
                .and_then(|(_, position)| position.checked_sub(1));
        }
        let Some(index) = adjacent.or_else(|| fallback().map(|i| i as u32)) else {
            return -1;
        };
        let _ = self.set_cached_cursor(index, Some(DomRoot::from_ref(target)));
        index as i32
    }

    /// <https://dom.spec.whatwg.org/#concept-getelementsbytagname>
    pub(crate) fn by_qualified_name(
        cx: &mut js::context::JSContext,
        window: &Window,
        root: &Node,
        qualified_name: LocalName,
    ) -> DomRoot<HTMLCollection> {
        // case 1
        if qualified_name == local_name!("*") {
            #[derive(JSTraceable, MallocSizeOf)]
            struct AllFilter;
            impl CollectionFilter for AllFilter {
                fn filter(&self, _elem: &Element, _root: &Node) -> bool {
                    true
                }
            }
            return Self::for_tag_or_class(cx, window, root, Box::new(AllFilter));
        }

        #[derive(JSTraceable, MallocSizeOf)]
        struct HtmlDocumentFilter {
            #[no_trace]
            qualified_name: LocalName,
            #[no_trace]
            html_qualified_name: LocalName,
        }
        impl CollectionFilter for HtmlDocumentFilter {
            fn filter(&self, elem: &Element, _root: &Node) -> bool {
                if elem.namespace() == &ns!(html) {
                    // case 2
                    HTMLCollection::match_element(elem, &self.html_qualified_name)
                } else {
                    // case 2 and 3
                    HTMLCollection::match_element(elem, &self.qualified_name)
                }
            }
        }

        // Adoption changes the root's document, not an existing list's matching rules.
        let filter = HtmlDocumentFilter {
            html_qualified_name: if root.is_in_html_doc() {
                qualified_name.to_ascii_lowercase()
            } else {
                qualified_name.clone()
            },
            qualified_name,
        };
        Self::for_tag_or_class(cx, window, root, Box::new(filter))
    }

    fn match_element(elem: &Element, qualified_name: &LocalName) -> bool {
        match elem.prefix().as_ref() {
            None => elem.local_name() == qualified_name,
            Some(prefix) => {
                qualified_name.split_once(':') == Some((&**prefix, &**elem.local_name()))
            },
        }
    }

    pub(crate) fn by_qual_tag_name(
        cx: &mut js::context::JSContext,
        window: &Window,
        root: &Node,
        qname: QualName,
    ) -> DomRoot<HTMLCollection> {
        #[derive(JSTraceable, MallocSizeOf)]
        struct TagNameNSFilter {
            #[no_trace]
            qname: QualName,
        }
        impl CollectionFilter for TagNameNSFilter {
            fn filter(&self, elem: &Element, _root: &Node) -> bool {
                ((self.qname.ns == namespace_url!("*")) || (self.qname.ns == *elem.namespace())) &&
                    ((self.qname.local == local_name!("*")) ||
                        (self.qname.local == *elem.local_name()))
            }
        }
        let filter = TagNameNSFilter { qname };
        Self::for_tag_or_class(cx, window, root, Box::new(filter))
    }

    pub(crate) fn by_class_name(
        cx: &mut js::context::JSContext,
        window: &Window,
        root: &Node,
        classes: DOMString,
    ) -> DomRoot<HTMLCollection> {
        let class_atoms = split_html_space_chars(&classes.str())
            .map(Atom::from)
            .collect();
        HTMLCollection::by_atomic_class_name(cx, window, root, class_atoms)
    }

    pub(crate) fn by_atomic_class_name(
        cx: &mut js::context::JSContext,
        window: &Window,
        root: &Node,
        classes: Vec<Atom>,
    ) -> DomRoot<HTMLCollection> {
        #[derive(JSTraceable, MallocSizeOf)]
        struct ClassNameFilter {
            #[no_trace]
            classes: Vec<Atom>,
        }
        impl CollectionFilter for ClassNameFilter {
            fn filter(&self, elem: &Element, _root: &Node) -> bool {
                let case_sensitivity = elem
                    .owner_document()
                    .quirks_mode()
                    .classes_and_ids_case_sensitivity();

                elem.with_tokenlist_attribute(&local_name!("class"), |tokens| {
                    self.classes.iter().all(|class| {
                        tokens.iter().any(|atom| case_sensitivity.eq_atom(class, atom))
                    })
                })
            }
        }

        if classes.is_empty() {
            return HTMLCollection::always_empty(cx, window, root);
        }

        let filter = ClassNameFilter { classes };
        Self::for_tag_or_class(cx, window, root, Box::new(filter))
    }

    pub(crate) fn children(
        cx: &mut js::context::JSContext,
        window: &Window,
        root: &Node,
    ) -> DomRoot<HTMLCollection> {
        HTMLCollection::new_with_filter_fn(cx, window, root, |element, root| {
            root.is_parent_of(element.upcast())
        })
    }

    /// Iterate forwards from a node, filtering by a [`CollectionFilter`].
    /// Only usable with filter-based collections for cursor optimization.
    fn filter_iter_after<'b>(
        &'b self,
        no_gc: &'b NoGC,
        after: &'b Node,
        filter: &'b (dyn CollectionFilter + 'static),
    ) -> impl Iterator<Item = UnrootedDom<'b, Element>> + 'b {
        after
            .following_nodes_unrooted(no_gc, &self.root, ShadowIncluding::No)
            .filter_map(UnrootedDom::downcast)
            .filter(move |element| filter.filter(element, &self.root))
    }

    /// Iterate backwards from a node, filtering by a [`CollectionFilter`].
    /// Only usable with filter-based collections for cursor optimization.
    fn filter_iter_before<'a, 'b>(
        &'a self,
        no_gc: &'b NoGC,
        before: &'a Node,
        filter: &'a (dyn CollectionFilter + 'static),
    ) -> impl Iterator<Item = UnrootedDom<'b, Element>> + 'a
    where
        'b: 'a,
    {
        before
            .preceding_nodes_unrooted(no_gc, &self.root)
            .filter_map(UnrootedDom::downcast)
            .filter(move |element| filter.filter(element, &self.root))
    }

    pub(crate) fn elements_iter<'b>(
        &'b self,
        no_gc: &'b NoGC,
    ) -> Box<dyn Iterator<Item = UnrootedDom<'b, Element>> + 'b> {
        match &self.kind {
            CollectionKind::Filter(filter) => {
                Box::new(self.filter_iter_after(no_gc, &self.root, filter.as_ref()))
            },
            CollectionKind::Source(source) => source.iter(no_gc, &self.root),
        }
    }

    pub(crate) fn root_node(&self) -> DomRoot<Node> {
        DomRoot::from_ref(&self.root)
    }
}

impl HTMLCollectionMethods<crate::DomTypeHolder> for HTMLCollection {
    /// <https://dom.spec.whatwg.org/#dom-htmlcollection-length>
    fn Length(&self, cx: &JSContext) -> u32 {
        self.validate_cache();

        if let Some(cached_length) = self.cached_length.get().to_option() {
            // Cache hit
            cached_length
        } else {
            let length = if self.root.is_children_collection(self) {
                self.root.child_element_count()
            } else {
                self.elements_iter(cx.no_gc()).count() as u32
            };
            self.cached_length.set(OptionU32::some(length));
            length
        }
    }

    /// <https://dom.spec.whatwg.org/#dom-htmlcollection-item>
    fn Item(&self, cx: &JSContext, index: u32) -> Option<DomRoot<Element>> {
        self.validate_cache();

        let mut nearest = None;
        let mut distance = index;
        for (slot, position) in self.cursor_indices.iter().enumerate() {
            let Some(position) = position.get().to_option() else {
                continue;
            };
            if position == index {
                return self.cursor_elements[slot].get();
            }
            if position.abs_diff(index) <= distance {
                distance = position.abs_diff(index);
                nearest = Some((slot, position));
            }
        }

        if let (Some((slot, position)), CollectionKind::Filter(filter)) = (nearest, &self.kind) {
            let element = self.cursor_elements[slot].get().unwrap();
            let node = element.upcast::<Node>();
            let offset = (distance - 1) as usize;
            let found = if position < index {
                self.filter_iter_after(cx.no_gc(), node, filter.as_ref())
                    .nth(offset)
            } else {
                self.filter_iter_before(cx.no_gc(), node, filter.as_ref())
                    .nth(offset)
            };
            return self.set_cached_cursor(index, found.map(|node| node.as_rooted()));
        }

        if let (Some((slot, position)), CollectionKind::Source(source)) = (nearest, &self.kind) &&
            distance == 1 &&
            let Some(current) = self.cursor_elements[slot].get_unrooted(cx.no_gc()) &&
            let Some(next) = source.adjacent(current.upcast(), position < index)
        {
            return self.set_cached_cursor(index, Some(next));
        }

        // Cache miss: iterate from the beginning.
        self.set_cached_cursor(
            index,
            self.elements_iter(cx.no_gc())
                .nth(index as usize)
                .map(|node| node.as_rooted()),
        )
    }

    /// <https://dom.spec.whatwg.org/#dom-htmlcollection-nameditem>
    fn NamedItem(&self, cx: &JSContext, key: DOMString) -> Option<DomRoot<Element>> {
        // Step 1.
        if key.is_empty() {
            return None;
        }

        let key = Atom::from(key);

        // A single lookup between mutations should not allocate an index.
        // Custom sources can change independently of tree membership.
        self.validate_cache();
        if let CollectionKind::Filter(filter) = &self.kind &&
            self.searched_names.replace(true)
        {
            let mut names = self.names.borrow_mut();
            let index = names.get_or_insert_with(|| {
                Box::new(NamedPrefix {
                    first: HashMapTracedValues::new_fx(),
                    after: Some(Dom::from_ref(&*self.root)),
                })
            });
            if let Some(element) = index.first.get(&key) {
                return Some(DomRoot::from_ref(&**element));
            }
            let start = index.after.take()?;
            for element in self.filter_iter_after(cx.no_gc(), &start, filter.as_ref()) {
                let name = if element.namespace() == &ns!(html) {
                    element.get_name()
                } else {
                    None
                };
                let mut matched = false;
                for atom in [element.get_id(), name].into_iter().flatten() {
                    if !atom.is_empty() {
                        matched |= atom == key;
                        index.first.entry(atom).or_insert_with(|| Dom::from_ref(&**element));
                    }
                }
                if matched {
                    index.after = Some(Dom::from_ref(element.upcast::<Node>()));
                    return Some(element.as_rooted());
                }
            }
            return None;
        }
        self.elements_iter(cx.no_gc())
            .find(|elem| {
                elem.get_id().is_some_and(|id| id == key) ||
                    (elem.namespace() == &ns!(html) &&
                        elem.get_name().is_some_and(|id| id == key))
            })
            .map(|node| node.as_rooted())
    }

    /// <https://dom.spec.whatwg.org/#dom-htmlcollection-item>
    fn IndexedGetter(&self, cx: &JSContext, index: u32) -> Option<DomRoot<Element>> {
        self.Item(cx, index)
    }

    // check-tidy: no specs after this line
    fn NamedGetter(&self, cx: &JSContext, name: DOMString) -> Option<DomRoot<Element>> {
        self.NamedItem(cx, name)
    }

    /// <https://dom.spec.whatwg.org/#interface-htmlcollection>
    fn SupportedPropertyNames(&self, no_gc: &NoGC) -> Vec<DOMString> {
        // Keep short lists inline and allocate strings only for distinct atoms.
        let mut small = SmallVec::<[Atom; 8]>::new();
        let mut names = IndexSet::<Atom, FxBuildHasher>::default();

        // Step 2
        for elem in self.elements_iter(no_gc) {
            let name = if elem.namespace() == &ns!(html) {
                elem.get_name()
            } else {
                None
            };
            for atom in [elem.get_id(), name].into_iter().flatten() {
                if names.is_empty() {
                    if small.contains(&atom) {
                        continue;
                    }
                    if small.len() < small.inline_size() {
                        small.push(atom);
                        continue;
                    }
                    names.extend(small.drain(..));
                }
                names.insert(atom);
            }
        }

        // Step 3
        small
            .into_iter()
            .chain(names)
            .map(|atom| DOMString::from(&*atom))
            .collect()
    }
}
