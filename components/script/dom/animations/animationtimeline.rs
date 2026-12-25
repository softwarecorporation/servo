/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::rc::Rc;

use dom_struct::dom_struct;
use script_bindings::num::Finite;
use script_bindings::reflector::Reflector;
use time::Duration;

use crate::dom::bindings::codegen::Bindings::AnimationTimelineBinding::AnimationTimelineMethods;
use crate::dom::performance::performance::ToDOMHighResTimeStamp;

/// <https://drafts.csswg.org/web-animations-1/#animationtimeline>
#[dom_struct]
pub(crate) struct AnimationTimeline {
    reflector_: Reflector,
    /// Only the document's default timeline advances this shared frame sample.
    #[no_trace]
    #[conditional_malloc_size_of]
    frame_time: Rc<Cell<Duration>>,
    /// <https://drafts.csswg.org/web-animations-1/#dom-documenttimelineoptions-origintime>
    origin_time_ms: f64,
}

impl AnimationTimeline {
    pub(crate) fn new_inherited(current_time: Duration) -> Self {
        Self {
            reflector_: Reflector::new(),
            frame_time: Rc::new(Cell::new(current_time)),
            origin_time_ms: 0.0,
        }
    }

    pub(crate) fn with_origin_time(&self, origin_time_ms: f64) -> Self {
        Self {
            reflector_: Reflector::new(),
            frame_time: Rc::clone(&self.frame_time),
            origin_time_ms,
        }
    }

    pub(crate) fn current_time_in_seconds(&self) -> f64 {
        self.frame_time.get().as_seconds_f64() - self.origin_time_ms / 1000.0
    }

    pub(crate) fn current_time_in_milliseconds(&self) -> f64 {
        *self.frame_time.get().to_dom_high_res_time_stamp() - self.origin_time_ms
    }

    pub(crate) fn set_current_time(&self, duration: Duration) {
        self.frame_time.set(duration);
    }

    pub(crate) fn advance_specific(&self, by: Duration) {
        self.frame_time.set(self.frame_time.get() + by);
    }
}

impl AnimationTimelineMethods<crate::DomTypeHolder> for AnimationTimeline {
    fn GetDuration(&self) -> Option<Finite<f64>> {
        // Document timelines have no fixed end.
        None
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animationtimeline-currenttime>
    fn GetCurrentTime(&self) -> Option<Finite<f64>> {
        Finite::new(self.current_time_in_milliseconds())
    }
}
