/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
use std::cell::Cell;

use html5ever::local_name;
use js::context::JSContext;
use script_bindings::domstring::DOMString;

use super::submit_input_type::DEFAULT_SUBMIT_VALUE;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::MutNullableDom;
use crate::dom::element::Element;
use crate::dom::event::Event;
use crate::dom::eventtarget::EventTarget;
use crate::dom::html::htmlimageelement::HTMLImageElement;
use crate::dom::htmlformelement::{FormControl, FormSubmitterElement, SubmittedFrom};
use crate::dom::htmlinputelement::text_value_widget::TextValueWidget;
use crate::dom::input_element::HTMLInputElement;
use crate::dom::input_element::input_type::{InputType, SpecificInputActivationType, SpecificInputType};
use crate::dom::mouseevent::MouseEvent;
use crate::dom::node::{Node, NodeTraits};

#[derive(Default, JSTraceable, MallocSizeOf, PartialEq)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct ImageInputType {
    text_value_widget: TextValueWidget,
    pub(super) loader: MutNullableDom<HTMLImageElement>,
    pub(super) selected_x: Cell<i32>,
    pub(super) selected_y: Cell<i32>,
}

#[derive(Clone, Copy)]
pub(crate) struct ImageInputActivation;

impl SpecificInputType for ImageInputType {
    fn value_for_shadow_dom(&self, input: &HTMLInputElement) -> DOMString {
        let element = input.upcast::<Element>();
        // An explicit empty alt suppresses the fallback, unlike a missing alt.
        if let Some(alt) = element.get_nullable_string_attribute(&local_name!("alt")) {
            return alt;
        }
        let value = element.get_nullable_string_attribute(&local_name!("value"));
        if value.as_ref().is_none_or(|text| text.is_empty()) &&
            let Some(title) = element.get_nullable_string_attribute(&local_name!("title"))
        {
            return title;
        }
        value.unwrap_or_else(|| DEFAULT_SUBMIT_VALUE.into())
    }

    fn update_shadow_tree(&self, cx: &mut JSContext, input: &HTMLInputElement) {
        self.text_value_widget.update_shadow_tree(cx, input)
    }
}

impl SpecificInputActivationType for ImageInputActivation {
    /// <https://html.spec.whatwg.org/multipage/#image-button-state-(type=image):input-activation-behavior>
    fn activation_behavior(
        &self,
        cx: &mut JSContext,
        input: &HTMLInputElement,
        event: &Event,
        _target: &EventTarget,
    ) {
        // Step 1: If the element does not have a form owner, then return.
        if let Some(form_owner) = input.form_owner() {
            let document = input.owner_document();

            // Step 2: If the element's node document is not fully active, then return.
            if !document.is_fully_active() {
                return;
            }

            // Step 3. Submit listeners can read the selected coordinate synchronously.
            let (x, y) = event.downcast::<MouseEvent>().map_or((0, 0), |mouse| {
                mouse.image_submit_coordinates(input.upcast::<Node>())
            });
            if let InputType::Image(image) = &*input.input_type() {
                image.selected_x.set(x);
                image.selected_y.set(y);
            }

            // Step 4: Submit the element's form owner from the element with userInvolvement
            // set to event's user navigation involvement.
            form_owner.submit(
                cx,
                SubmittedFrom::NotFromForm,
                FormSubmitterElement::Input(input),
            )
        }
    }
}
