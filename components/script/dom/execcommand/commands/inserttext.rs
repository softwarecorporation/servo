/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use html5ever::local_name;
use js::context::JSContext;
use script_bindings::inheritance::Castable;

use crate::dom::bindings::codegen::Bindings::CharacterDataBinding::CharacterDataMethods;
use crate::dom::bindings::codegen::Bindings::DocumentBinding::DocumentMethods;
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::codegen::Bindings::RangeBinding::RangeMethods;
use crate::dom::bindings::codegen::Bindings::TextBinding::TextMethods;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::characterdata::CharacterData;
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::execcommand::basecommand::CommandName;
use crate::dom::execcommand::commands::insertparagraph::execute_insert_paragraph_command;
use crate::dom::execcommand::contenteditable::node::split_the_parent;
use crate::dom::execcommand::contenteditable::selection::SelectionDeletionStripWrappers;
use crate::dom::html::htmlanchorelement::HTMLAnchorElement;
use crate::dom::html::htmlbrelement::HTMLBRElement;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::selection::Selection;
use crate::dom::text::Text;

/// <https://w3c.github.io/editing/docs/execCommand/#the-inserttext-command>
pub(crate) fn execute_insert_text_command(
    cx: &mut JSContext,
    document: &Document,
    selection: &Selection,
    value: DOMString,
) -> bool {
    if value.contains("\n") {
        let insert_line = |(index, line): (usize, DOMString)| {
            (index == 0 || execute_insert_paragraph_command(cx, document, selection)) &&
                (line.is_empty() || execute_insert_text_command(cx, document, selection, line))
        };
        if let Some(units) = value.wide_units() {
            return units.split(|&unit| unit == 0x0a)
                .map(DOMString::from_code_units)
                .enumerate()
                .all(insert_line);
        }
        return value.str().split('\n').map(DOMString::from).enumerate().all(insert_line);
    }
    let Some(range) = selection.active_range() else {
        return false;
    };
    let overrides = CommandName::record_current_overrides(document);
    let mut crossed_link = None;
    if !range.collapsed() {
        let start = range.start_container();
        let end = range.end_container();
        if !value.is_empty() && start != end {
            crossed_link = start.inclusive_ancestors(ShadowIncluding::No)
                .take_while(|n| n.is_editable())
                .find(|n| n.is::<HTMLAnchorElement>())
                .filter(|link| !link.is_inclusive_ancestor_of(&end) && link.same_editing_host(&end) &&
                    link.downcast::<Element>().unwrap().has_attribute(&local_name!("href")));
        }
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
    let has_spaces = match value.wide_units() {
        Some(units) => units.iter().any(|&unit| matches!(unit, 0x20 | 0xa0)),
        None => value.str().contains([' ', '\u{a0}']),
    };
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
        let mut previous = offset.checked_sub(1).and_then(|i| children.nth(i as usize));
        let after_break = previous.as_ref().is_some_and(|n| n.is::<HTMLBRElement>());
        // A terminal break holds the caret on an otherwise empty line. Between
        // two breaks, only the second is padding; keep the actual line break.
        if after_break && offset == node.children_count() &&
            let Some(br) = previous.as_ref().filter(|br| br.is_editable())
        {
            let before = br.GetPreviousSibling();
            br.remove_self(cx);
            previous = before;
        }
        if let Some(text) = previous.filter(|n| n.is::<Text>()) {
            offset = text.len();
            node = text;
        } else if let Some(next) = children.next() {
            if next.is::<Text>() {
                node = next;
                offset = 0;
            } else if next.is::<HTMLBRElement>() && next.is_editable() &&
                (node.children_count() == 1 || (after_break && next.GetNextSibling().is_none()))
            {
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
    // A replacement extending beyond a link keeps inline formatting, but
    // only the surviving prefix belongs to the link.
    if let Some(link) = crossed_link && offset == node.len() && link.is_ancestor_of(&node) {
        if offset > length && node.GetParentNode().as_ref() == Some(&link) &&
            let Ok(tail) = node.downcast::<Text>().unwrap().SplitText(cx, offset - length)
        {
            node = DomRoot::upcast(tail);
            offset = length;
        }
        if offset == length {
            let mut child = node.clone();
            while let Some(parent) = child.GetParentNode() {
                if parent == link {
                    split_the_parent(cx, &[&child]);
                    break;
                }
                if parent.children_count() != 1 || !parent.is_inline_node() {
                    break;
                }
                child = parent;
            }
        }
    }
    selection.collapse_current_range(&node, offset);
    if !overrides.is_empty() &&
        node.editing_host_of().is_some_and(|host| !host.is_in_plaintext_only_state())
    {
        // Formatting can split the text node. Follow the live range to its new end.
        range.set_start(&node, offset - length);
        range.restore_states_and_values(cx, selection, document, overrides);
        selection.collapse_current_range(&range.end_container(), range.end_offset());
    }
    true
}
