/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use js::context::JSContext;
use script_bindings::inheritance::Castable;
use style::computed_values::white_space_collapse::T as WhiteSpaceCollapse;

use crate::dom::bindings::codegen::Bindings::DocumentBinding::DocumentMethods;
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::codegen::Bindings::RangeBinding::RangeMethods;
use crate::dom::bindings::root::DomRoot;
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::execcommand::contenteditable::node::{NodeOrString, is_allowed_child};
use crate::dom::execcommand::contenteditable::selection::SelectionDeletionStripWrappers;
use crate::dom::html::htmlbrelement::HTMLBRElement;
use crate::dom::html::htmlpreelement::HTMLPreElement;
use crate::dom::iterators::ShadowIncluding;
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
    // CSS-preserved line feeds render as breaks. Keep the native BR behavior of
    // pre and listing, without consulting ancestors outside this editing host.
    let use_lf = parent
        .downcast::<Element>()
        .and_then(Element::style)
        .is_some_and(|style| {
            style.get_inherited_text().white_space_collapse != WhiteSpaceCollapse::Collapse
        })
        && !parent
            .inclusive_ancestors(ShadowIncluding::No)
            .find(|n| n.is::<HTMLPreElement>() || n.is_editing_host())
            .is_some_and(|n| n.is::<HTMLPreElement>());
    let line_break = if use_lf {
        DomRoot::upcast::<Node>(document.CreateTextNode(cx, "\n".into()))
    } else {
        DomRoot::upcast::<Node>(document.create_element(cx, "br"))
    };
    if range.InsertNode(cx, &line_break).is_err() {
        return false;
    }
    let caret = line_break.index() + 1;
    selection.collapse_current_range(&parent, caret);

    // Approximate a collapsed break by looking for line content up to the block boundary.
    // An existing padding BR already exposes the next line, even if it is extraneous.
    let mut current = line_break.GetNextSibling();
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
