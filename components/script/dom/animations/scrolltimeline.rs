/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::gc::HandleObject;
use script_bindings::inheritance::Castable;
use script_bindings::reflector::reflect_dom_object_with_proto_and_cx;
use script_bindings::root::{Dom, DomRoot};
use style::values::specified::animation::TimelineRangeName;
use time::Duration;

use crate::dom::bindings::codegen::Bindings::DocumentBinding::DocumentMethods;
use crate::dom::bindings::codegen::Bindings::ElementBinding::ElementMethods;
use crate::dom::bindings::codegen::Bindings::ScrollTimelineBinding::{
    ScrollAxis, ScrollTimelineMethods, ScrollTimelineOptions,
};
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::types::{AnimationTimeline, Element, Node, Window};
use crate::dom::viewtimeline::{CoverRange, ViewTimeline};

#[derive(Clone, Copy, PartialEq)]
enum SampleRange {
    Scroll(i32),
    View(CoverRange),
}

/// <https://drafts.csswg.org/scroll-animations-1/#scrolltimeline-interface>
#[dom_struct]
pub(crate) struct ScrollTimeline {
    animation_timeline: AnimationTimeline,
    source: Option<Dom<Element>>,
    axis: ScrollAxis,
    #[no_trace]
    #[ignore_malloc_size_of = "Inline timeline geometry"]
    snapshot: Cell<Option<(Duration, Option<(f64, SampleRange)>)>>,
}

impl ScrollTimeline {
    pub(super) fn new_inherited(window: &Window, source: Option<&Element>, axis: ScrollAxis) -> Self {
        Self {
            animation_timeline: window.Document().Timeline().upcast::<AnimationTimeline>().with_origin_time(0.),
            source: source.map(Dom::from_ref),
            axis,
            snapshot: Cell::new(None),
        }
    }

    pub(crate) fn snapshot_progress(&self) {
        // A rendering update can reuse the same timestamp under a test clock.
        self.snapshot.set(None);
        let _ = self.animation_timeline.progress();
    }

    pub(crate) fn scroll_progress(&self, frame: Duration) -> Option<f64> {
        self.sample(frame).map(|(progress, _)| progress)
    }

    pub(super) fn range_progress(&self, frame: Duration, name: TimelineRangeName) -> Option<f64> {
        let (progress, SampleRange::View(cover)) = self.sample(frame)? else {
            return None;
        };
        cover.range_progress(progress, name)
    }

    fn sample(&self, frame: Duration) -> Option<(f64, SampleRange)> {
        if let Some((sampled, value)) = self.snapshot.get() && sampled == frame {
            return value;
        }
        // Keep the same sample for all consumers, even after a synchronous reflow.
        let value = self.measure_progress();
        self.snapshot.set(Some((frame, value)));
        value
    }

    // Use the exact denominator of this frame's progress even after a reflow.
    pub(super) fn sampled_distance(&self) -> Option<i32> {
        let (_, Some((_, SampleRange::Scroll(distance)))) = self.snapshot.get()? else {
            return None;
        };
        Some(distance)
    }

    pub(crate) fn refresh_changed_range(&self) -> bool {
        let Some((frame, previous)) = self.snapshot.get() else {
            return false;
        };
        let current = self.measure_progress();
        // Scrolling during rAF alone must not change the frame's sample.
        if previous.map(|(_, range)| range) == current.map(|(_, range)| range) {
            return false;
        }
        self.snapshot.set(Some((frame, current)));
        true
    }

    fn measure_progress(&self) -> Option<(f64, SampleRange)> {
        if let Some(view) = self.downcast::<ViewTimeline>() {
            // Include the scroll range and crossing edges, even when the
            // cover span stays constant. geometry() excludes scroll position.
            let cover = view.cover(None, true)?;
            return Some((cover.progress()?, SampleRange::View(cover.geometry())));
        }
        let source = self.source.as_deref()?;
        let node = source.upcast::<Node>();
        if !node.is_connected() ||
            (node.owner_doc().GetScrollingElement().as_deref() != Some(source) &&
                !source.establishes_scroll_container())
        {
            return None;
        }
        let vertical = match self.axis {
            ScrollAxis::X => false,
            ScrollAxis::Y => true,
            ScrollAxis::Block => !source.style()?.writing_mode.is_vertical(),
            ScrollAxis::Inline => source.style()?.writing_mode.is_vertical(),
        };
        let (offset, range) = if vertical {
            (source.ScrollTop(), source.ScrollHeight() - source.ClientHeight())
        } else {
            (source.ScrollLeft(), source.ScrollWidth() - source.ClientWidth())
        };
        (range > 0).then(|| (offset.abs() * 100. / f64::from(range), SampleRange::Scroll(range)))
    }
}

impl ScrollTimelineMethods<crate::DomTypeHolder> for ScrollTimeline {
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        options: &ScrollTimelineOptions,
    ) -> DomRoot<Self> {
        let source = options.source.clone().unwrap_or_else(|| window.Document().GetScrollingElement());
        let timeline = reflect_dom_object_with_proto_and_cx(
            Box::new(Self::new_inherited(window, source.as_deref(), options.axis)),
            window,
            proto,
            cx,
        );
        if source.is_some() {
            timeline.snapshot_progress();
            window.Document().track_scroll_timeline(&timeline);
        }
        timeline
    }

    fn GetSource(&self) -> Option<DomRoot<Element>> {
        if let Some(view) = self.downcast::<ViewTimeline>() {
            return view.view_source();
        }
        self.source.as_ref().map(Dom::as_rooted)
    }

    fn Axis(&self) -> ScrollAxis {
        self.axis
    }
}
