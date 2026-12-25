/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use js::context::JSContext;
use script_bindings::inheritance::Castable;

use crate::dom::bindings::codegen::Bindings::CharacterDataBinding::CharacterDataMethods;
use crate::dom::bindings::codegen::Bindings::DocumentBinding::DocumentMethods;
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::codegen::Bindings::RangeBinding::RangeMethods;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::characterdata::CharacterData;
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::execcommand::commands::insertparagraph::execute_insert_paragraph_command;
use crate::dom::execcommand::contenteditable::selection::SelectionDeletionStripWrappers;
use crate::dom::html::htmlbrelement::HTMLBRElement;
use crate::dom::selection::Selection;
use crate::dom::text::Text;

/// <https://w3c.github.io/editing/docs/execCommand/#the-inserttext-command>
pub(crate) fn execute_insert_text_command(
    cx: &mut JSContext,
    document: &Document,
    selection: &Selection,
    value: DOMString,
) -> bool {
    if value.str().contains('\n') {
        for (index, line) in value.str().split('\n').enumerate() {
            if index != 0 && !execute_insert_paragraph_command(cx, document, selection) {
                return false;
            }
            if !line.is_empty()
                && !execute_insert_text_command(cx, document, selection, line.into())
            {
                return false;
            }
        }
        return true;
    }
    let Some(range) = selection.active_range() else {
        return false;
    };
    if !range.collapsed() {
        selection.delete_the_selection(
            cx,
            document,
            Default::default(),
            SelectionDeletionStripWrappers::Keep,
            Default::default(),
        );
    }
    if value.is_empty() {
        return true;
    }
    let Some(range) = selection.active_range() else {
        return false;
    };
    let has_spaces = value.str().contains([' ', '\u{a0}']);
    if has_spaces {
        range
            .start_container()
            .canonicalize_whitespace(cx, range.start_offset(), true);
    }
    let mut node = range.start_container();
    let mut offset = range.start_offset();
    if !node.is_editable_or_editing_host() {
        return false;
    }
    // A DOM selection can be inside a void element, but inserted children
    // there would be invisible and lost during HTML serialization.
    if node.downcast::<Element>().is_some_and(Element::is_void) {
        let Some(parent) = node.GetParentNode().filter(|p| p.same_editing_host(&node)) else {
            return false;
        };
        offset = node.index();
        if node.is_inline_node() {
            let mut previous = node.GetPreviousSibling();
            while let Some(candidate) = previous {
                if !candidate.same_editing_host(&node) || !candidate.is_inline_node() ||
                    candidate.downcast::<Element>().is_some_and(Element::is_void)
                {
                    break;
                }
                if candidate.is::<Text>() && !candidate.is_empty() {
                    offset = candidate.len();
                    node = candidate;
                    break;
                }
                previous = if candidate.is_empty() {
                    candidate.GetPreviousSibling()
                } else {
                    candidate.GetLastChild()
                };
            }
        }
        if !node.is::<Text>() {
            node = parent;
        }
        selection.collapse_current_range(&node, offset);
    }
    if !node.is::<Text>() {
        let mut children = node.children();
        let previous = offset.checked_sub(1).and_then(|i| children.nth(i as usize));
        if let Some(text) = previous.filter(|n| n.is::<Text>()) {
            offset = text.len();
            node = text;
        } else if let Some(next) = children.next() {
            if next.is::<Text>() {
                node = next;
                offset = 0;
            } else if next.is::<HTMLBRElement>() && node.children_count() == 1 {
                next.remove_self(cx);
            }
        }
    }
    let Ok(length) = u32::try_from(value.len_utf16().0) else {
        return false;
    };
    if let Some(text) = node.downcast::<Text>() {
        let Some(end) = offset.checked_add(length) else {
            return false;
        };
        if text
            .upcast::<CharacterData>()
            .InsertData(cx, offset, value)
            .is_err()
        {
            return false;
        }
        offset = end;
    } else {
        let text = document.CreateTextNode(cx, value);
        if range.InsertNode(cx, text.upcast()).is_err() {
            return false;
        }
        node = DomRoot::upcast(text);
        offset = length;
    }
    if !has_spaces && offset > length &&
        node.downcast::<CharacterData>().is_some_and(|data| data.code_unit_at(offset - length - 1) == Some(0xa0))
    {
        // A formerly trailing non-breaking space may now be an interior space.
        node.canonicalize_whitespace(cx, offset - length, false);
    }
    if has_spaces {
        node.canonicalize_whitespace(cx, offset, false);
    }
    selection.collapse_current_range(&node, offset);
    true
}
