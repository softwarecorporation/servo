/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use rustc_hash::FxBuildHasher;
use script_bindings::cell::DomRefCell;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::DocumentFragmentBinding::DocumentFragmentMethods;
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::codegen::UnionTypes::NodeOrString;
use crate::dom::bindings::error::{ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{Dom, DomRoot, LayoutDom, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::bindings::trace::HashMapTracedValues;
use crate::dom::document::Document;
use crate::dom::document::tree_ordered_index_map::{IdLookup, TreeOrderedIndexMap};
use crate::dom::element::Element;
use crate::dom::html::htmlcollection::HTMLCollection;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::Node;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::nodelist::NodeList;
use crate::dom::window::Window;

#[derive(JSTraceable, MallocSizeOf)]
enum FragmentIds {
    Shadow(TreeOrderedIndexMap),
    Detached(DomRefCell<Option<FragmentIndex>>),
}

#[derive(JSTraceable, MallocSizeOf)]
struct FragmentIndex {
    first: HashMapTracedValues<Atom, Dom<Element>, FxBuildHasher>,
    /// Resume after the last match. None means the whole fragment has been scanned.
    after: Option<Dom<Node>>,
}

/// <https://dom.spec.whatwg.org/#documentfragment>
#[dom_struct]
pub(crate) struct DocumentFragment {
    /// The [`Node`] that this [`DocumentFragment`] inherits from.
    node: Node,
    ids: FragmentIds,
    /// <https://dom.spec.whatwg.org/#concept-documentfragment-host>
    host: MutNullableDom<Element>,
}

impl DocumentFragment {
    /// Creates a new DocumentFragment.
    pub(crate) fn new_inherited(document: &Document, host: Option<&Element>) -> DocumentFragment {
        DocumentFragment {
            node: Node::new_inherited(document),
            ids: if host.is_some() {
                FragmentIds::Shadow(TreeOrderedIndexMap::id())
            } else {
                FragmentIds::Detached(Default::default())
            },
            host: MutNullableDom::new(host),
        }
    }

    pub(crate) fn new(
        cx: &mut js::context::JSContext,
        document: &Document,
    ) -> DomRoot<DocumentFragment> {
        Self::new_with_proto(cx, document, None)
    }

    fn new_with_proto(
        cx: &mut js::context::JSContext,
        document: &Document,
        proto: Option<HandleObject>,
    ) -> DomRoot<DocumentFragment> {
        Node::reflect_node_with_proto(
            cx,
            Box::new(DocumentFragment::new_inherited(document, None)),
            document,
            proto,
        )
    }

    pub(crate) fn id_map(&self) -> &TreeOrderedIndexMap {
        let FragmentIds::Shadow(map) = &self.ids else {
            unreachable!("Only shadow roots register individual IDs");
        };
        map
    }

    pub(crate) fn invalidate_fragment_ids(&self) {
        if let FragmentIds::Detached(cache) = &self.ids {
            cache.borrow_mut().take();
        }
    }

    pub(crate) fn host(&self) -> Option<DomRoot<Element>> {
        self.host.get()
    }

    pub(crate) fn set_host(&self, host: &Element) {
        self.host.set(Some(host));
    }
}

impl<'dom> LayoutDom<'dom, DocumentFragment> {
    #[inline]
    pub(crate) fn shadowroot_host_for_layout(self) -> LayoutDom<'dom, Element> {
        #[expect(unsafe_code)]
        unsafe {
            // https://dom.spec.whatwg.org/#shadowroot
            // > Shadow roots’s associated host is never null.
            self.unsafe_get()
                .host
                .get_inner_as_layout()
                .expect("Shadow roots's associated host is never null")
        }
    }
}

impl DocumentFragmentMethods<crate::DomTypeHolder> for DocumentFragment {
    /// <https://dom.spec.whatwg.org/#dom-documentfragment-documentfragment>
    fn Constructor(
        cx: &mut js::context::JSContext,
        window: &Window,
        proto: Option<HandleObject>,
    ) -> Fallible<DomRoot<DocumentFragment>> {
        let document = window.Document();

        Ok(DocumentFragment::new_with_proto(cx, &document, proto))
    }

    /// <https://dom.spec.whatwg.org/#dom-parentnode-children>
    fn Children(&self, cx: &mut js::context::JSContext) -> DomRoot<HTMLCollection> {
        self.upcast::<Node>().children_collection(cx)
    }

    /// <https://dom.spec.whatwg.org/#dom-nonelementparentnode-getelementbyid>
    fn GetElementById(&self, cx: &JSContext, id: DOMString) -> Option<DomRoot<Element>> {
        if id.is_empty() {
            return None;
        }
        let lookup = IdLookup::new(id);
        match &self.ids {
            FragmentIds::Shadow(map) => map.get_by_id(cx, self.upcast(), &lookup),
            FragmentIds::Detached(_) if lookup.key.contains('\u{fffd}') => {
                // The detached cache retains only the first element per scalar key.
                for node in self
                    .node
                    .following_nodes_unrooted(cx, &self.node, ShadowIncluding::No)
                {
                    if let Some(element) = node.downcast::<Element>() &&
                        element.get_id().as_ref() == Some(&lookup.key) &&
                        lookup.matches_units(element)
                    {
                        return Some(DomRoot::from_ref(element));
                    }
                }
                None
            },
            FragmentIds::Detached(cache) => {
                let id = lookup.key;
                // A one-off lookup near the start should not index the entire fragment.
                let mut cache = cache.borrow_mut();
                let index = cache.get_or_insert_with(|| FragmentIndex {
                    first: HashMapTracedValues::new_fx(),
                    after: Some(Dom::from_ref(&self.node)),
                });
                if let Some(element) = index.first.get(&id) {
                    return Some(DomRoot::from_ref(&**element));
                }
                let start = index.after.as_deref()?;
                for node in start.following_nodes_unrooted(cx, &self.node, ShadowIncluding::No) {
                    if let Some(element) = node.downcast::<Element>() &&
                        let Some(key) = element.get_id() && !key.is_empty()
                    {
                        let matched = key == id;
                        index.first.entry(key).or_insert_with(|| Dom::from_ref(element));
                        if matched {
                            index.after = Some(Dom::from_ref(&*node));
                            return Some(DomRoot::from_ref(element));
                        }
                    }
                }
                index.after = None;
                None
            },
        }
    }

    /// <https://dom.spec.whatwg.org/#dom-parentnode-firstelementchild>
    fn GetFirstElementChild(&self) -> Option<DomRoot<Element>> {
        self.upcast::<Node>().child_elements().next()
    }

    /// <https://dom.spec.whatwg.org/#dom-parentnode-lastelementchild>
    fn GetLastElementChild(&self) -> Option<DomRoot<Element>> {
        self.upcast::<Node>()
            .rev_children()
            .find_map(DomRoot::downcast::<Element>)
    }

    /// <https://dom.spec.whatwg.org/#dom-parentnode-childelementcount>
    fn ChildElementCount(&self) -> u32 {
        self.upcast::<Node>().child_element_count()
    }

    /// <https://dom.spec.whatwg.org/#dom-parentnode-prepend>
    fn Prepend(&self, cx: &mut JSContext, nodes: Vec<NodeOrString>) -> ErrorResult {
        self.upcast::<Node>().prepend(cx, nodes)
    }

    /// <https://dom.spec.whatwg.org/#dom-parentnode-append>
    fn Append(&self, cx: &mut JSContext, nodes: Vec<NodeOrString>) -> ErrorResult {
        self.upcast::<Node>().append(cx, nodes)
    }

    /// <https://dom.spec.whatwg.org/#dom-parentnode-replacechildren>
    fn ReplaceChildren(&self, cx: &mut JSContext, nodes: Vec<NodeOrString>) -> ErrorResult {
        self.upcast::<Node>().replace_children(cx, nodes)
    }

    /// <https://dom.spec.whatwg.org/#dom-parentnode-movebefore>
    fn MoveBefore(&self, cx: &mut JSContext, node: &Node, child: Option<&Node>) -> ErrorResult {
        self.upcast::<Node>().move_before(cx, node, child)
    }

    /// <https://dom.spec.whatwg.org/#dom-parentnode-queryselector>
    fn QuerySelector(
        &self,
        cx: &mut JSContext,
        selectors: DOMString,
    ) -> Fallible<Option<DomRoot<Element>>> {
        self.upcast::<Node>().query_selector(cx.no_gc(), selectors)
    }

    /// <https://dom.spec.whatwg.org/#dom-parentnode-queryselectorall>
    fn QuerySelectorAll(
        &self,
        cx: &mut JSContext,
        selectors: DOMString,
    ) -> Fallible<DomRoot<NodeList>> {
        self.upcast::<Node>()
            .query_selector_all(cx.no_gc(), selectors)
    }
}

impl VirtualMethods for DocumentFragment {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<Node>() as &dyn VirtualMethods)
    }
}
