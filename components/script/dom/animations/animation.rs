/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::conversions::{ConversionResult, FromJSValConvertible, ToJSValConvertible};
use js::rust::{HandleObject, HandleValue, MutableHandleValue};
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::DocumentBinding::DocumentMethods;
use script_bindings::codegen::GenericBindings::WindowBinding::WindowMethods;
use script_bindings::inheritance::Castable;
use script_bindings::reflector::reflect_dom_object_with_proto_and_cx;
use script_bindings::root::DomRoot;
use std::cell::Cell;
use std::rc::Rc;
use style_traits::ToCss;

use crate::dom::animationeffect::AnimationEffect;
use crate::dom::bindings::codegen::Bindings::AnimatableBinding::{TimelineRange, TimelineRangeOffset};
use crate::dom::bindings::codegen::Bindings::AnimationBinding::{
    AnimationMethods, AnimationPlayState, AnimationReplaceState,
};
use crate::dom::bindings::codegen::Bindings::CSSNumericValueBinding::CSSNumericValueMethods;
use crate::dom::bindings::codegen::UnionTypes::DoubleOrCSSNumericValue as CSSNumberish;
use crate::dom::bindings::codegen::UnionTypes::StringOrTimelineRangeOffsetOrCSSNumericValue as Boundary;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::MutNullableDom;
use crate::dom::bindings::str::{DOMString, USVString};
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::Promise;
use crate::dom::types::{AnimationTimeline, CSSNumericValue, ScrollTimeline};
use crate::dom::viewtimeline::{AttachmentRange, CoverRange, ViewTimeline};
use crate::dom::window::Window;
use crate::script_runtime::JSContext as SafeJSContext;

/// <https://drafts.csswg.org/web-animations-1/#animation>
#[dom_struct]
pub(crate) struct Animation {
    event_target: EventTarget,
    id: DomRefCell<DOMString>,

    /// <https://drafts.csswg.org/web-animations-1/#timeline>
    timeline: MutNullableDom<AnimationTimeline>,
    progress_snapshot: Cell<Option<f64>>,
    #[no_trace]
    #[ignore_malloc_size_of = "Inline view timeline geometry"]
    view_snapshot: Cell<Option<CoverRange>>,
    scroll_bounds_snapshot: Cell<Option<(f64, f64)>>,
    auto_aligned: Cell<bool>,
    #[no_trace]
    #[ignore_malloc_size_of = "Stylo specified animation ranges"]
    attachment: DomRefCell<Option<Box<AttachmentRange>>>,

    /// <https://drafts.csswg.org/web-animations-1/#animation-associated-effect>
    associated_effect: MutNullableDom<AnimationEffect>,
    start: Cell<Option<f64>>,
    hold: Cell<Option<f64>>,
    rate: Cell<Finite<f64>>,
    pending_rate: Cell<Option<Finite<f64>>>,
    pending_play: Cell<Option<bool>>,
    pending_frame_time: Cell<Option<f64>>,
    order: u64,
    #[ignore_malloc_size_of = "Shared promise"]
    ready: DomRefCell<Option<Rc<Promise>>>,
    #[ignore_malloc_size_of = "Shared promise"]
    finished: DomRefCell<Option<Rc<Promise>>>,
    finish_notified: Cell<bool>,
    finish_queued: Cell<bool>,
    replace_state: Cell<AnimationReplaceState>,
}

impl Animation {
    pub(crate) fn new_inherited() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self {
            order: NEXT.fetch_add(1, Ordering::Relaxed),
            event_target: EventTarget::new_inherited(),
            id: Default::default(),
            timeline: Default::default(),
            progress_snapshot: Default::default(),
            view_snapshot: Default::default(),
            scroll_bounds_snapshot: Default::default(),
            auto_aligned: Default::default(),
            attachment: Default::default(),
            associated_effect: Default::default(),
            start: Default::default(),
            hold: Default::default(),
            rate: Cell::new(Finite::wrap(1.)),
            pending_rate: Default::default(),
            pending_play: Default::default(),
            pending_frame_time: Default::default(),
            ready: Default::default(),
            finished: Default::default(),
            finish_notified: Cell::new(false),
            finish_queued: Cell::new(false),
            replace_state: Cell::new(AnimationReplaceState::Active),
        }
    }

    fn new_with_proto_and_cx(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
    ) -> DomRoot<Self> {
        reflect_dom_object_with_proto_and_cx(Box::new(Self::new_inherited()), global, proto, cx)
    }

    /// <https://drafts.csswg.org/web-animations-1/#animation-set-the-timeline-of-an-animation>
    fn set_the_timeline(&self, timeline: Option<&AnimationTimeline>) {
        // A pending play created in rAF still belongs to that frame when
        // switching between document timelines driven by the same clock.
        self.pending_frame_time.set(self.pending_frame_time.get().and_then(|time| {
            self.timeline.get()?.translate_frame_time(time, timeline?)
        }));
        self.timeline.set(timeline);
        self.progress_snapshot.set(None);
        self.view_snapshot.set(None);
        self.scroll_bounds_snapshot.set(None);
        self.auto_aligned.set(false);
    }

    pub(crate) fn set_attachment(&self, range: Option<Box<AttachmentRange>>) {
        *self.attachment.borrow_mut() = range;
    }

    fn get_range(&self, cx: &mut JSContext, start: bool, result: MutableHandleValue) -> Fallible<()> {
        let boundary = self.attachment.borrow().as_ref().map(|range| range.boundary(start).clone());
        let Some(value) = boundary.filter(|v| !v.name.is_normal()) else {
            DOMString::from("normal").safe_to_jsval(cx, result);
            return Ok(());
        };
        let name = if value.name.is_none() {
            TimelineRange::None
        } else {
            value.name.to_css_string().parse().map_err(|_| Error::Type(c"Invalid range name".to_owned()))?
        };
        // Reify a fresh value, so mutating a returned CSSUnitValue cannot edit the range.
        let text = match &value.lp {
            style::values::specified::LengthPercentage::Calc(calc) => calc.0.as_percentage()
                .map_or_else(|| value.lp.to_css_string(), |p| p.to_css_string()),
            _ => value.lp.to_css_string(),
        };
        let offset = CSSNumericValue::Parse(cx, self.global().as_window(), USVString(text))?;
        TimelineRangeOffset { rangeName: name, offset: Some(offset) }.safe_to_jsval(cx, result);
        Ok(())
    }

    fn set_range(&self, cx: &mut JSContext, start: bool, value: HandleValue) -> ErrorResult {
        // Dictionary getters may re-enter the opposite setter. Finish conversion
        // and parsing before borrowing the current attachment or changing it.
        let value = match Boundary::safe_from_jsval(cx, value, ()).map_err(|_| Error::JSFailed)? {
            ConversionResult::Success(value) => value,
            ConversionResult::Failure(message) => return Err(Error::Type(message.into_owned())),
        };
        let (a, b) = if start { (Some(value), None) } else { (None, Some(value)) };
        let parsed = AttachmentRange::parse(self.global().as_window(), a, b)?
            .expect("one attachment boundary was supplied");
        {
            let mut range = self.attachment.borrow_mut();
            if let Some(current) = range.as_mut() {
                current.replace_boundary(start, *parsed);
            } else {
                *range = Some(parsed);
            }
        }
        if let Some(timeline) = self.timeline.get().filter(|t| t.is_progress()) {
            if timeline.is::<ViewTimeline>() {
                self.snapshot_progress();
            } else {
                self.scroll_bounds_snapshot.set(self.sample_scroll_bounds(&timeline));
                if self.auto_aligned.get() && self.start.get().is_some() {
                    self.align_start();
                    self.hold.set(None);
                }
            }
            if self.PlayState() != AnimationPlayState::Idle {
                self.schedule();
            }
        }
        Ok(())
    }

    pub(super) fn view_snapshot(&self) -> Option<CoverRange> {
        self.view_snapshot.get()
    }

    pub(super) fn keyframe_range(&self, needs_scroll: bool) -> Option<CoverRange> {
        self.timeline.get()?.downcast::<ViewTimeline>()?.cover(self.attachment.borrow().as_deref(), needs_scroll)
    }

    pub(crate) fn is_progress(&self) -> bool {
        self.timeline.get().is_some_and(|t| t.is_progress())
    }

    pub(crate) fn watches_progress(&self) -> bool {
        self.is_progress() && (self.Pending() || self.start.get().is_some())
    }

    pub(crate) fn snapshot_progress(&self) {
        if let Some(timeline) = self.timeline.get().filter(|t| t.is_progress()) {
            if let Some(view) = timeline.downcast::<ViewTimeline>() {
                // A view's cover can end before the scrollport reaches its limit.
                let cover = view.cover(self.attachment.borrow().as_deref(), true);
                let progress = cover.as_ref().and_then(CoverRange::progress);
                self.progress_snapshot.set(progress);
                let geometry = cover.filter(|_| progress.is_some()).map(CoverRange::geometry);
                if self.view_snapshot.replace(geometry) != geometry && geometry.is_some()
                    && self.auto_aligned.get() && self.start.get().is_some()
                {
                    self.align_start();
                    self.hold.set(None);
                }
            } else {
                self.progress_snapshot.set(timeline.progress());
                let bounds = self.sample_scroll_bounds(&timeline);
                if self.scroll_bounds_snapshot.replace(bounds) != bounds && bounds.is_some()
                    && self.auto_aligned.get() && self.start.get().is_some()
                {
                    self.align_start();
                    self.hold.set(None);
                }
            }
        }
    }

    fn sample_scroll_bounds(&self, timeline: &AnimationTimeline) -> Option<(f64, f64)> {
        use crate::dom::bindings::codegen::Bindings::KeyframeEffectBinding::KeyframeEffectMethods;
        let distance = timeline.downcast::<ScrollTimeline>()?.sampled_distance()?;
        let attachment = self.attachment.borrow();
        let range = attachment.as_ref()?;
        let effect = self.associated_effect.get()?;
        let target = effect.downcast::<crate::dom::types::KeyframeEffect>()?.GetTarget()?;
        range.sample_lengths(&target, distance)
    }

    fn attachment_bounds(&self) -> (f64, f64) {
        if let Some(view) = self.view_snapshot.get() {
            return view.attachment_percent();
        }
        if let Some(range) = self.attachment.borrow().as_ref()
            && self.timeline.get().is_some_and(|t| t.is_progress() && !t.is::<ViewTimeline>())
        {
            return self.scroll_bounds_snapshot.get().unwrap_or_else(|| range.scroll_bounds(None));
        }
        (0., 100.)
    }

    pub(super) fn aligned_boundary(&self, backwards: bool) -> bool {
        if !self.auto_aligned.get() || self.effective_rate().abs() != 1. || !self.is_progress() {
            return false;
        }
        if let Some(view) = self.view_snapshot.get() {
            return view.aligned_boundary(backwards);
        }
        let (start, end) = self.attachment_bounds();
        if backwards { start <= 0. } else { end >= 100. }
    }

    fn align_start(&self) {
        let (a, b) = self.attachment_bounds();
        self.start.set(Some(if *self.rate.get() < 0. { b } else { a }));
        self.auto_aligned.set(true);
    }

    pub(super) fn progress_duration(&self) -> Option<f64> {
        self.is_progress().then(|| {
            let (a, b) = self.attachment_bounds();
            (b - a).max(0.)
        })
    }

    fn now(&self) -> Option<f64> {
        let timeline = self.timeline.get()?;
        if timeline.is_progress() {
            self.progress_snapshot.get()
        } else {
            Some(timeline.current_time_in_milliseconds())
        }
    }

    fn read_time(&self, cx: &mut JSContext, value: CSSNumberish) -> Fallible<Finite<f64>> {
        use crate::dom::bindings::codegen::Bindings::CSSUnitValueBinding::CSSUnitValueMethods;
        if self.is_progress() {
            let CSSNumberish::CSSNumericValue(value) = value else {
                return Err(Error::Type(c"Expected a percentage".to_owned()));
            };
            return Ok(value.To(cx, USVString("percent".into()))?.Value());
        }
        match value {
            CSSNumberish::Double(time) => Ok(time),
            CSSNumberish::CSSNumericValue(value) => value.milliseconds(),
        }
    }

    pub(super) fn typed_time(&self, cx: &mut JSContext, time: f64) -> Option<CSSNumberish> {
        let time = Finite::new(time)?;
        if let Some(timeline) = self.timeline.get().filter(|t| t.is_progress()) {
            return Some(timeline.percent(cx, *time));
        }
        Some(CSSNumberish::Double(time))
    }

    pub(crate) fn local_time(&self) -> Option<f64> {
        self.hold
            .get()
            .or_else(|| Some((self.now()? - self.start.get()?) * *self.rate.get()))
    }

    pub(crate) fn order(&self) -> u64 {
        self.order
    }

    pub(super) fn effective_rate(&self) -> f64 {
        *self.pending_rate.get().unwrap_or_else(|| self.rate.get())
    }

    fn apply_pending_rate(&self) {
        if let Some(rate) = self.pending_rate.take() {
            self.rate.set(rate);
        }
    }

    fn boundary(&self) -> f64 {
        if self.effective_rate() < 0. {
            0.
        } else {
            self.end()
        }
    }

    fn resume_at(&self, now: f64, time: f64) {
        self.auto_aligned.set(false);
        let rate = *self.rate.get();
        if rate == 0. {
            self.start.set(Some(now));
            self.hold.set(Some(time));
        } else {
            self.start.set(Some(now - time / rate));
            self.hold.set(None);
        }
    }

    fn end(&self) -> f64 {
        self.associated_effect
            .get()
            .map_or_else(|| self.progress_duration().unwrap_or_default(), |effect| effect.end_time())
    }

    pub(crate) fn remove_replaced(&self) {
        self.replace_state.set(AnimationReplaceState::Removed);
        self.queue_playback_event("remove".into());
    }

    pub(super) fn publish(&self, time: Option<f64>) {
        // A pending progress animation can be current before its first sample.
        let pending = time.is_none() && self.Pending() && self.is_progress() &&
            self.ReplaceState() != AnimationReplaceState::Removed;
        self.publish_effect(time, pending);
    }

    pub(super) fn unpublish(&self) {
        // The old target must forget this animation even while play is pending.
        self.publish_effect(None, false);
    }

    fn publish_effect(&self, time: Option<f64>, pending: bool) {
        let time = time.filter(|_| self.ReplaceState() != AnimationReplaceState::Removed);
        if let Some(effect) = self.associated_effect.get() {
            if let Some(frames) = effect.downcast::<crate::dom::types::KeyframeEffect>() {
                let rate = self.effective_rate();
                let progress = time.and_then(|t| effect.progress(t, rate < 0.));
                let current = time.is_some_and(|t| (rate > 0. && t < self.end()) || (rate < 0. && t > 0.));
                use crate::dom::bindings::codegen::Bindings::KeyframeEffectBinding::KeyframeEffectMethods;
                if let Some(target) = frames.GetTarget() {
                    target.set_animation_relevance(self, pending || current || progress.is_some());
                    if progress.is_some() && !self.is_progress() && self.PlayState() == AnimationPlayState::Finished {
                        let window = self.global();
                        let window = window.as_window();
                        window.Document().animations().check_replacement(window, &target);
                    }
                }
                frames.publish(self.order, progress);
            }
        }
    }

    pub(crate) fn schedule(&self) {
        // Extending an effect can put a previously finished animation back in play.
        if self.start.get().is_some()
            && self.hold.get().is_some()
            && !self.Pending()
            && *self.rate.get() != 0.
            && self.PlayState() == AnimationPlayState::Running
        {
            self.hold.set(None);
        }
        self.publish(self.local_time());
        let state = self.PlayState();
        if state == AnimationPlayState::Finished {
            if !self.finish_notified.get() && !self.finish_queued.replace(true) {
                crate::script_thread::ScriptThread::enqueue_microtask(
                    crate::microtask::Microtask::AnimationFinish(
                        script_bindings::root::Dom::from_ref(self),
                    ),
                );
            }
        } else if self.finish_notified.replace(false) {
            self.finished.take();
        }
        // A paused seek already published its sample. Only pending operations
        // and advancing timelines need another rendering opportunity.
        if self.is_progress() {
            if !self.watches_progress() {
                self.global().as_window().Document().animations().stop_watching(self);
                return;
            }
        } else if self.timeline.get().is_none()
            || (!self.Pending() && (state != AnimationPlayState::Running || *self.rate.get() == 0.)) {
            return;
        }
        let global = self.global();
        let window = global.as_window();
        window.Document().animations().schedule(window, self);
    }

    fn queue_playback_event(&self, name: stylo_atoms::Atom) {
        let global = self.global();
        let window = global.as_window();
        // Snapshot both times now: script can seek, restart or cancel before dispatch.
        window.Document().animations().queue_playback_event(
            window,
            self,
            name,
            self.local_time().and_then(Finite::new),
            self.now().and_then(Finite::new),
        );
    }

    pub(crate) fn notify_finish(&self, cx: &mut JSContext) {
        self.finish_queued.set(false);
        if self.PlayState() != AnimationPlayState::Finished || self.finish_notified.replace(true) {
            return;
        }
        self.queue_playback_event("finish".into());
        let finished = self.finished.borrow().clone();
        if let Some(promise) = finished.filter(|p| p.is_pending()) {
            let mut realm = crate::realms::enter_auto_realm(cx, self);
            promise.resolve_native(&mut realm, self);
        }
    }

    fn complete_ready(&self, cx: &mut JSContext) {
        self.pending_play.set(None);
        self.pending_frame_time.set(None);
        let ready = self.ready.borrow().clone();
        if let Some(promise) = ready.filter(|p| p.is_pending()) {
            promise.resolve_native(cx, self);
        }
    }

    pub(crate) fn tick(&self, cx: &mut JSContext) -> bool {
        // A scroll reversal can leave the finished interval. Keep an explicit
        // out-of-range seek held only while the unconstrained time stays there.
        if self.is_progress() && let Some(start) = self.start.get() {
            let rate = *self.rate.get();
            if rate != 0. && self.now().is_none_or(|now| {
                let time = (now - start) * rate;
                if rate > 0. { time < self.end() } else { time > 0. }
            }) {
                self.hold.set(None);
            }
        }
        if let Some(play) = self.pending_play.get() {
            let Some(now) = self.now() else {
                self.publish(self.local_time());
                return false;
            };
            let current = self.local_time();
            let changing_rate = self.pending_rate.get().is_some();
            // PlayState uses the pending direction but still samples the old
            // rate and start together. Applying the new rate first can make
            // that old start look finished and leave playback held forever.
            let already_finished = play && self.PlayState() == AnimationPlayState::Finished;
            self.apply_pending_rate();
            let align = self.is_progress() && current.is_none();
            if align {
                self.align_start();
            }
            let current = current.or_else(|| self.local_time()).unwrap_or_default();
            if play {
                if !align && (changing_rate || self.start.get().is_none()) {
                    // Preserve an explicit seek past the boundary, but let the
                    // normal finish step clamp a boundary crossed since rAF.
                    self.resume_at(self.pending_frame_time.get().unwrap_or(now), current);
                    if already_finished {
                        self.hold.set(Some(current));
                    }
                }
            } else {
                self.start.set(None);
                self.hold.set(Some(current));
            }
            self.complete_ready(cx);
        }
        if self.PlayState() == AnimationPlayState::Finished {
            if self.hold.get().is_none() {
                self.hold.set(Some(self.boundary()));
            }
            self.notify_finish(cx);
        } else if self.finish_notified.replace(false) {
            self.finished.take();
        }
        self.publish(self.local_time());
        !self.is_progress() && *self.rate.get() != 0.
            && self.PlayState() == AnimationPlayState::Running
            && self.now().is_some()
    }
}

impl AnimationMethods<crate::DomTypeHolder> for Animation {
    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-animation>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        effect: Option<&AnimationEffect>,
        timeline: Option<Option<&AnimationTimeline>>,
    ) -> DomRoot<Self> {
        // Step 1. Let animation be a new Animation object.
        let animation = Self::new_with_proto_and_cx(cx, window.upcast(), proto);

        // Step 2. Run the procedure to set the timeline of an animation on animation passing timeline
        // as the new timeline; or, if the timeline argument is missing, passing the default document
        // timeline of the Document associated with the Window that is the current global object.
        match timeline {
            Some(value) => animation.set_the_timeline(value),
            None => animation.set_the_timeline(Some(window.Document().Timeline().upcast())),
        }

        // Step 3. Run the procedure to set the associated effect of an animation on animation passing
        // source as the new effect.
        animation.SetEffect(effect);

        animation
    }

    fn GetEffect(&self) -> Option<DomRoot<AnimationEffect>> {
        self.associated_effect.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#animation-set-the-associated-effect-of-an-animation>
    fn SetEffect(&self, effect: Option<&AnimationEffect>) {
        let previous = self.associated_effect.get();
        if previous.as_deref() == effect {
            return;
        }
        if let Some(old) = previous {
            self.unpublish();
            old.animation().set(None);
        }
        if let Some(new) = effect {
            if let Some(owner) = new.animation().get() {
                owner.SetEffect(None);
            }
            new.animation().set(Some(self));
        }
        self.associated_effect.set(effect);
        if self.PlayState() != AnimationPlayState::Idle {
            self.schedule();
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-id>
    fn Id(&self) -> DOMString {
        self.id.borrow().clone()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-id>
    fn SetId(&self, value: DOMString) {
        *self.id.borrow_mut() = value;
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-timeline>
    fn GetTimeline(&self) -> Option<DomRoot<AnimationTimeline>> {
        self.timeline.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-timeline>
    fn SetTimeline(&self, value: Option<&AnimationTimeline>) {
        if self.timeline.get().as_deref() == value {
            return;
        }
        let was_progress = self.is_progress();
        let state = self.PlayState();
        let time = self.local_time();
        let end = self.end();
        if was_progress {
            self.global().as_window().Document().animations().stop_watching(self);
        }
        self.set_the_timeline(value);
        if was_progress || self.is_progress() {
            let time = time.map(|t| if end > 0. && end.is_finite() { t / end * self.end() } else { 0. });
            self.start.set(None);
            self.hold.set(time);
            if matches!(state, AnimationPlayState::Running | AnimationPlayState::Finished) {
                if self.is_progress() {
                    if !self.Pending() {
                        self.ready.take();
                    }
                    self.pending_play.set(Some(true));
                    self.hold.set(None);
                } else if let (Some(now), Some(time)) = (self.now(), time) {
                    self.resume_at(now, time);
                }
            }
            self.schedule();
            return;
        }
        // A resolved start time follows the new timeline, even if the previous
        // timeline had reached the effect boundary. Paused seeks keep their hold.
        if self.start.get().is_some() && *self.rate.get() != 0. {
            self.hold.set(None);
        }
        self.schedule();
    }

    fn GetRangeStart(&self, mut cx: SafeJSContext, result: MutableHandleValue) -> Fallible<()> {
        self.get_range(&mut cx, true, result)
    }

    fn SetRangeStart(&self, mut cx: SafeJSContext, value: HandleValue) -> ErrorResult {
        self.set_range(&mut cx, true, value)
    }

    fn GetRangeEnd(&self, mut cx: SafeJSContext, result: MutableHandleValue) -> Fallible<()> {
        self.get_range(&mut cx, false, result)
    }

    fn SetRangeEnd(&self, mut cx: SafeJSContext, value: HandleValue) -> ErrorResult {
        self.set_range(&mut cx, false, value)
    }

    fn GetStartTime(&self, cx: &mut JSContext) -> Option<CSSNumberish> {
        self.typed_time(cx, self.start.get()?)
    }

    fn SetStartTime(&self, cx: &mut JSContext, value: Option<CSSNumberish>) -> ErrorResult {
        let value = value.map(|v| self.read_time(cx, v)).transpose()?;
        self.snapshot_progress();
        let previous = self.local_time();
        self.apply_pending_rate();
        self.auto_aligned.set(false);
        self.start.set(value.map(|t| *t));
        self.hold.set(if value.is_none() || *self.rate.get() == 0. {
            previous
        } else {
            None
        });
        self.complete_ready(cx);
        if self.PlayState() == AnimationPlayState::Finished {
            self.hold.set(self.local_time());
        }
        self.schedule();
        Ok(())
    }

    fn GetCurrentTime(&self, cx: &mut JSContext) -> Option<CSSNumberish> {
        self.typed_time(cx, self.local_time()?)
    }

    fn GetOverallProgress(&self) -> Option<Finite<f64>> {
        let time = self.local_time()?;
        self.associated_effect.get()?;
        let end = self.end();
        Finite::new(if time < 0. || end.is_infinite() {
            0.
        } else if time >= end {
            1.
        } else {
            time / end
        })
    }

    fn SetCurrentTime(&self, cx: &mut JSContext, value: Option<CSSNumberish>) -> ErrorResult {
        let Some(time) = value.map(|v| self.read_time(cx, v)).transpose()? else {
            return if self.local_time().is_some() {
                Err(Error::Type(c"Cannot clear a resolved time".to_owned()))
            } else {
                Ok(())
            };
        };
        if let Some(now) = self
            .now()
            .filter(|_| self.start.get().is_some() && self.pending_play.get() != Some(false))
        {
            self.resume_at(now, *time);
            if self.PlayState() == AnimationPlayState::Finished {
                self.hold.set(Some(*time));
            }
        } else {
            self.hold.set(Some(*time));
            self.start.set(None);
        }
        if self.pending_play.get() == Some(false) {
            self.apply_pending_rate();
            self.complete_ready(cx);
        }
        self.schedule();
        Ok(())
    }

    fn PlaybackRate(&self) -> Finite<f64> {
        self.rate.get()
    }

    fn SetPlaybackRate(&self, rate: Finite<f64>) {
        let current = self.local_time();
        self.pending_rate.set(None);
        let previous = self.rate.replace(rate);
        if let Some(start) = self.start.get() {
            if self.is_progress() {
                if (*previous < 0.) != (*rate < 0.) {
                    let (a, b) = self.attachment_bounds();
                    self.start.set(Some(a + b - start));
                }
                self.hold.set(None);
            } else if let (Some(now), Some(time)) = (self.now(), current) {
                if *rate == 0. {
                    // A synchronous seek at zero rate preserves the resolved start time.
                    self.hold.set(Some(time));
                } else {
                    self.resume_at(now, time);
                }
            }
            self.schedule();
        } else {
            self.publish(current);
        }
    }

    fn UpdatePlaybackRate(&self, rate: Finite<f64>) {
        if self.Pending() {
            self.pending_rate.set(Some(rate));
            self.publish(self.local_time());
        } else if self.PlayState() == AnimationPlayState::Running && self.local_time().is_some() {
            self.pending_rate.set(Some(rate));
            self.ready.take();
            self.pending_play.set(Some(true));
            self.schedule();
        } else if self.is_progress() && self.PlayState() == AnimationPlayState::Finished {
            let current = self.local_time();
            self.rate.set(rate);
            if let (Some(now), Some(time)) = (self.now(), current) {
                self.resume_at(now, time);
            }
            self.schedule();
        } else {
            self.SetPlaybackRate(rate);
        }
    }

    fn PlayState(&self) -> AnimationPlayState {
        if self.pending_play.get() == Some(false) {
            return AnimationPlayState::Paused;
        }
        if self.start.get().is_none() && !self.Pending() {
            return if self.hold.get().is_some() {
                AnimationPlayState::Paused
            } else {
                AnimationPlayState::Idle
            };
        }
        let rate = self.effective_rate();
        if self
            .local_time()
            .is_some_and(|t| (rate > 0. && t >= self.end()) || (rate < 0. && t <= 0.))
        {
            AnimationPlayState::Finished
        } else {
            AnimationPlayState::Running
        }
    }

    fn Pending(&self) -> bool {
        self.pending_play.get().is_some()
    }

    fn Ready(&self, cx: &mut JSContext) -> Rc<Promise> {
        let promise = self
            .ready
            .borrow_mut()
            .get_or_insert_with(|| Promise::new(cx, &self.global()))
            .clone();
        if !self.Pending() && promise.is_pending() {
            promise.resolve_native(cx, self);
        }
        promise
    }

    fn Finished(&self, cx: &mut JSContext) -> Rc<Promise> {
        let promise = self
            .finished
            .borrow_mut()
            .get_or_insert_with(|| Promise::new(cx, &self.global()))
            .clone();
        // A seek can cross the boundary and return before finish notification.
        if self.finish_notified.get() && promise.is_pending() {
            promise.resolve_native(cx, self);
        }
        promise
    }

    event_handler!(finish, GetOnfinish, SetOnfinish);
    event_handler!(cancel, GetOncancel, SetOncancel);
    event_handler!(remove, GetOnremove, SetOnremove);

    fn ReplaceState(&self) -> AnimationReplaceState {
        self.replace_state.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-commitstyles>
    fn CommitStyles(&self, cx: &mut JSContext) -> ErrorResult {
        use crate::dom::bindings::codegen::Bindings::KeyframeEffectBinding::KeyframeEffectMethods;
        use crate::dom::bindings::root::{Dom, ToLayout};
        use crate::dom::node::{Node, NodeTraits};
        use crate::dom::types::{HTMLElement, KeyframeEffect, SVGElement};
        use crate::layout_dom::ServoDangerousStyleElement;

        let Some(effect) = self.associated_effect.get() else { return Ok(()) };
        let Some(frames) = effect.downcast::<KeyframeEffect>() else { return Ok(()) };
        let Some(target) = frames.GetTarget() else { return Ok(()) };
        if frames.pseudo().is_some() || !(target.is::<HTMLElement>() || target.is::<SVGElement>()) {
            return Err(Error::NoModificationAllowed(None));
        }
        let node = target.upcast::<Node>();
        if !node.is_connected_with_browsing_context() || !target.has_css_layout_box() {
            return Err(Error::InvalidState(None));
        }
        let Some(sample) = self.local_time()
            .and_then(|t| effect.commit_progress(t, self.effective_rate() < 0.))
            .and_then(|p| frames.sample(self.order, p)) else { return Ok(()) };
        let document = node.owner_doc();
        let mut declarations = Vec::new();
        let traced = Dom::from_ref(&*target);
        // Resolve percentage translations before borrowing layout for sampling.
        let reference = sample.frames.properties.contains(style::properties::LonghandId::Transform).then(|| {
            let size = target.owner_window().offset_size_query(node);
            let zero = style::values::computed::Length::new(0.0);
            euclid::default::Rect::new(euclid::point2(zero, zero), euclid::size2(size.width.into(), size.height.into()))
        });
        target.owner_window().layout().with_animation_context(
            node.to_trusted_node_address(),
            document.animations().sets.clone(),
            document.current_animation_timeline_value(),
            &mut |context| {
                // SAFETY: target is rooted throughout the synchronous layout query.
                #[expect(unsafe_code)]
                let element: crate::dom::bindings::root::LayoutDom<'_, crate::dom::types::Element> = unsafe { traced.to_layout() };
                declarations = ServoDangerousStyleElement::from(element).commit_declarations(context, &sample, reference.as_ref());
            },
        );
        target.commit_declarations(cx, declarations);
        Ok(())
    }

    fn Persist(&self) {
        if self.replace_state.replace(AnimationReplaceState::Persisted) == AnimationReplaceState::Removed {
            self.publish(self.local_time());
        }
    }

    fn Cancel(&self, cx: &mut JSContext) {
        if self.PlayState() == AnimationPlayState::Idle {
            return;
        }
        if self.is_progress() {
            self.global().as_window().Document().animations().stop_watching(self);
        }
        self.start.set(None);
        self.hold.set(None);
        self.apply_pending_rate();
        let pending_ready = if self.pending_play.take().is_some() {
            self.ready.take()
        } else {
            None
        };
        self.pending_frame_time.set(None);
        self.finish_notified.set(false);
        self.unpublish();
        self.queue_playback_event("cancel".into());
        for promise in [pending_ready, self.finished.take()]
            .into_iter()
            .flatten()
        {
            if promise.is_pending() {
                promise.reject_error(cx, Error::Abort(None));
                promise.set_promise_is_handled(cx);
            }
        }
    }

    fn Finish(&self, cx: &mut JSContext) -> ErrorResult {
        let end = self.boundary();
        if self.effective_rate() == 0. || !end.is_finite() {
            return Err(Error::InvalidState(None));
        }
        self.snapshot_progress();
        self.apply_pending_rate();
        self.start
            .set(self.now().map(|now| now - end / *self.rate.get()));
        self.hold.set(Some(end));
        // A pending play still needs a resolved timeline to establish its start.
        // Its finished promise, unlike ready, can settle from the hold time.
        if self.is_progress() && self.start.get().is_none() && self.pending_play.get() == Some(true) {
            self.publish(Some(end));
            self.notify_finish(cx);
            return Ok(());
        }
        self.complete_ready(cx);
        self.tick(cx);
        if self.watches_progress() {
            self.schedule();
        }
        Ok(())
    }

    fn Reverse(&self) -> ErrorResult {
        self.snapshot_progress();
        if self.now().is_none() {
            return Err(Error::InvalidState(None));
        }
        let rate = self.effective_rate();
        let reversed = if rate == 0. { rate } else { -rate };
        let previous = self.pending_rate.replace(Some(Finite::wrap(reversed)));
        if let Err(error) = self.Play() {
            self.pending_rate.set(previous);
            return Err(error);
        }
        Ok(())
    }

    fn Play(&self) -> ErrorResult {
        if self.is_progress() {
            // Explicit play realigns to the range. A subsequent pending seek
            // can still provide a hold time before the first active sample.
            self.start.set(None);
            self.hold.set(None);
            if !self.Pending() {
                self.ready.take();
            }
            self.pending_play.set(Some(true));
            self.schedule();
            return Ok(());
        }
        let rate = self.effective_rate();
        let current = self.local_time();
        let time = match current {
            Some(t)
                if rate == 0.
                    || (rate < 0. && t > 0. && t <= self.end())
                    || (rate > 0. && t >= 0. && t < self.end()) =>
            {
                t
            },
            _ if rate < 0. && !self.end().is_finite() => return Err(Error::InvalidState(None)),
            _ if rate < 0. => self.end(),
            _ => 0.,
        };
        if current != Some(time) || self.start.get().is_none() {
            self.hold.set(Some(time));
            self.start.set(None);
        } else if self.pending_rate.get().is_none() && !self.Pending() {
            return Ok(());
        }
        if !self.Pending() {
            self.ready.take();
        }
        if self.finish_notified.replace(false) {
            self.finished.take();
        }
        // Frame callbacks run after playback has ticked. Anchor a new start to
        // their frame, but leave it pending until the next playback sample.
        if self.start.get().is_none() && self.pending_play.get() != Some(true) {
            let document = self.global().as_window().Document();
            if document.running_animation_callbacks() {
                self.pending_frame_time.set(self.now());
            }
        }
        self.pending_play.set(Some(true));
        self.schedule();
        Ok(())
    }

    fn Pause(&self) -> ErrorResult {
        if self.PlayState() == AnimationPlayState::Paused {
            return Ok(());
        }
        if !self.is_progress() && self.local_time().is_none() {
            let time = if self.effective_rate() < 0. {
                self.end()
            } else {
                0.
            };
            if !time.is_finite() {
                return Err(Error::InvalidState(None));
            }
            self.hold.set(Some(time));
        }
        if !self.Pending() {
            self.ready.take();
        }
        self.pending_frame_time.set(None);
        self.pending_play.set(Some(false));
        self.schedule();
        Ok(())
    }
}
