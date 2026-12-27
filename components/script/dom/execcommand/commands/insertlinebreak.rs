/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use js::context::JSContext;
use script_bindings::inheritance::Castable;

use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::codegen::Bindings::RangeBinding::RangeMethods;
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::execcommand::contenteditable::node::{NodeOrString, is_allowed_child};
use crate::dom::execcommand::contenteditable::selection::SelectionDeletionStripWrappers;
use crate::dom::html::htmlbrelement::HTMLBRElement;
use crate::dom::node::Node;
use crate::dom::selection::Selection;
use crate::dom::text::Text;

/// <https://w3c.github.io/editing/docs/execCommand/#the-insertlinebreak-command>
pub(crate) fn execute_insert_line_break_command(
    cx: &mut JSContext,
    document: &Document,
    selection: &Selection,
) -> bool {
    selection.delete_the_selection(
        cx,
        document,
        Default::default(),
        SelectionDeletionStripWrappers::Keep,
        Default::default(),
    );
    let Some(range) = selection.active_range() else {
        return false;
    };
    let node = range.start_container();
    if !node.is_editable_or_editing_host() {
        return true;
    }
    let parent = if node.is::<Element>() {
        node.clone()
    } else if node.is::<Text>()
        && let Some(parent) = node.GetParentNode()
    {
        parent
    } else {
        return true;
    };
    if parent.downcast::<Element>().is_some_and(Element::is_void)
        || !is_allowed_child(
            NodeOrString::String("br".into()),
            NodeOrString::Node(parent.clone()),
        )
    {
        return true;
    }

    // Range insertion splits interior text. At either edge avoid creating an empty text node.
    let offset = range.start_offset();
    if node.is::<Text>() && (offset == 0 || offset == node.len()) {
        selection.collapse_current_range(&parent, node.index() + u32::from(offset != 0));
    }
    let br = document.create_element(cx, "br");
    let br = br.upcast::<Node>();
    if range.InsertNode(cx, br).is_err() {
        return false;
    }
    let caret = br.index() + 1;
    selection.collapse_current_range(&parent, caret);

    // Approximate a collapsed break by looking for line content up to the block boundary.
    // An existing padding BR already exposes the next line, even if it is extraneous.
    let mut current = br.GetNextSibling();
    let mut container = parent.clone();
    loop {
        if let Some(next) = current {
            if next.is::<HTMLBRElement>() {
                return true;
            }
            if next.is_visible(cx.no_gc()) {
                if next.is_block_node() {
                    break;
                }
                return true;
            }
            current = next.GetNextSibling();
        } else {
            if container.is_block_node() || container.is_editing_host() {
                break;
            }
            current = container.GetNextSibling();
            let Some(outer) = container.GetParentNode() else {
                break;
            };
            container = outer;
        }
    }
    let padding = document.create_element(cx, "br");
    if range.InsertNode(cx, padding.upcast()).is_err() {
        return false;
    }
    selection.collapse_current_range(&parent, caret);
    true
}
