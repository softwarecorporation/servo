/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_cx};
use style::selector_parser::PseudoElement;

use crate::dom::bindings::codegen::Bindings::CaretPositionBinding::CaretPositionMethods;
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::codegen::Bindings::RangeBinding::RangeMethods;
use crate::dom::bindings::codegen::Bindings::ShadowRootBinding::ShadowRootMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::document::Document;
use crate::dom::domrect::DOMRect;
use crate::dom::element::Element;
use crate::dom::htmlinputelement::HTMLInputElement;
use crate::dom::htmlinputelement::input_type::InputType;
use crate::dom::htmltextareaelement::HTMLTextAreaElement;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::{Node, NodeTraits};
use crate::dom::range::Range;
use crate::dom::text::Text;
use crate::dom::textcontrol::TextControlElement;

#[dom_struct]
pub(crate) struct CaretPosition {
    reflector_: Reflector,
    offset_node: Dom<Node>,
    offset: u32,
}

impl CaretPosition {
    pub(crate) fn new(
        cx: &mut JSContext,
        document: &Document,
        node: &Node,
        offset: u32,
    ) -> DomRoot<Self> {
        reflect_dom_object_with_cx(
            Box::new(Self {
                reflector_: Reflector::new(),
                offset_node: Dom::from_ref(node),
                offset,
            }),
            document.window(),
            cx,
        )
    }

    pub(crate) fn text_control_for_hit(node: &Node) -> Option<DomRoot<Node>> {
        if is_text_control(node) {
            return Some(DomRoot::from_ref(node));
        }
        let root = node.containing_shadow_root()?;
        if !root.is_user_agent_widget() {
            return None;
        }
        let host = root.Host();
        let host = host.upcast::<Node>();
        is_text_control(host).then(|| DomRoot::from_ref(host))
    }

    pub(crate) fn text_control_boundary(
        control: DomRoot<Node>,
        scalar_index: Option<usize>,
    ) -> Option<(DomRoot<Node>, u32)> {
        let (value, _) = text_control_value(&control)?;
        // TextInput::edit_point_for_mouse_event uses the end of the value for None.
        let offset = scalar_to_utf16(&value.str(), scalar_index.unwrap_or(usize::MAX))?;
        Some((control, offset))
    }

    pub(crate) fn normalize_text_boundary(
        node: DomRoot<Node>,
        offset: u32,
    ) -> Option<(DomRoot<Node>, u32)> {
        if !node.is::<Text>() || offset > node.len() {
            return None;
        }
        let Some(root) = node.containing_shadow_root() else {
            return Some((node, offset));
        };
        if !root.is_user_agent_widget() {
            return Some((node, offset));
        }

        let host = root.Host();
        let control = host.upcast::<Node>();
        let (value, password) = text_control_value(control)?;
        let offset = if value.is_empty() {
            // Neither placeholder text nor the editor's synthetic U+200B is value text.
            0
        } else {
            if node != text_control_editor(control)? {
                return None;
            }
            if password {
                // TextInputWidget renders one BMP replacement character per scalar.
                scalar_to_utf16(&value.str(), offset as usize)?
            } else {
                offset.min(u32::try_from(value.len_utf16().0).ok()?)
            }
        };
        Some((DomRoot::from_ref(control), offset))
    }
}

impl CaretPositionMethods<crate::DomTypeHolder> for CaretPosition {
    /// <https://drafts.csswg.org/cssom-view/#dom-caretposition-offsetnode>
    fn OffsetNode(&self) -> DomRoot<Node> {
        self.offset_node.as_rooted()
    }

    /// <https://drafts.csswg.org/cssom-view/#dom-caretposition-offset>
    fn Offset(&self) -> u32 {
        self.offset
    }

    /// <https://drafts.csswg.org/cssom-view/#dom-caretposition-getclientrect>
    fn GetClientRect(&self, cx: &mut JSContext) -> Option<DomRoot<DOMRect>> {
        let mut node = self.offset_node.as_rooted();
        let mut offset = self.offset;
        if !node.is_connected_with_browsing_context() {
            return Some(DOMRect::new(
                cx,
                node.owner_window().upcast(),
                0.0,
                0.0,
                0.0,
                0.0,
            ));
        }

        if let Some((value, password)) = text_control_value(&node) {
            let editor = text_control_editor(&node)?;
            offset = if password {
                u32::try_from(utf16_to_scalar(&value.str(), offset)).ok()?
            } else {
                offset.min(u32::try_from(value.len_utf16().0).ok()?)
            };
            node = editor;
        }
        // The immutable caret may outlive a mutation that shortened its text node.
        if offset > node.len() {
            return None;
        }
        let document = node.owner_doc();
        let range = Range::new(cx, &document, &node, offset, &node, offset);
        Some(range.GetBoundingClientRect(cx))
    }
}

fn is_text_control(node: &Node) -> bool {
    node.is::<HTMLTextAreaElement>()
        || node.downcast::<HTMLInputElement>().is_some_and(|input| {
            matches!(
                *input.input_type(),
                InputType::Text(_)
                    | InputType::Search(_)
                    | InputType::Url(_)
                    | InputType::Tel(_)
                    | InputType::Email(_)
                    | InputType::Password(_)
                    | InputType::Number(_)
            )
        })
}

fn text_control_value(node: &Node) -> Option<(DOMString, bool)> {
    if !is_text_control(node) {
        return None;
    }
    if let Some(input) = node.downcast::<HTMLInputElement>() {
        return Some((input.value_text(), input.is_password_field()));
    }
    node.downcast::<HTMLTextAreaElement>()
        .map(|textarea| (textarea.value_text(), false))
}

fn text_control_editor(node: &Node) -> Option<DomRoot<Node>> {
    let root = node.downcast::<Element>()?.shadow_root()?;
    if !root.is_user_agent_widget() {
        return None;
    }
    let editor = root
        .upcast::<Node>()
        .traverse_preorder(ShadowIncluding::No)
        .find(|node| {
            node.implemented_pseudo_element() == Some(PseudoElement::ServoTextControlInnerEditor)
        })?;
    let text = editor.GetFirstChild()?;
    text.is::<Text>().then_some(text)
}

fn scalar_to_utf16(value: &str, offset: usize) -> Option<u32> {
    u32::try_from(
        value
            .chars()
            .take(offset)
            .map(char::len_utf16)
            .sum::<usize>(),
    )
    .ok()
}

fn utf16_to_scalar(value: &str, offset: u32) -> usize {
    let mut units = 0;
    value
        .chars()
        .take_while(|ch| {
            units += ch.len_utf16();
            units <= offset as usize
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::{scalar_to_utf16, utf16_to_scalar};

    #[test]
    fn control_indices_count_utf16_units() {
        assert_eq!(scalar_to_utf16("A😀B", 2), Some(3));
    }

    #[test]
    fn control_end_fallback_uses_current_value_length() {
        assert_eq!(scalar_to_utf16("", usize::MAX), Some(0));
        assert_eq!(scalar_to_utf16("A😀B", usize::MAX), Some(4));
    }

    #[test]
    fn password_geometry_uses_replacement_character_offsets() {
        assert_eq!(utf16_to_scalar("A😀B", 1), 1);
        assert_eq!(utf16_to_scalar("A😀B", 2), 1);
        assert_eq!(utf16_to_scalar("A😀B", 3), 2);
        assert_eq!(utf16_to_scalar("A😀B", u32::MAX), 3);
    }
}
