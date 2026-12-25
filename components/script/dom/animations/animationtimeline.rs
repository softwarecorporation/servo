/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::rc::Rc;

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::inheritance::Castable;
use script_bindings::num::Finite;
use script_bindings::reflector::Reflector;
use time::Duration;

use crate::dom::bindings::codegen::Bindings::AnimationTimelineBinding::AnimationTimelineMethods;
use crate::dom::bindings::codegen::Bindings::CSSBinding::CSSMethods;
use crate::dom::bindings::codegen::UnionTypes::DoubleOrCSSNumericValue as CSSNumberish;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::str::DOMString;
use crate::dom::css::css::CSS;
use crate::dom::performance::performance::ToDOMHighResTimeStamp;
use crate::dom::scrolltimeline::ScrollTimeline;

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

    pub(crate) fn is_progress(&self) -> bool {
        self.is::<ScrollTimeline>()
    }

    pub(super) fn translate_frame_time(&self, time: f64, other: &Self) -> Option<f64> {
        if self.is_progress() || other.is_progress() || !Rc::ptr_eq(&self.frame_time, &other.frame_time) {
            return None;
        }
        Some(time + self.origin_time_ms - other.origin_time_ms)
    }

    pub(crate) fn progress(&self) -> Option<f64> {
        self.downcast::<ScrollTimeline>()?.scroll_progress(self.frame_time.get())
    }

    pub(crate) fn percent(&self, cx: &mut JSContext, value: f64) -> CSSNumberish {
        CSSNumberish::CSSNumericValue(
            script_bindings::root::DomRoot::upcast(CSS::Percent(
                cx, self.global().as_window(), Finite::wrap(value),
            )),
        )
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
    fn GetDuration(&self, cx: &mut JSContext) -> Option<CSSNumberish> {
        self.is_progress().then(|| self.percent(cx, 100.))
    }

    fn CurrentTimeForRange(&self, cx: &mut JSContext, name: DOMString) -> Option<CSSNumberish> {
        let range = super::viewtimeline::named_range(&name.str())?;
        let timeline = self.downcast::<ScrollTimeline>()?;
        let progress = timeline.range_progress(self.frame_time.get(), range)?;
        Some(self.percent(cx, progress))
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animationtimeline-currenttime>
    fn GetCurrentTime(&self, cx: &mut JSContext) -> Option<CSSNumberish> {
        if self.is_progress() {
            return self.progress().map(|value| self.percent(cx, value));
        }
        Finite::new(self.current_time_in_milliseconds()).map(CSSNumberish::Double)
    }
}
