/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::num::Finite;
use script_bindings::reflector::reflect_dom_object_with_proto_and_cx;

use crate::dom::bindings::codegen::Bindings::DeviceOrientationEventBinding::{
    DeviceOrientationEventInit, DeviceOrientationEventMethods,
};
use crate::dom::bindings::codegen::Bindings::EventBinding::EventMethods;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::event::Event;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct DeviceOrientationEvent {
    event: Event,
    alpha: Option<Finite<f64>>,
    beta: Option<Finite<f64>>,
    gamma: Option<Finite<f64>>,
    absolute: bool,
}

impl DeviceOrientationEvent {
    pub(crate) fn new_uninitialized(cx: &mut JSContext, window: &Window) -> DomRoot<Self> {
        Self::new_with_proto(cx, window, None, &DeviceOrientationEventInit::empty())
    }

    fn new_with_proto(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        init: &DeviceOrientationEventInit,
    ) -> DomRoot<Self> {
        reflect_dom_object_with_proto_and_cx(
            Box::new(Self {
                event: Event::new_inherited(),
                alpha: init.alpha,
                beta: init.beta,
                gamma: init.gamma,
                absolute: init.absolute,
            }),
            window,
            proto,
            cx,
        )
    }
}

impl DeviceOrientationEventMethods<crate::DomTypeHolder> for DeviceOrientationEvent {
    /// <https://w3c.github.io/deviceorientation/#dom-deviceorientationevent-deviceorientationevent>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        type_: DOMString,
        init: &DeviceOrientationEventInit,
    ) -> DomRoot<Self> {
        let ev = Self::new_with_proto(cx, window, proto, init);
        ev.event
            .init_event(type_.into(), init.parent.bubbles, init.parent.cancelable);
        ev.event.set_composed(init.parent.composed);
        ev
    }

    /// <https://w3c.github.io/deviceorientation/#dom-deviceorientationevent-alpha>
    fn GetAlpha(&self) -> Option<Finite<f64>> {
        self.alpha
    }

    /// <https://w3c.github.io/deviceorientation/#dom-deviceorientationevent-beta>
    fn GetBeta(&self) -> Option<Finite<f64>> {
        self.beta
    }

    /// <https://w3c.github.io/deviceorientation/#dom-deviceorientationevent-gamma>
    fn GetGamma(&self) -> Option<Finite<f64>> {
        self.gamma
    }

    /// <https://w3c.github.io/deviceorientation/#dom-deviceorientationevent-absolute>
    fn Absolute(&self) -> bool {
        self.absolute
    }

    /// <https://dom.spec.whatwg.org/#dom-event-istrusted>
    fn IsTrusted(&self) -> bool {
        self.event.IsTrusted()
    }
}
