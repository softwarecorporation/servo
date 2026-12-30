/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::num::Finite;
use script_bindings::reflector::reflect_dom_object_with_proto_and_cx;
use servo_base::cross_process_instant::CrossProcessInstant;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::AnimationPlaybackEventBinding::{
    AnimationPlaybackEventInit, AnimationPlaybackEventMethods,
};
use crate::dom::bindings::codegen::Bindings::EventBinding::EventMethods;
use crate::dom::bindings::codegen::UnionTypes::DoubleOrCSSNumericValue as CSSNumberish;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::event::Event;
use crate::dom::types::CSSNumericValue;
use crate::dom::window::Window;

#[derive(JSTraceable, MallocSizeOf)]
enum PlaybackTime {
    Number(Finite<f64>),
    Numeric(Dom<CSSNumericValue>),
}

impl PlaybackTime {
    fn new(time: &CSSNumberish) -> Self {
        match time {
            CSSNumberish::Double(value) => Self::Number(*value),
            CSSNumberish::CSSNumericValue(value) => Self::Numeric(Dom::from_ref(value)),
        }
    }

    fn value(&self) -> CSSNumberish {
        match self {
            Self::Number(value) => CSSNumberish::Double(*value),
            Self::Numeric(value) => CSSNumberish::CSSNumericValue(value.as_rooted()),
        }
    }
}

#[dom_struct]
pub(crate) struct AnimationPlaybackEvent {
    event: Event,
    current_time: Option<PlaybackTime>,
    timeline_time: Option<PlaybackTime>,
}

impl AnimationPlaybackEvent {
    pub(crate) fn new_at(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        type_: Atom,
        init: &AnimationPlaybackEventInit,
        timestamp: CrossProcessInstant,
    ) -> DomRoot<Self> {
        let ev = reflect_dom_object_with_proto_and_cx(
            Box::new(Self {
                event: Event::new_inherited_at(timestamp),
                current_time: init.currentTime.as_ref().map(PlaybackTime::new),
                timeline_time: init.timelineTime.as_ref().map(PlaybackTime::new),
            }),
            window,
            proto,
            cx,
        );
        ev.event
            .init_event(type_, init.parent.bubbles, init.parent.cancelable);
        ev.event.set_composed(init.parent.composed);
        ev
    }
}

impl AnimationPlaybackEventMethods<crate::DomTypeHolder> for AnimationPlaybackEvent {
    /// <https://drafts.csswg.org/web-animations-1/#dom-animationplaybackevent-animationplaybackevent>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        type_: DOMString,
        init: &AnimationPlaybackEventInit,
    ) -> DomRoot<Self> {
        Self::new_at(
            cx,
            window,
            proto,
            type_.into(),
            init,
            CrossProcessInstant::now(),
        )
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animationplaybackevent-currenttime>
    fn GetCurrentTime(&self) -> Option<CSSNumberish> {
        self.current_time.as_ref().map(PlaybackTime::value)
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animationplaybackevent-timelinetime>
    fn GetTimelineTime(&self) -> Option<CSSNumberish> {
        self.timeline_time.as_ref().map(PlaybackTime::value)
    }

    /// <https://dom.spec.whatwg.org/#dom-event-istrusted>
    fn IsTrusted(&self) -> bool {
        self.event.IsTrusted()
    }
}
