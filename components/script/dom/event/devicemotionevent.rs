/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::num::Finite;
use script_bindings::reflector::reflect_dom_object_with_proto_and_cx;

use crate::dom::bindings::codegen::Bindings::DeviceMotionEventBinding::{
    DeviceMotionEventInit, DeviceMotionEventMethods,
};
use crate::dom::bindings::codegen::Bindings::EventBinding::EventMethods;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::event::Event;
use crate::dom::event::devicemotioneventacceleration::DeviceMotionEventAcceleration;
use crate::dom::event::devicemotioneventrotationrate::DeviceMotionEventRotationRate;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct DeviceMotionEvent {
    event: Event,
    acceleration: Option<Dom<DeviceMotionEventAcceleration>>,
    acceleration_including_gravity: Option<Dom<DeviceMotionEventAcceleration>>,
    rotation_rate: Option<Dom<DeviceMotionEventRotationRate>>,
    interval: Finite<f64>,
}

impl DeviceMotionEvent {
    pub(crate) fn new_uninitialized(cx: &mut JSContext, window: &Window) -> DomRoot<Self> {
        Self::new_with_proto(cx, window, None, &DeviceMotionEventInit::empty())
    }

    fn new_with_proto(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        init: &DeviceMotionEventInit,
    ) -> DomRoot<Self> {
        let acceleration = init
            .acceleration
            .as_ref()
            .map(|data| DeviceMotionEventAcceleration::new(cx, window, data));
        let acceleration_including_gravity = init
            .accelerationIncludingGravity
            .as_ref()
            .map(|data| DeviceMotionEventAcceleration::new(cx, window, data));
        let rotation_rate = init
            .rotationRate
            .as_ref()
            .map(|data| DeviceMotionEventRotationRate::new(cx, window, data));
        reflect_dom_object_with_proto_and_cx(
            Box::new(Self {
                event: Event::new_inherited(),
                acceleration: acceleration.as_deref().map(Dom::from_ref),
                acceleration_including_gravity: acceleration_including_gravity
                    .as_deref()
                    .map(Dom::from_ref),
                rotation_rate: rotation_rate.as_deref().map(Dom::from_ref),
                interval: init.interval,
            }),
            window,
            proto,
            cx,
        )
    }
}

impl DeviceMotionEventMethods<crate::DomTypeHolder> for DeviceMotionEvent {
    /// <https://w3c.github.io/deviceorientation/#dom-devicemotionevent-devicemotionevent>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        type_: DOMString,
        init: &DeviceMotionEventInit,
    ) -> DomRoot<Self> {
        let ev = Self::new_with_proto(cx, window, proto, init);
        ev.event
            .init_event(type_.into(), init.parent.bubbles, init.parent.cancelable);
        ev.event.set_composed(init.parent.composed);
        ev
    }

    /// <https://w3c.github.io/deviceorientation/#dom-devicemotionevent-acceleration>
    fn GetAcceleration(&self) -> Option<DomRoot<DeviceMotionEventAcceleration>> {
        self.acceleration.as_deref().map(DomRoot::from_ref)
    }

    /// <https://w3c.github.io/deviceorientation/#dom-devicemotionevent-accelerationincludinggravity>
    fn GetAccelerationIncludingGravity(&self) -> Option<DomRoot<DeviceMotionEventAcceleration>> {
        self.acceleration_including_gravity
            .as_deref()
            .map(DomRoot::from_ref)
    }

    /// <https://w3c.github.io/deviceorientation/#dom-devicemotionevent-rotationrate>
    fn GetRotationRate(&self) -> Option<DomRoot<DeviceMotionEventRotationRate>> {
        self.rotation_rate.as_deref().map(DomRoot::from_ref)
    }

    /// <https://w3c.github.io/deviceorientation/#dom-devicemotionevent-interval>
    fn Interval(&self) -> Finite<f64> {
        self.interval
    }

    /// <https://dom.spec.whatwg.org/#dom-event-istrusted>
    fn IsTrusted(&self) -> bool {
        self.event.IsTrusted()
    }
}
