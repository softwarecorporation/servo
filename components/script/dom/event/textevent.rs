/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::reflect_dom_object_with_cx;

use crate::dom::bindings::codegen::Bindings::TextEventBinding::TextEventMethods;
use crate::dom::bindings::codegen::Bindings::UIEventBinding::UIEventMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::event::Event;
use crate::dom::uievent::UIEvent;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct TextEvent {
    uievent: UIEvent,
    data: DomRefCell<DOMString>,
}

impl TextEvent {
    pub(crate) fn new_uninitialized(cx: &mut JSContext, window: &Window) -> DomRoot<Self> {
        reflect_dom_object_with_cx(
            Box::new(Self {
                uievent: UIEvent::new_inherited(),
                data: Default::default(),
            }),
            window,
            cx,
        )
    }
}

impl TextEventMethods<crate::DomTypeHolder> for TextEvent {
    fn Data(&self) -> DOMString {
        self.data.borrow().clone()
    }

    fn InitTextEvent(
        &self,
        event_type: DOMString,
        bubbles: bool,
        cancelable: bool,
        view: Option<&Window>,
        data: DOMString,
    ) {
        if self.upcast::<Event>().dispatching() {
            return;
        }
        self.uievent
            .init_event(event_type.into(), bubbles, cancelable, view, 0);
        *self.data.borrow_mut() = data;
    }

    fn IsTrusted(&self) -> bool {
        self.uievent.IsTrusted()
    }
}
