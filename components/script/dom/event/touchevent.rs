/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::reflector::{
    reflect_dom_object_with_cx, reflect_dom_object_with_proto_and_cx,
};
use style::Atom;

use crate::dom::bindings::codegen::Bindings::TouchEventBinding::{
    TouchEventInit, TouchEventMethods,
};
use crate::dom::bindings::codegen::Bindings::UIEventBinding::UIEventMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::event::{Event, EventBubbles, EventCancelable, EventComposed};
use crate::dom::touchlist::TouchList;
use crate::dom::uievent::UIEvent;
use crate::dom::window::Window;

/// <https://w3c.github.io/touch-events/#dom-touchevent>
#[dom_struct]
pub(crate) struct TouchEvent {
    uievent: UIEvent,

    /// <https://w3c.github.io/touch-events/#dom-touchevent-touches>
    touches: MutNullableDom<TouchList>,

    /// <https://w3c.github.io/touch-events/#dom-touchevent-targettouches>
    target_touches: MutNullableDom<TouchList>,

    /// <https://w3c.github.io/touch-events/#dom-touchevent-changedtouches>
    changed_touches: MutNullableDom<TouchList>,

    /// <https://w3c.github.io/touch-events/#dom-touchevent-altkey>
    alt_key: Cell<bool>,

    /// <https://w3c.github.io/touch-events/#dom-touchevent-metakey>
    meta_key: Cell<bool>,

    /// <https://w3c.github.io/touch-events/#dom-touchevent-ctrlkey>
    ctrl_key: Cell<bool>,

    /// <https://w3c.github.io/touch-events/#dom-touchevent-shiftkey>
    shift_key: Cell<bool>,
}

impl TouchEvent {
    fn new_inherited() -> TouchEvent {
        TouchEvent {
            uievent: UIEvent::new_inherited(),
            touches: Default::default(),
            target_touches: Default::default(),
            changed_touches: Default::default(),
            ctrl_key: Cell::new(false),
            shift_key: Cell::new(false),
            alt_key: Cell::new(false),
            meta_key: Cell::new(false),
        }
    }

    pub(crate) fn new_uninitialized(cx: &mut JSContext, window: &Window) -> DomRoot<TouchEvent> {
        reflect_dom_object_with_cx(Box::new(TouchEvent::new_inherited()), window, cx)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        event_type: Atom,
        can_bubble: EventBubbles,
        cancelable: EventCancelable,
        composed: EventComposed,
        view: Option<&Window>,
        detail: i32,
        touches: &TouchList,
        changed_touches: &TouchList,
        target_touches: &TouchList,
        ctrl_key: bool,
        alt_key: bool,
        shift_key: bool,
        meta_key: bool,
    ) -> DomRoot<TouchEvent> {
        let ev = TouchEvent::new_uninitialized(cx, window);
        ev.touches.set(Some(touches));
        ev.changed_touches.set(Some(changed_touches));
        ev.target_touches.set(Some(target_touches));
        ev.upcast::<UIEvent>().init_event(
            event_type,
            bool::from(can_bubble),
            bool::from(cancelable),
            view,
            detail,
        );
        ev.upcast::<Event>().set_composed(bool::from(composed));
        ev.ctrl_key.set(ctrl_key);
        ev.alt_key.set(alt_key);
        ev.shift_key.set(shift_key);
        ev.meta_key.set(meta_key);
        ev
    }
}

impl TouchEventMethods<crate::DomTypeHolder> for TouchEvent {
    /// <https://w3c.github.io/touch-events/#dom-touchevent-touchevent>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        event_type: DOMString,
        init: &TouchEventInit,
    ) -> DomRoot<TouchEvent> {
        let ev = reflect_dom_object_with_proto_and_cx(
            Box::new(Self::new_inherited()),
            window,
            proto,
            cx,
        );
        let modifiers = &init.parent;
        let ui = &modifiers.parent;
        ev.uievent.init_event(
            event_type.into(),
            ui.parent.bubbles,
            ui.parent.cancelable,
            ui.view.as_deref(),
            ui.detail,
        );
        ev.uievent.set_which(ui.which);
        ev.upcast::<Event>().set_composed(ui.parent.composed);
        ev.ctrl_key.set(modifiers.ctrlKey);
        ev.alt_key.set(modifiers.altKey);
        ev.shift_key.set(modifiers.shiftKey);
        ev.meta_key.set(modifiers.metaKey);

        // Leave empty lists for the corresponding getter to create on first access.
        for (slot, touches) in [
            (&ev.touches, &init.touches),
            (&ev.target_touches, &init.targetTouches),
            (&ev.changed_touches, &init.changedTouches),
        ] {
            if !touches.is_empty() {
                let refs: Vec<_> = touches.iter().map(|touch| &**touch).collect();
                slot.set(Some(&TouchList::new(cx, window, &refs)));
            }
        }
        ev
    }

    /// <https://w3c.github.io/touch-events/#widl-TouchEvent-ctrlKey>
    fn CtrlKey(&self) -> bool {
        self.ctrl_key.get()
    }

    /// <https://w3c.github.io/touch-events/#widl-TouchEvent-shiftKey>
    fn ShiftKey(&self) -> bool {
        self.shift_key.get()
    }

    /// <https://w3c.github.io/touch-events/#widl-TouchEvent-altKey>
    fn AltKey(&self) -> bool {
        self.alt_key.get()
    }

    /// <https://w3c.github.io/touch-events/#widl-TouchEvent-metaKey>
    fn MetaKey(&self) -> bool {
        self.meta_key.get()
    }

    /// <https://w3c.github.io/touch-events/#widl-TouchEventInit-touches>
    fn Touches(&self, cx: &mut JSContext) -> DomRoot<TouchList> {
        self.touches
            .or_init(|| TouchList::new(cx, self.global().as_window(), &[]))
    }

    /// <https://w3c.github.io/touch-events/#widl-TouchEvent-targetTouches>
    fn TargetTouches(&self, cx: &mut JSContext) -> DomRoot<TouchList> {
        self.target_touches
            .or_init(|| TouchList::new(cx, self.global().as_window(), &[]))
    }

    /// <https://w3c.github.io/touch-events/#widl-TouchEvent-changedTouches>
    fn ChangedTouches(&self, cx: &mut JSContext) -> DomRoot<TouchList> {
        self.changed_touches
            .or_init(|| TouchList::new(cx, self.global().as_window(), &[]))
    }

    /// <https://dom.spec.whatwg.org/#dom-event-istrusted>
    fn IsTrusted(&self) -> bool {
        self.uievent.IsTrusted()
    }
}
