/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::RefCell;
use std::cmp::{Ordering, PartialOrd};
use std::iter;

use app_units::Au;
use dom_struct::dom_struct;
use euclid::Rect;
use js::context::JSContext;
use js::jsapi::JSTracer;
use js::rust::HandleObject;
use layout_api::{BoxAreaType, QueryMsg};
use script_bindings::reflector::reflect_dom_object_with_proto_and_cx;
use style_traits::CSSPixel;

use crate::dom::abstractrange::{AbstractRange, BoundaryPoint, bp_position};
use crate::dom::bindings::codegen::Bindings::AbstractRangeBinding::AbstractRangeMethods;
use crate::dom::bindings::codegen::Bindings::CharacterDataBinding::CharacterDataMethods;
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::codegen::Bindings::NodeListBinding::NodeListMethods;
use crate::dom::bindings::codegen::Bindings::RangeBinding::{RangeConstants, RangeMethods};
use crate::dom::bindings::codegen::Bindings::TextBinding::TextMethods;
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::codegen::UnionTypes::TrustedHTMLOrString;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::{Castable, CharacterDataTypeId, NodeTypeId};
use crate::dom::bindings::root::{Dom, DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::bindings::trace::JSTraceable;
use crate::dom::bindings::weakref::{WeakRef, WeakRefVec};
use crate::dom::characterdata::{CharacterData, TextBuffer};
use crate::dom::document::Document;
use crate::dom::documentfragment::DocumentFragment;
use crate::dom::domrect::DOMRect;
use crate::dom::domrectlist::DOMRectList;
use crate::dom::element::Element;
use crate::dom::html::htmlscriptelement::HTMLScriptElement;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::{Node, NodeTraits};
use crate::dom::selection::Selection;
use crate::dom::text::Text;
use crate::dom::trustedtypes::trustedhtml::TrustedHTML;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct Range {
    abstract_range: AbstractRange,
    // Each document has one selection. Moving the range to a different root detaches it.
    associated_selection: MutNullableDom<Selection>,
}

pub(crate) struct ContainedChildren {
    pub(crate) first_partially_contained_child: Option<DomRoot<Node>>,
    pub(crate) last_partially_contained_child: Option<DomRoot<Node>>,
    pub(crate) contained_children: Vec<DomRoot<Node>>,
}

impl Range {
    fn new_inherited(
        start_container: &Node,
        start_offset: u32,
        end_container: &Node,
        end_offset: u32,
    ) -> Range {
        debug_assert!(start_offset <= start_container.len());
        debug_assert!(end_offset <= end_container.len());
        Range {
            abstract_range: AbstractRange::new_inherited(
                start_container,
                start_offset,
                end_container,
                end_offset,
            ),
            associated_selection: MutNullableDom::new(None),
        }
    }

    pub(crate) fn new_with_doc(
        cx: &mut JSContext,
        document: &Document,
        proto: Option<HandleObject>,
    ) -> DomRoot<Range> {
        let root = document.upcast();
        Range::new_with_proto(cx, document, proto, root, 0, root, 0)
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        document: &Document,
        start_container: &Node,
        start_offset: u32,
        end_container: &Node,
        end_offset: u32,
    ) -> DomRoot<Range> {
        Self::new_with_proto(
            cx,
            document,
            None,
            start_container,
            start_offset,
            end_container,
            end_offset,
        )
    }

    fn new_with_proto(
        cx: &mut JSContext,
        document: &Document,
        proto: Option<HandleObject>,
        start_container: &Node,
        start_offset: u32,
        end_container: &Node,
        end_offset: u32,
    ) -> DomRoot<Range> {
        let range = reflect_dom_object_with_proto_and_cx(
            Box::new(Range::new_inherited(
                start_container,
                start_offset,
                end_container,
                end_offset,
            )),
            document.window(),
            proto,
            cx,
        );
        start_container.ranges().push(WeakRef::new(&range));
        if start_container != end_container {
            end_container.ranges().push(WeakRef::new(&range));
        }
        range
    }

    /// <https://dom.spec.whatwg.org/#contained>
    pub(crate) fn contains(&self, node: &Node) -> bool {
        // > A node node is contained in a live range range if node’s root is range’s root,
        // > and (node, 0) is after range’s start, and (node, node’s length) is before range’s end.
        matches!(
            (
                bp_position(node, 0, &self.start_container(), self.start_offset()),
                bp_position(node, node.len(), &self.end_container(), self.end_offset()),
            ),
            (Some(Ordering::Greater), Some(Ordering::Less))
        )
    }

    /// <https://dom.spec.whatwg.org/#concept-range-clone>
    pub(crate) fn contained_children(&self) -> Fallible<ContainedChildren> {
        let start_node = self.start_container();
        let end_node = self.end_container();
        // Steps 5-6.
        let common_ancestor = self.CommonAncestorContainer();

        // Steps 7-10. Each boundary below the common ancestor selects one partial child.
        let partial_child = |node: &Node| {
            node.inclusive_ancestors(ShadowIncluding::No)
                .take_while(|ancestor| *ancestor != common_ancestor)
                .last()
        };
        let first_partially_contained_child = partial_child(&start_node);
        let last_partially_contained_child = partial_child(&end_node);

        // Step 11. Snapshot only the siblings between the two partial children or offsets.
        let after = |offset| Self::after_boundary(&common_ancestor, &common_ancestor, offset);
        let first = match &first_partially_contained_child {
            Some(child) => child.GetNextSibling(),
            None => after(self.start_offset()),
        };
        let siblings = iter::successors(first, |child| child.GetNextSibling());
        let contained_children: Vec<_> = if start_node == end_node {
            // Both offsets count children of the same node. Avoid a second sibling search.
            siblings.take((self.end_offset() - self.start_offset()) as usize).collect()
        } else {
            let stop = last_partially_contained_child.clone().or_else(|| after(self.end_offset()));
            siblings.take_while(|child| Some(child) != stop.as_ref()).collect()
        };

        // Step 12.
        if contained_children.iter().any(|n| n.is_doctype()) {
            return Err(Error::HierarchyRequest(None));
        }

        Ok(ContainedChildren {
            first_partially_contained_child,
            last_partially_contained_child,
            contained_children,
        })
    }

    /// <https://dom.spec.whatwg.org/#concept-range-bp-set>
    pub(crate) fn set_start(&self, node: &Node, offset: u32) {
        if self.start().node() != node || self.start_offset() != offset {
            self.report_change();
        }
        if self.start().node() != node {
            // The start container determines the range's root, including when
            // setting an end in a different tree collapses both endpoints there.
            if let Some(selection) = self.associated_selection.get() && !selection.is_in_document(node) {
                selection.clear_range();
            }
            if self.start().node() == self.end().node() {
                node.ranges().push(WeakRef::new(self));
            } else if self.end().node() == node {
                self.start_container().ranges().remove(self);
            } else {
                node.ranges()
                    .push(self.start_container().ranges().remove(self));
            }
        }
        self.start().set(node, offset);
    }

    /// <https://dom.spec.whatwg.org/#concept-range-bp-set>
    pub(crate) fn set_end(&self, node: &Node, offset: u32) {
        if self.end().node() != node || self.end_offset() != offset {
            self.report_change();
        }
        if self.end().node() != node {
            if self.end().node() == self.start().node() {
                node.ranges().push(WeakRef::new(self));
            } else if self.start().node() == node {
                self.end_container().ranges().remove(self);
            } else {
                node.ranges()
                    .push(self.end_container().ranges().remove(self));
            }
        }
        self.end().set(node, offset);
    }

    /// <https://dom.spec.whatwg.org/#dom-range-comparepointnode-offset>
    fn compare_point(&self, node: &Node, offset: u32) -> Fallible<Ordering> {
        let start_node = self.start_container();
        // Step 1. Identical nodes already share a root.
        if &*start_node != node {
            let start_root = start_node.inclusive_ancestors(ShadowIncluding::No).last();
            if start_root != node.inclusive_ancestors(ShadowIncluding::No).last() {
                return Err(Error::WrongDocument(None));
            }
        }
        if node.is_doctype() {
            // Step 2.
            return Err(Error::InvalidNodeType(None));
        }
        if offset > node.len() {
            // Step 3.
            return Err(Error::IndexSize(None));
        }
        if let Ordering::Less = bp_position(node, offset, &start_node, self.start_offset()).unwrap()
        {
            // Step 4.
            return Ok(Ordering::Less);
        }
        if let Ordering::Greater =
            bp_position(node, offset, &self.end_container(), self.end_offset()).unwrap()
        {
            // Step 5.
            return Ok(Ordering::Greater);
        }
        // Step 6.
        Ok(Ordering::Equal)
    }

    pub(crate) fn associate_selection(&self, selection: &Selection) {
        self.associated_selection.set(Some(selection));
    }

    pub(crate) fn disassociate_selection(&self) {
        self.associated_selection.set(None);
    }

    fn report_change(&self) {
        if let Some(selection) = self.associated_selection.get() {
            selection.queue_selectionchange_task();
        }
    }

    fn abstract_range(&self) -> &AbstractRange {
        &self.abstract_range
    }

    fn start(&self) -> &BoundaryPoint {
        self.abstract_range().start()
    }

    fn end(&self) -> &BoundaryPoint {
        self.abstract_range().end()
    }

    pub(crate) fn start_container(&self) -> DomRoot<Node> {
        self.abstract_range().StartContainer()
    }

    pub(crate) fn start_offset(&self) -> u32 {
        self.abstract_range().StartOffset()
    }

    pub(crate) fn end_container(&self) -> DomRoot<Node> {
        self.abstract_range().EndContainer()
    }

    pub(crate) fn end_offset(&self) -> u32 {
        self.abstract_range().EndOffset()
    }

    pub(crate) fn collapsed(&self) -> bool {
        self.abstract_range().Collapsed()
    }

    fn text_rects(window: &Window, text: &Text, from: u32, to: u32) -> layout_api::CSSPixelRectVec {
        let node = text.upcast::<Node>();
        let length = node.len();
        let range = if from == 0 && to == length {
            None
        } else if text.upcast::<CharacterData>().data().len() == length as usize {
            // Only ASCII has equal UTF-8 byte and UTF-16 code unit counts.
            Some(from as usize..to as usize)
        } else {
            let data = text.upcast::<CharacterData>().data();
            // A boundary inside a surrogate pair includes the entire character.
            let mut units = 0;
            let mut begin = 0;
            let mut finish = 0;
            for ch in data.chars() {
                if units >= to {
                    break;
                }
                units += ch.len_utf16() as u32;
                if units <= from {
                    begin += 1;
                }
                finish += 1;
            }
            Some(begin..finish)
        };
        window.layout().query_text_rects(node.to_trusted_node_address(), range)
    }

    pub(crate) fn caret_rect(cx: &mut JSContext, node: &Node, offset: u32) -> DomRoot<DOMRect> {
        let window = node.owner_window();
        let rects = if let Some(text) = node.downcast::<Text>() {
            window.layout_reflow(QueryMsg::BoxAreas);
            Self::text_rects(&window, text, offset, offset)
        } else {
            Vec::new()
        };
        Self::bounding_rect(cx, &window, rects.into_iter())
    }

    pub(crate) fn after_boundary(root: &Node, node: &Node, offset: u32) -> Option<DomRoot<Node>> {
        node.child_at(offset).or_else(|| {
            node.following_nodes(root, ShadowIncluding::No).next_skipping_children()
        })
    }

    /// Yield the outermost fully contained nodes matching the predicate.
    /// Descend through partial wrappers. Collect before mutating the tree.
    pub(crate) fn contained_subtrees(
        &self,
        eligible: impl Fn(&Node) -> bool,
    ) -> impl Iterator<Item = DomRoot<Node>> {
        let root = self.CommonAncestorContainer();
        let end = self.end_container();
        let mut next = Self::after_boundary(&root, &self.start_container(), self.start_offset());
        let stop = Self::after_boundary(&root, &end, self.end_offset());
        iter::from_fn(move || {
            while let Some(node) = next.take() {
                if stop.as_ref() == Some(&node) {
                    break;
                }
                let mut following = node.following_nodes(&root, ShadowIncluding::No);
                // Only the end boundary's ancestors can still be partially selected.
                if eligible(&node) && !node.is_inclusive_ancestor_of(&end) {
                    next = following.next_skipping_children();
                    return Some(node);
                }
                next = following.next();
            }
            None
        })
    }

    fn client_rects(&self) -> impl Iterator<Item = Rect<Au, CSSPixel>> {
        let start = self.start_container();
        let end = self.end_container();
        let root = if start == end {
            start.clone()
        } else {
            self.CommonAncestorContainer()
        };
        let first = if !start.is_connected_with_browsing_context()
            || (self.collapsed() && !start.is::<Text>())
        {
            None
        } else if start.is::<Text>() {
            Some(start.clone())
        } else {
            Self::after_boundary(&root, &start, self.start_offset())
        };
        let stop = if first.is_none() || end.is::<Text>() {
            None
        } else {
            Self::after_boundary(&root, &end, self.end_offset())
        };
        // All nodes share a document and the synchronous walk runs no author script.
        let window = start.owner_window();
        if first.is_some() && first != stop {
            window.layout_reflow(QueryMsg::BoxAreas);
        }
        let mut covered: Option<DomRoot<Node>> = None;
        let mut next = first;
        iter::from_fn(move || {
            let node = next.take()?;
            if Some(&node) == stop.as_ref() {
                return None;
            }
            let rects = if let Some(text) = node.downcast::<Text>() {
                let from = if node == start {
                    self.start_offset()
                } else {
                    0
                };
                let to = if node == end {
                    self.end_offset()
                } else {
                    node.len()
                };
                Self::text_rects(&window, text, from, to)
            } else if node.is::<Element>() && !node.is_inclusive_ancestor_of(&end) {
                let rects = window
                    .layout()
                    .query_box_areas(node.to_trusted_node_address(), BoxAreaType::Border);
                if !rects.is_empty() {
                    covered = Some(node.clone());
                }
                rects
            } else {
                Vec::new()
            };
            // Inside a fully selected box only text contributes independently,
            // including lines that overflow it. Neither boundary is inside it.
            next = if let Some(parent) = covered.as_ref() {
                if let Some(text) = node.next_text_in_subtree(parent) {
                    Some(text)
                } else {
                    let following = parent
                        .following_nodes(&root, ShadowIncluding::No)
                        .next_skipping_children();
                    covered = None;
                    following
                }
            } else if node == end && node.is::<Text>() {
                None
            } else {
                node.following_nodes(&root, ShadowIncluding::No).next()
            };
            Some(rects)
        })
        .flatten()
    }

    /// <https://dom.spec.whatwg.org/#concept-range-bp-set>
    #[expect(clippy::neg_cmp_op_on_partial_ord)]
    fn set_the_start_or_end(
        &self,
        node: &Node,
        offset: u32,
        start_or_end: StartOrEnd,
    ) -> ErrorResult {
        // Step 1. If node is a doctype, then throw an "InvalidNodeTypeError" DOMException.
        if node.is_doctype() {
            return Err(Error::InvalidNodeType(None));
        }

        // Step 2. If offset is greater than node’s length, then throw an "IndexSizeError" DOMException.
        if offset > node.len() {
            return Err(Error::IndexSize(None));
        }

        // Step 3. Let bp be the boundary point (node, offset).
        // NOTE: We don't need this part.

        match start_or_end {
            // If these steps were invoked as "set the start"
            StartOrEnd::Start => {
                // Step 4.1  If range’s root is not equal to node’s root, or if bp is after the range’s end,
                // set range’s end to bp.
                // Step 4.2 Set range’s start to bp.
                self.set_start(node, offset);
                if !(self.start() <= self.end()) {
                    self.set_end(node, offset);
                }
            },
            // If these steps were invoked as "set the end"
            StartOrEnd::End => {
                // Step 4.1 If range’s root is not equal to node’s root, or if bp is before the range’s start,
                // set range’s start to bp.
                // Step 4.2 Set range’s end to bp.
                self.set_end(node, offset);
                if !(self.end() >= self.start()) {
                    self.set_start(node, offset);
                }
            },
        }

        Ok(())
    }
}

impl std::fmt::Debug for Range {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            "[({:?}, {}) -> ({:?}, {})]",
            self.start_container(),
            self.start_offset(),
            self.end_container(),
            self.end_offset()
        )
    }
}

enum StartOrEnd {
    Start,
    End,
}

impl RangeMethods<crate::DomTypeHolder> for Range {
    /// <https://dom.spec.whatwg.org/#dom-range>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
    ) -> Fallible<DomRoot<Range>> {
        let document = window.Document();
        Ok(Range::new_with_doc(cx, &document, proto))
    }

    /// <https://dom.spec.whatwg.org/#dom-range-commonancestorcontainer>
    fn CommonAncestorContainer(&self) -> DomRoot<Node> {
        self.end_container()
            .common_ancestor(&self.start_container(), ShadowIncluding::No)
            .expect("Couldn't find common ancestor container")
    }

    /// <https://dom.spec.whatwg.org/#dom-range-setstart>
    fn SetStart(&self, node: &Node, offset: u32) -> ErrorResult {
        self.set_the_start_or_end(node, offset, StartOrEnd::Start)
    }

    /// <https://dom.spec.whatwg.org/#dom-range-setend>
    fn SetEnd(&self, node: &Node, offset: u32) -> ErrorResult {
        self.set_the_start_or_end(node, offset, StartOrEnd::End)
    }

    /// <https://dom.spec.whatwg.org/#dom-range-setstartbefore>
    fn SetStartBefore(&self, node: &Node) -> ErrorResult {
        let parent = node.GetParentNode().ok_or(Error::InvalidNodeType(None))?;
        self.SetStart(&parent, node.index())
    }

    /// <https://dom.spec.whatwg.org/#dom-range-setstartafter>
    fn SetStartAfter(&self, node: &Node) -> ErrorResult {
        let parent = node.GetParentNode().ok_or(Error::InvalidNodeType(None))?;
        self.SetStart(&parent, node.index() + 1)
    }

    /// <https://dom.spec.whatwg.org/#dom-range-setendbefore>
    fn SetEndBefore(&self, node: &Node) -> ErrorResult {
        let parent = node.GetParentNode().ok_or(Error::InvalidNodeType(None))?;
        self.SetEnd(&parent, node.index())
    }

    /// <https://dom.spec.whatwg.org/#dom-range-setendafter>
    fn SetEndAfter(&self, node: &Node) -> ErrorResult {
        let parent = node.GetParentNode().ok_or(Error::InvalidNodeType(None))?;
        self.SetEnd(&parent, node.index() + 1)
    }

    /// <https://dom.spec.whatwg.org/#dom-range-collapse>
    fn Collapse(&self, to_start: bool) {
        if to_start {
            self.set_end(&self.start_container(), self.start_offset());
        } else {
            self.set_start(&self.end_container(), self.end_offset());
        }
    }

    /// <https://dom.spec.whatwg.org/#dom-range-selectnode>
    fn SelectNode(&self, node: &Node) -> ErrorResult {
        // Steps 1, 2.
        let parent = node.GetParentNode().ok_or(Error::InvalidNodeType(None))?;
        // Step 3.
        let index = node.index();
        // Step 4.
        self.set_start(&parent, index);
        // Step 5.
        self.set_end(&parent, index + 1);
        Ok(())
    }

    /// <https://dom.spec.whatwg.org/#dom-range-selectnodecontents>
    fn SelectNodeContents(&self, node: &Node) -> ErrorResult {
        if node.is_doctype() {
            // Step 1.
            return Err(Error::InvalidNodeType(None));
        }
        // Step 2.
        let length = node.len();
        // Step 3.
        self.set_start(node, 0);
        // Step 4.
        self.set_end(node, length);
        Ok(())
    }

    /// <https://dom.spec.whatwg.org/#dom-range-compareboundarypoints>
    fn CompareBoundaryPoints(&self, how: u16, other: &Range) -> Fallible<i16> {
        if how > RangeConstants::END_TO_START {
            // Step 1.
            return Err(Error::NotSupported(None));
        }
        let this_root = self
            .start_container()
            .inclusive_ancestors(ShadowIncluding::No)
            .last()
            .unwrap();
        let other_root = other
            .start_container()
            .inclusive_ancestors(ShadowIncluding::No)
            .last()
            .unwrap();
        if this_root != other_root {
            // Step 2.
            return Err(Error::WrongDocument(None));
        }
        // Step 3.
        let (this_point, other_point) = match how {
            RangeConstants::START_TO_START => (self.start(), other.start()),
            RangeConstants::START_TO_END => (self.end(), other.start()),
            RangeConstants::END_TO_END => (self.end(), other.end()),
            RangeConstants::END_TO_START => (self.start(), other.end()),
            _ => unreachable!(),
        };
        // step 4.
        match this_point.partial_cmp(other_point).unwrap() {
            Ordering::Less => Ok(-1),
            Ordering::Equal => Ok(0),
            Ordering::Greater => Ok(1),
        }
    }

    /// <https://dom.spec.whatwg.org/#dom-range-clonerange>
    fn CloneRange(&self, cx: &mut JSContext) -> DomRoot<Range> {
        let start_node = self.start_container();
        let owner_doc = start_node.owner_doc();
        Range::new(
            cx,
            &owner_doc,
            &start_node,
            self.start_offset(),
            &self.end_container(),
            self.end_offset(),
        )
    }

    /// <https://dom.spec.whatwg.org/#dom-range-ispointinrange>
    fn IsPointInRange(&self, node: &Node, offset: u32) -> Fallible<bool> {
        match self.compare_point(node, offset) {
            Ok(Ordering::Less) => Ok(false),
            Ok(Ordering::Equal) => Ok(true),
            Ok(Ordering::Greater) => Ok(false),
            Err(Error::WrongDocument(None)) => {
                // Step 2.
                Ok(false)
            },
            Err(error) => Err(error),
        }
    }

    /// <https://dom.spec.whatwg.org/#dom-range-comparepoint>
    fn ComparePoint(&self, node: &Node, offset: u32) -> Fallible<i16> {
        self.compare_point(node, offset).map(|order| match order {
            Ordering::Less => -1,
            Ordering::Equal => 0,
            Ordering::Greater => 1,
        })
    }

    /// <https://dom.spec.whatwg.org/#dom-range-intersectsnode>
    fn IntersectsNode(&self, node: &Node) -> bool {
        let start_node = self.start_container();
        let start_node_root = self
            .start_container()
            .inclusive_ancestors(ShadowIncluding::No)
            .last()
            .unwrap();
        let node_root = node
            .inclusive_ancestors(ShadowIncluding::No)
            .last()
            .unwrap();
        if start_node_root != node_root {
            // Step 1.
            return false;
        }
        let parent = match node.GetParentNode() {
            Some(parent) => parent,
            None => {
                // Step 3.
                return true;
            },
        };
        // Step 4.
        let offset = node.index();
        // Step 5.
        Ordering::Greater ==
            bp_position(&parent, offset + 1, &start_node, self.start_offset()).unwrap() &&
            Ordering::Less ==
                bp_position(&parent, offset, &self.end_container(), self.end_offset())
                    .unwrap()
    }

    /// <https://dom.spec.whatwg.org/#dom-range-clonecontents>
    /// <https://dom.spec.whatwg.org/#concept-range-clone>
    fn CloneContents(&self, cx: &mut JSContext) -> Fallible<DomRoot<DocumentFragment>> {
        // Step 3.
        let start_node = self.start_container();
        let start_offset = self.start_offset();
        let end_node = self.end_container();
        let end_offset = self.end_offset();

        // Step 1.
        let fragment = DocumentFragment::new(cx, &start_node.owner_doc());

        // Step 2.
        if self.start() == self.end() {
            return Ok(fragment);
        }

        if end_node == start_node &&
            let Some(cdata) = start_node.downcast::<CharacterData>()
        {
            // Steps 4.1-2.
            let data = cdata
                .SubstringData(start_offset, end_offset - start_offset)
                .unwrap();
            let clone = cdata.clone_with_data(cx, data, &start_node.owner_doc());
            // Step 4.3.
            fragment.upcast::<Node>().AppendChild(cx, &clone)?;
            // Step 4.4
            return Ok(fragment);
        }

        // Steps 5-12.
        let ContainedChildren {
            first_partially_contained_child,
            last_partially_contained_child,
            contained_children,
        } = self.contained_children()?;

        if let Some(child) = first_partially_contained_child {
            // Step 13.
            if let Some(cdata) = child.downcast::<CharacterData>() {
                assert!(child == start_node);
                // Steps 13.1-2.
                let data = cdata
                    .SubstringData(start_offset, start_node.len() - start_offset)
                    .unwrap();
                let clone = cdata.clone_with_data(cx, data, &start_node.owner_doc());
                // Step 13.3.
                fragment.upcast::<Node>().AppendChild(cx, &clone)?;
            } else {
                // Step 14.1.
                let clone = child.CloneNode(cx, /* deep */ false)?;
                // Step 14.2.
                fragment.upcast::<Node>().AppendChild(cx, &clone)?;
                // Step 14.3.
                let subrange = Range::new(
                    cx,
                    &clone.owner_doc(),
                    &start_node,
                    start_offset,
                    &child,
                    child.len(),
                );
                // Step 14.4.
                let subfragment = subrange.CloneContents(cx)?;
                // Step 14.5.
                clone.AppendChild(cx, subfragment.upcast())?;
            }
        }

        // Step 15.
        for child in contained_children {
            // Step 15.1.
            let clone = child.CloneNode(cx, /* deep */ true)?;
            // Step 15.2.
            fragment.upcast::<Node>().AppendChild(cx, &clone)?;
        }

        if let Some(child) = last_partially_contained_child {
            // Step 16.
            if let Some(cdata) = child.downcast::<CharacterData>() {
                assert!(child == end_node);
                // Steps 16.1-2.
                let data = cdata.SubstringData(0, end_offset).unwrap();
                let clone = cdata.clone_with_data(cx, data, &start_node.owner_doc());
                // Step 16.3.
                fragment.upcast::<Node>().AppendChild(cx, &clone)?;
            } else {
                // Step 17.1.
                let clone = child.CloneNode(cx, /* deep */ false)?;
                // Step 17.2.
                fragment.upcast::<Node>().AppendChild(cx, &clone)?;
                // Step 17.3.
                let subrange = Range::new(cx, &clone.owner_doc(), &child, 0, &end_node, end_offset);
                // Step 17.4.
                let subfragment = subrange.CloneContents(cx)?;
                // Step 17.5.
                clone.AppendChild(cx, subfragment.upcast())?;
            }
        }

        // Step 18.
        Ok(fragment)
    }

    /// <https://dom.spec.whatwg.org/#dom-range-extractcontents>
    /// <https://dom.spec.whatwg.org/#concept-range-extract>
    fn ExtractContents(&self, cx: &mut JSContext) -> Fallible<DomRoot<DocumentFragment>> {
        // Step 3.
        let start_node = self.start_container();
        let start_offset = self.start_offset();
        let end_node = self.end_container();
        let end_offset = self.end_offset();

        // Step 1.
        let fragment = DocumentFragment::new(cx, &start_node.owner_doc());

        // Step 2.
        if self.collapsed() {
            return Ok(fragment);
        }

        if end_node == start_node &&
            let Some(end_data) = end_node.downcast::<CharacterData>()
        {
            // Step 4.1.
            let clone = end_node.CloneNode(cx, /* deep */ true)?;
            // Step 4.2.
            let text = end_data.SubstringData(start_offset, end_offset - start_offset);
            clone
                .downcast::<CharacterData>()
                .unwrap()
                .SetData(cx, text.unwrap());
            // Step 4.3.
            fragment.upcast::<Node>().AppendChild(cx, &clone)?;
            // Step 4.4.
            end_data.ReplaceData(
                cx,
                start_offset,
                end_offset - start_offset,
                DOMString::new(),
            )?;
            // Step 4.5.
            return Ok(fragment);
        }

        // Steps 5-12.
        let ContainedChildren {
            first_partially_contained_child,
            last_partially_contained_child,
            contained_children,
        } = self.contained_children()?;

        let (new_node, new_offset) = if start_node.is_inclusive_ancestor_of(&end_node) {
            // Step 13.
            (DomRoot::from_ref(&*start_node), start_offset)
        } else {
            // Step 14.1-2.
            let reference_node = start_node
                .ancestors()
                .take_while(|n| !n.is_inclusive_ancestor_of(&end_node))
                .last()
                .unwrap_or(DomRoot::from_ref(&start_node));
            // Step 14.3.
            (
                reference_node.GetParentNode().unwrap(),
                reference_node.index() + 1,
            )
        };

        if let Some(child) = first_partially_contained_child {
            if let Some(start_data) = child.downcast::<CharacterData>() {
                assert!(child == start_node);
                // Step 15.1.
                let clone = start_node.CloneNode(cx, /* deep */ true)?;
                // Step 15.2.
                let text = start_data.SubstringData(start_offset, start_node.len() - start_offset);
                clone
                    .downcast::<CharacterData>()
                    .unwrap()
                    .SetData(cx, text.unwrap());
                // Step 15.3.
                fragment.upcast::<Node>().AppendChild(cx, &clone)?;
                // Step 15.4.
                start_data.ReplaceData(
                    cx,
                    start_offset,
                    start_node.len() - start_offset,
                    DOMString::new(),
                )?;
            } else {
                // Step 16.1.
                let clone = child.CloneNode(cx, /* deep */ false)?;
                // Step 16.2.
                fragment.upcast::<Node>().AppendChild(cx, &clone)?;
                // Step 16.3.
                let subrange = Range::new(
                    cx,
                    &clone.owner_doc(),
                    &start_node,
                    start_offset,
                    &child,
                    child.len(),
                );
                // Step 16.4.
                let subfragment = subrange.ExtractContents(cx)?;
                // Step 16.5.
                clone.AppendChild(cx, subfragment.upcast())?;
            }
        }

        // Step 17.
        for child in contained_children {
            fragment.upcast::<Node>().AppendChild(cx, &child)?;
        }

        if let Some(child) = last_partially_contained_child {
            if let Some(end_data) = child.downcast::<CharacterData>() {
                assert!(child == end_node);
                // Step 18.1.
                let clone = end_node.CloneNode(cx, /* deep */ true)?;
                // Step 18.2.
                let text = end_data.SubstringData(0, end_offset);
                clone
                    .downcast::<CharacterData>()
                    .unwrap()
                    .SetData(cx, text.unwrap());
                // Step 18.3.
                fragment.upcast::<Node>().AppendChild(cx, &clone)?;
                // Step 18.4.
                end_data.ReplaceData(cx, 0, end_offset, DOMString::new())?;
            } else {
                // Step 19.1.
                let clone = child.CloneNode(cx, /* deep */ false)?;
                // Step 19.2.
                fragment.upcast::<Node>().AppendChild(cx, &clone)?;
                // Step 19.3.
                let subrange = Range::new(cx, &clone.owner_doc(), &child, 0, &end_node, end_offset);
                // Step 19.4.
                let subfragment = subrange.ExtractContents(cx)?;
                // Step 19.5.
                clone.AppendChild(cx, subfragment.upcast())?;
            }
        }

        // Step 20.
        self.SetStart(&new_node, new_offset)?;
        self.SetEnd(&new_node, new_offset)?;

        // Step 21.
        Ok(fragment)
    }

    /// <https://dom.spec.whatwg.org/#dom-range-detach>
    fn Detach(&self) {
        // This method intentionally left blank.
    }

    /// <https://dom.spec.whatwg.org/#dom-range-insertnode>
    /// <https://dom.spec.whatwg.org/#concept-range-insert>
    fn InsertNode(&self, cx: &mut JSContext, node: &Node) -> ErrorResult {
        let start_node = self.start_container();
        let start_offset = self.start_offset();

        // Step 1.
        if &*start_node == node {
            return Err(Error::HierarchyRequest(None));
        }
        match start_node.type_id() {
            // Handled under step 2.
            NodeTypeId::CharacterData(CharacterDataTypeId::Text(_)) => (),
            NodeTypeId::CharacterData(_) => return Err(Error::HierarchyRequest(None)),
            _ => (),
        }

        // Step 2.
        let (reference_node, parent) = match start_node.type_id() {
            NodeTypeId::CharacterData(CharacterDataTypeId::Text(_)) => {
                // Step 3.
                let parent = match start_node.GetParentNode() {
                    Some(parent) => parent,
                    // Step 1.
                    None => return Err(Error::HierarchyRequest(None)),
                };
                // Step 5.
                (Some(DomRoot::from_ref(&*start_node)), parent)
            },
            _ => {
                // Steps 4-5.
                let child = start_node.ChildNodes(cx).Item(start_offset);
                (child, DomRoot::from_ref(&*start_node))
            },
        };

        // Step 6.
        Node::ensure_pre_insertion_validity(cx.no_gc(), node, &parent, reference_node.as_deref())?;

        // Step 7.
        let split_text;
        let reference_node = match start_node.downcast::<Text>() {
            Some(text) => {
                split_text = text.SplitText(cx, start_offset)?;
                let new_reference = DomRoot::upcast::<Node>(split_text);
                assert!(new_reference.GetParentNode().as_deref() == Some(&parent));
                Some(new_reference)
            },
            _ => reference_node,
        };

        // Step 8.
        let reference_node = if Some(node) == reference_node.as_deref() {
            node.GetNextSibling()
        } else {
            reference_node
        };

        // Step 9.
        node.remove_self(cx);

        // Step 10.
        let new_offset = reference_node
            .as_ref()
            .map_or(parent.len(), |node| node.index());

        // Step 11
        let new_offset = new_offset +
            if let NodeTypeId::DocumentFragment(_) = node.type_id() {
                node.len()
            } else {
                1
            };

        // Step 12.
        Node::pre_insert(cx, node, &parent, reference_node.as_deref())?;

        // Step 13.
        if self.collapsed() {
            self.set_end(&parent, new_offset);
        }

        Ok(())
    }

    /// <https://dom.spec.whatwg.org/#dom-range-deletecontents>
    fn DeleteContents(&self, cx: &mut JSContext) -> ErrorResult {
        // Step 1. If this is collapsed, then return.
        if self.collapsed() {
            return Ok(());
        }

        // Step 2. Let originalStartNode, originalStartOffset, originalEndNode,
        // and originalEndOffset be this’s start node, start offset, end node, and end offset, respectively.
        let start_node = self.start_container();
        let end_node = self.end_container();
        let start_offset = self.start_offset();
        let end_offset = self.end_offset();

        // Step 3. If originalStartNode is originalEndNode and it is a CharacterData node:
        if start_node == end_node &&
            let Some(text) = start_node.downcast::<CharacterData>()
        {
            if end_offset > start_offset {
                self.report_change();
            }

            // Step 3.1. Replace data of originalStartNode with originalStartOffset,
            // originalEndOffset − originalStartOffset, and the empty string.
            // Step 3.2. Return.
            return text.ReplaceData(
                cx,
                start_offset,
                end_offset - start_offset,
                DOMString::new(),
            );
        }

        // Step 4. Let nodesToRemove be a list of all the nodes that are contained in this,
        // in tree order, omitting any node whose parent is also contained in this.
        rooted_vec!(let mut contained_children);
        if start_node == end_node {
            // Both offsets count siblings. The length supplies the stop without a second lookup.
            let first = start_node.child_at(start_offset);
            let siblings = iter::successors(first, |child| child.GetNextSibling());
            for child in siblings.take((end_offset - start_offset) as usize) {
                contained_children.push(Dom::from_ref(&*child));
            }
        } else {
            for child in self.contained_subtrees(|_| true) {
                contained_children.push(Dom::from_ref(&*child));
            }
        }

        // Step 5. Let newNode and newOffset be null.
        // Step 6. If originalStartNode is an inclusive ancestor of originalEndNode,
        // then set newNode to originalStartNode and newOffset to originalStartOffset.
        let (new_node, new_offset) = if start_node.is_inclusive_ancestor_of(&end_node) {
            (DomRoot::from_ref(&*start_node), start_offset)
        } else {
            // Step 7. Otherwise:
            fn compute_reference(start_node: &Node, end_node: &Node) -> (DomRoot<Node>, u32) {
                // Step 7.1. Let referenceNode be originalStartNode.
                let mut reference_node = DomRoot::from_ref(start_node);
                // Step 7.2. While referenceNode’s parent is non-null and
                // is not an inclusive ancestor of originalEndNode: set referenceNode to its parent.
                while let Some(parent) = reference_node.GetParentNode() {
                    if parent.is_inclusive_ancestor_of(end_node) {
                        // Step 7.3. Set newNode to referenceNode’s parent and newOffset to referenceNode’s index + 1.
                        return (parent, reference_node.index() + 1);
                    }
                    reference_node = parent;
                }
                unreachable!()
            }

            compute_reference(&start_node, &end_node)
        };

        // Step 8. Set this’s start and end to (newNode, newOffset).
        // The collapse point is valid by construction. Don't compare it with the old end.
        self.set_start(&new_node, new_offset);
        self.set_end(&new_node, new_offset);

        // Step 9. If originalStartNode is a CharacterData node,
        // then replace data of originalStartNode with originalStartOffset,
        // originalStartNode’s length − originalStartOffset, and the empty string.
        if let Some(text) = start_node.downcast::<CharacterData>() {
            text.ReplaceData(
                cx,
                start_offset,
                start_node.len() - start_offset,
                DOMString::new(),
            )
            .unwrap();
        }

        // Step 10. For each node of nodesToRemove, in tree order: remove node.
        // Only the first same-container removal is guaranteed to precede any tree mutation.
        let mut first_index = (start_node == end_node).then_some(start_offset);
        for child in &*contained_children {
            child.remove_self_with_index(cx, first_index.take());
        }

        // Step 11. If originalEndNode is a CharacterData node,
        // then replace data of originalEndNode with 0, originalEndOffset, and the empty string.
        if let Some(text) = end_node.downcast::<CharacterData>() {
            text.ReplaceData(cx, 0, end_offset, DOMString::new())
                .unwrap();
        }

        Ok(())
    }

    /// <https://dom.spec.whatwg.org/#dom-range-surroundcontents>
    fn SurroundContents(&self, cx: &mut JSContext, new_parent: &Node) -> ErrorResult {
        // Step 1.
        let start = self.start_container();
        let end = self.end_container();

        if start
            .inclusive_ancestors(ShadowIncluding::No)
            .any(|n| !n.is_inclusive_ancestor_of(&end) && !n.is::<Text>()) ||
            end.inclusive_ancestors(ShadowIncluding::No)
                .any(|n| !n.is_inclusive_ancestor_of(&start) && !n.is::<Text>())
        {
            return Err(Error::InvalidState(None));
        }

        // Step 2.
        match new_parent.type_id() {
            NodeTypeId::Document(_) |
            NodeTypeId::DocumentType |
            NodeTypeId::DocumentFragment(_) => {
                return Err(Error::InvalidNodeType(None));
            },
            _ => (),
        }

        // Step 3.
        let fragment = self.ExtractContents(cx)?;

        // Step 4.
        Node::replace_all(cx, None, new_parent);

        // Step 5.
        self.InsertNode(cx, new_parent)?;

        // Step 6.
        new_parent.AppendChild(cx, fragment.upcast())?;

        // Step 7.
        self.SelectNode(new_parent)
    }

    /// <https://dom.spec.whatwg.org/#dom-range-stringifier>
    fn Stringifier(&self) -> DOMString {
        self.text_for_nodes::<false>(|_| true)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-range-createcontextualfragment>
    fn CreateContextualFragment(
        &self,
        cx: &mut JSContext,
        fragment: TrustedHTMLOrString,
    ) -> Fallible<DomRoot<DocumentFragment>> {
        // Step 2. Let node be this's start node.
        //
        // Required to obtain the global, so we do this first. Shouldn't be an
        // observable difference.
        let node = self.start_container();

        // Step 1. Let compliantString be the result of invoking the
        // Get Trusted Type compliant string algorithm with TrustedHTML,
        // this's relevant global object, string, "Range createContextualFragment", and "script".
        let fragment = TrustedHTML::get_trusted_type_compliant_string(
            cx,
            node.owner_window().upcast(),
            fragment,
            "Range createContextualFragment",
        )?;

        let owner_doc = node.owner_doc();

        // Step 3. Let element be null.
        // Step 4. If node implements Element, set element to node.
        // Step 5. Otherwise, if node implements Text or Comment, set element to node's parent element.
        let element = match node.type_id() {
            NodeTypeId::Element(_) => Some(DomRoot::downcast::<Element>(node).unwrap()),
            NodeTypeId::CharacterData(CharacterDataTypeId::Comment) |
            NodeTypeId::CharacterData(CharacterDataTypeId::Text(_)) => node.GetParentElement(),
            _ => None,
        };

        // Step 6. If element is null or all of the following are true:
        let element = Element::fragment_parsing_context(cx, &owner_doc, element.as_deref());

        // Step 7. Let fragment node be the result of invoking the fragment parsing algorithm steps with element and compliantString.
        let fragment_node = element.parse_fragment(fragment, cx)?;

        // Step 8. For each script of fragment node's script element descendants:
        for node in fragment_node
            .upcast::<Node>()
            .traverse_preorder(ShadowIncluding::No)
        {
            if let Some(script) = node.downcast::<HTMLScriptElement>() {
                // Step 8.1. Set script's already started to false.
                script.set_already_started(false);
                // Step 8.2. Set script's parser document to null.
                script.set_parser_inserted(false);
            }
        }

        // Step 9. Return fragment node.
        Ok(fragment_node)
    }

    /// <https://drafts.csswg.org/cssom-view/#dom-range-getclientrects>
    fn GetClientRects(&self, cx: &mut JSContext) -> DomRoot<DOMRectList> {
        let start = self.start_container();
        let window = start.owner_window();

        DOMRectList::new(cx, &window, self.client_rects())
    }

    /// <https://drafts.csswg.org/cssom-view/#dom-range-getboundingclientrect>
    fn GetBoundingClientRect(&self, cx: &mut JSContext) -> DomRoot<DOMRect> {
        let window = self.start_container().owner_window();

        Self::bounding_rect(cx, &window, self.client_rects())
    }
}

impl Range {
    /// DOM Range includes all text; Selection may exclude individual text nodes.
    pub(crate) fn text_for_nodes<const FOR_SELECTION: bool>(
        &self,
        include: impl Fn(&Node) -> bool,
    ) -> DOMString {
        if self.collapsed() {
            return DOMString::new();
        }
        let start = self.start_container();
        let end = self.end_container();
        // Only the endpoints can be inside a subtree the walk skips. Stop
        // before an excluded end, and resume after an excluded start.
        let (start, end) = if FOR_SELECTION {
            let first = start.outermost_input();
            let last = end.outermost_input();
            if first.is_some() && first == last {
                return DOMString::new();
            }
            (first.unwrap_or(&start), last.unwrap_or(&end))
        } else {
            (&*start, &*end)
        };
        let mut text = TextBuffer::default();
        if let Some(first) = start.downcast::<Text>() {
            let data = first.upcast::<CharacterData>();
            let from = self.start_offset();
            if start == end {
                return if include(start) {
                    data.SubstringData(from, self.end_offset() - from).unwrap()
                } else {
                    DOMString::new()
                };
            }
            if include(start) {
                text.append_substring(data.SubstringData(from, data.Length() - from).unwrap());
            }
        }
        start.append_contained_text::<FOR_SELECTION>(
            self.start_offset(),
            end,
            self.end_offset(),
            &include,
            &mut text,
        );
        if let Some(last) = end.downcast::<Text>() && include(end) {
            let data = last.upcast::<CharacterData>();
            text.append_substring(data.SubstringData(0, self.end_offset()).unwrap());
        }
        text.into_dom_string()
    }

    fn bounding_rect(
        cx: &mut JSContext,
        window: &Window,
        list: impl Iterator<Item = Rect<Au, CSSPixel>>,
    ) -> DomRoot<DOMRect> {
        // Step 2. If list is empty return a DOMRect object whose x, y, width and height members are zero.
        // Step 3. If all rectangles in list have zero width or height, return the first rectangle in list.
        // Step 4. Otherwise, return a DOMRect object describing the smallest rectangle that includes all
        // of the rectangles in list of which the height or width is not zero.
        let bounding_rect = list
            .reduce(|acc, rect| {
                if rect.is_empty() {
                    acc
                } else {
                    acc.union(&rect)
                }
            })
            .unwrap_or_else(Rect::zero);

        DOMRect::from_layout(cx, window.upcast(), bounding_rect)
    }
}

#[derive(MallocSizeOf)]
pub(crate) struct WeakRangeVec {
    cell: RefCell<WeakRefVec<Range>>,
}

impl Default for WeakRangeVec {
    fn default() -> Self {
        WeakRangeVec {
            cell: RefCell::new(WeakRefVec::new()),
        }
    }
}

impl WeakRangeVec {
    /// Whether that vector of ranges is empty.
    pub(crate) fn is_empty(&self) -> bool {
        self.cell.borrow().is_empty()
    }

    /// Removing a shadow host disconnects its selection, but a script holding
    /// the Range must still see the original boundary points in the shadow tree.
    pub(crate) fn clear_associated_selection(&self) {
        self.cell.borrow_mut().update(|entry| {
            if let Some(selection) = entry.root().unwrap().associated_selection.get() {
                selection.clear_range();
            }
        });
    }

    /// Used for steps 2.1-2. when inserting a node.
    /// <https://dom.spec.whatwg.org/#concept-node-insert>
    pub(crate) fn increase_above(&self, node: &Node, offset: u32, delta: u32) {
        self.map_offset_above(node, offset, |offset| offset + delta);
    }

    /// Used for steps 4-5. when removing a node.
    /// <https://dom.spec.whatwg.org/#concept-node-remove>
    pub(crate) fn decrease_above(&self, node: &Node, offset: u32, delta: u32) {
        self.map_offset_above(node, offset, |offset| offset - delta);
    }

    /// Used for steps 2-3. when removing a node.
    ///
    /// <https://dom.spec.whatwg.org/#concept-node-remove>
    pub(crate) fn drain_to_parent(&self, parent: &Node, offset: u32, child: &Node) {
        if self.is_empty() {
            return;
        }

        let ranges = &mut *self.cell.borrow_mut();

        ranges.update(|entry| {
            let range = entry.root().unwrap();
            if range.start().node() == parent || range.end().node() == parent {
                entry.remove();
            }
            if range.start().node() == child {
                range.report_change();
                range.start().set(parent, offset);
            }
            if range.end().node() == child {
                range.report_change();
                range.end().set(parent, offset);
            }
        });

        parent.ranges().cell.borrow_mut().extend(ranges.drain(..));
    }

    /// Used for steps 6.1-2. when normalizing a node.
    /// <https://dom.spec.whatwg.org/#dom-node-normalize>
    pub(crate) fn drain_to_preceding_text_sibling(&self, node: &Node, sibling: &Node, length: u32) {
        if self.is_empty() {
            return;
        }

        let ranges = &mut *self.cell.borrow_mut();

        ranges.update(|entry| {
            let range = entry.root().unwrap();
            if range.start().node() == sibling || range.end().node() == sibling {
                entry.remove();
            }
            if range.start().node() == node {
                range.report_change();
                range.start().set(sibling, range.start_offset() + length);
            }
            if range.end().node() == node {
                range.report_change();
                range.end().set(sibling, range.end_offset() + length);
            }
        });

        sibling.ranges().cell.borrow_mut().extend(ranges.drain(..));
    }

    /// Used for steps 6.3-4. when normalizing a node.
    /// <https://dom.spec.whatwg.org/#dom-node-normalize>
    pub(crate) fn move_to_text_child_at(
        &self,
        node: &Node,
        offset: u32,
        child: &Node,
        new_offset: u32,
    ) {
        self.cell.borrow_mut().update(|entry| {
            let range = entry.root().unwrap();

            let node_is_start = range.start().node() == node;
            let node_is_end = range.end().node() == node;

            let move_start = node_is_start && range.start_offset() == offset;
            let move_end = node_is_end && range.end_offset() == offset;

            let remove_from_node =
                move_start && (move_end || !node_is_end) || move_end && !node_is_start;

            let already_in_child = range.start().node() == child || range.end().node() == child;
            let push_to_child = !already_in_child && (move_start || move_end);

            if remove_from_node {
                let ref_ = entry.remove();
                if push_to_child {
                    child.ranges().push(ref_);
                }
            } else if push_to_child {
                child.ranges().push(WeakRef::new(&range));
            }

            if move_start {
                range.report_change();
                range.start().set(child, new_offset);
            }
            if move_end {
                range.report_change();
                range.end().set(child, new_offset);
            }
        });
    }

    /// Replacing all character data or removing all children resets offsets to zero.
    pub(crate) fn reset_offsets(&self, node: &Node) {
        self.map_offset_above(node, 0, |_| 0);
    }

    /// Used for steps 8-11. when replacing character data.
    /// <https://dom.spec.whatwg.org/#concept-cd-replace>
    pub(crate) fn replace_code_units(
        &self,
        node: &Node,
        offset: u32,
        removed_code_units: u32,
        added_code_units: u32,
    ) {
        self.map_offset_above(node, offset, |range_offset| {
            if range_offset - offset <= removed_code_units {
                offset
            } else {
                range_offset - removed_code_units + added_code_units
            }
        });
    }

    /// Used for steps 7.2-3. when splitting a text node.
    /// <https://dom.spec.whatwg.org/#concept-text-split>
    pub(crate) fn move_to_following_text_sibling_above(
        &self,
        node: &Node,
        offset: u32,
        sibling: &Node,
    ) {
        let sibling_ranges = sibling.ranges();
        let mut sibling_ranges = sibling_ranges.cell.borrow_mut();

        self.cell.borrow_mut().update(|entry| {
            let range = entry.root().unwrap();
            let start_offset = range.start_offset();
            let end_offset = range.end_offset();

            let node_is_start = range.start().node() == node;
            let node_is_end = range.end().node() == node;

            let move_start = node_is_start && start_offset > offset;
            let move_end = node_is_end && end_offset > offset;

            let remove_from_node =
                move_start && (move_end || !node_is_end) || move_end && !node_is_start;

            let already_in_sibling =
                range.start().node() == sibling || range.end().node() == sibling;
            let push_to_sibling = !already_in_sibling && (move_start || move_end);

            if remove_from_node {
                let ref_ = entry.remove();
                if push_to_sibling {
                    sibling_ranges.push(ref_);
                }
            } else if push_to_sibling {
                sibling_ranges.push(WeakRef::new(&range));
            }

            if move_start {
                range.report_change();
                range.start().set(sibling, start_offset - offset);
            }
            if move_end {
                range.report_change();
                range.end().set(sibling, end_offset - offset);
            }
        });
    }

    /// Used for steps 7.4-5. when splitting a text node.
    /// <https://dom.spec.whatwg.org/#concept-text-split>
    pub(crate) fn increment_at(&self, node: &Node, offset: u32) {
        self.cell.borrow_mut().update(|entry| {
            let range = entry.root().unwrap();
            if range.start().node() == node && offset == range.start_offset() {
                range.report_change();
                range.start().set_offset(offset + 1);
            }
            if range.end().node() == node && offset == range.end_offset() {
                range.report_change();
                range.end().set_offset(offset + 1);
            }
        });
    }

    fn map_offset_above<F: FnMut(u32) -> u32>(&self, node: &Node, offset: u32, mut f: F) {
        self.cell.borrow_mut().update(|entry| {
            let range = entry.root().unwrap();
            let start_offset = range.start_offset();
            if range.start().node() == node && start_offset > offset {
                range.report_change();
                range.start().set_offset(f(start_offset));
            }
            let end_offset = range.end_offset();
            if range.end().node() == node && end_offset > offset {
                range.report_change();
                range.end().set_offset(f(end_offset));
            }
        });
    }

    pub(crate) fn push(&self, ref_: WeakRef<Range>) {
        self.cell.borrow_mut().push(ref_);
    }

    fn remove(&self, range: &Range) -> WeakRef<Range> {
        let mut ranges = self.cell.borrow_mut();
        let position = ranges.iter().position(|ref_| ref_ == range).unwrap();
        ranges.swap_remove(position)
    }
}

#[expect(unsafe_code)]
unsafe impl JSTraceable for WeakRangeVec {
    unsafe fn trace(&self, _: *mut JSTracer) {
        self.cell.borrow_mut().retain_alive()
    }
}
