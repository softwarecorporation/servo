/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use js::context::JSContext;
use script_bindings::inheritance::Castable;

use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::document::Document;
use crate::dom::execcommand::commands::delete::deletion_boundary;
use crate::dom::execcommand::contenteditable::selection::SelectionDeleteDirection;
use crate::dom::html::htmlbrelement::HTMLBRElement;
use crate::dom::html::htmlhrelement::HTMLHRElement;
use crate::dom::html::htmlimageelement::HTMLImageElement;
use crate::dom::html::htmltablecellelement::HTMLTableCellElement;
use crate::dom::html::htmltableelement::HTMLTableElement;
use crate::dom::range::Range;
use crate::dom::selection::Selection;
use crate::dom::text::Text;

/// <https://w3c.github.io/editing/docs/execCommand/#the-forwarddelete-command>
pub(crate) fn execute_forward_delete_command(
    cx: &mut JSContext,
    document: &Document,
    selection: &Selection,
) -> bool {
    let Some(range) = selection.active_range() else {
        return false;
    };
    if !range.collapsed() {
        selection.delete_the_selection(
            cx,
            document,
            Default::default(),
            Default::default(),
            Default::default(),
        );
        return true;
    }
    range
        .start_container()
        .canonicalize_whitespace(cx, range.start_offset(), true);
    let mut node = range.start_container();
    let mut offset = range.start_offset();
    let Some(host) = node.editing_host_of() else {
        return false;
    };

    // Walk through inline wrappers to the next character or atomic child.
    // Never climb out of the host, even when the host itself is inline.
    loop {
        if offset == node.len() && node != host && node.is_inline_node() {
            offset = node.index() + 1;
            let Some(parent) = node.GetParentNode() else {
                return true;
            };
            node = parent;
            continue;
        }
        let Some(child) = Range::after_boundary(&node, &node, offset) else {
            break;
        };
        if !child.same_editing_host(&host) {
            return true;
        }
        // Delete the inert child as a unit instead of entering its text.
        if child.is_inert() {
            break;
        }
        if child.is_invisible(cx.no_gc()) {
            child.remove_self(cx);
            continue;
        }
        if child.is_block_node()
            || child.is::<HTMLBRElement>()
            || child.is::<HTMLImageElement>()
            || child.is_collapsed_block_prop(cx.no_gc())
        {
            break;
        }
        node = child;
        offset = 0;
    }

    let mut end = node.clone();
    let mut limit = offset;
    if let Some(text) = node.downcast::<Text>() {
        if offset >= node.len() {
            return true;
        }
        limit = deletion_boundary(text, offset, SelectionDeleteDirection::Forward);
    } else {
        // At a block boundary, select through to the first position in the
        // next block. A table is selected on the first press, not removed.
        loop {
            if end == host && limit == end.len() {
                return true;
            }
            if limit == end.len() {
                if end.is::<HTMLTableCellElement>() || end.is::<HTMLTableElement>() {
                    return true;
                }
                limit = end.index() + 1;
                let Some(parent) = end.GetParentNode() else {
                    return true;
                };
                end = parent;
                continue;
            }
            let Some(child) = Range::after_boundary(&end, &end, limit) else {
                break;
            };
            if !child.same_editing_host(&host) {
                return true;
            }
            if child.is_inert() {
                limit += 1;
                break;
            }
            if child.is_invisible(cx.no_gc()) {
                child.remove_self(cx);
                continue;
            }
            if child.is::<HTMLTableElement>() {
                selection.collapse_current_range(&end, limit);
                selection.extend_current_range(&end, limit + 1);
                return true;
            }
            if child.is::<HTMLBRElement>()
                || child.is::<HTMLHRElement>()
                || child.is::<HTMLImageElement>()
            {
                if child.is::<HTMLBRElement>() && child.GetNextSibling().is_none() && end == node {
                    limit += 1;
                    continue;
                }
                limit += 1;
                break;
            }
            end = child;
            limit = 0;
            if end.children_count() == 0 {
                break;
            }
        }
    }
    // Block merging collapses to a child index. Keep the original text
    // position so the next insertion inherits the preceding run's style.
    let caret = range.start_container();
    let caret_offset = range.start_offset();
    let joining = end != node && caret.is::<Text>() && caret_offset == caret.len();
    selection.collapse_current_range(&node, offset);
    selection.extend_current_range(&end, limit);
    selection.delete_the_selection(
        cx,
        document,
        Default::default(),
        Default::default(),
        Default::default(),
    );
    if joining && caret.len() == caret_offset && caret.same_editing_host(&host) &&
        selection.active_range().as_ref() == Some(&range) && range.collapsed()
    {
        selection.collapse_current_range(&caret, caret_offset);
    }
    true
}
