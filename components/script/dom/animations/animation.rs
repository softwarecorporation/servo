/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::DocumentBinding::DocumentMethods;
use script_bindings::codegen::GenericBindings::WindowBinding::WindowMethods;
use script_bindings::inheritance::Castable;
use script_bindings::reflector::reflect_dom_object_with_proto_and_cx;
use script_bindings::root::DomRoot;
use std::cell::Cell;
use std::rc::Rc;

use crate::dom::animationeffect::AnimationEffect;
use crate::dom::bindings::codegen::Bindings::AnimationBinding::{
    AnimationMethods, AnimationPlayState, AnimationReplaceState,
};
use crate::dom::bindings::codegen::UnionTypes::DoubleOrCSSNumericValue as CSSNumberish;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::MutNullableDom;
use crate::dom::bindings::str::DOMString;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::Promise;
use crate::dom::types::AnimationTimeline;
use crate::dom::window::Window;

/// <https://drafts.csswg.org/web-animations-1/#animation>
#[dom_struct]
pub(crate) struct Animation {
    event_target: EventTarget,
    id: DomRefCell<DOMString>,

    /// <https://drafts.csswg.org/web-animations-1/#timeline>
    timeline: MutNullableDom<AnimationTimeline>,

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
        self.pending_frame_time.set(None);
        self.timeline.set(timeline);
    }

    fn now(&self) -> Option<f64> {
        self.timeline
            .get()
            .map(|t| t.current_time_in_milliseconds())
    }

    fn milliseconds(value: CSSNumberish) -> Fallible<Finite<f64>> {
        match value {
            CSSNumberish::Double(time) => Ok(time),
            CSSNumberish::CSSNumericValue(value) => value.milliseconds(),
        }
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
            .map_or(0., |effect| effect.end_time())
    }

    pub(crate) fn remove_replaced(&self) {
        self.replace_state.set(AnimationReplaceState::Removed);
        self.queue_playback_event("remove".into());
    }

    pub(super) fn publish(&self, time: Option<f64>) {
        let time = time.filter(|_| self.ReplaceState() != AnimationReplaceState::Removed);
        if let Some(effect) = self.associated_effect.get() {
            if let Some(frames) = effect.downcast::<crate::dom::types::KeyframeEffect>() {
                let rate = self.effective_rate();
                let progress = time.and_then(|t| effect.progress(t, rate < 0.));
                let current = time.is_some_and(|t| (rate > 0. && t < effect.end_time()) || (rate < 0. && t > 0.));
                use crate::dom::bindings::codegen::Bindings::KeyframeEffectBinding::KeyframeEffectMethods;
                if let Some(target) = frames.GetTarget() {
                    target.set_animation_relevance(self, current || progress.is_some());
                    if progress.is_some() && self.PlayState() == AnimationPlayState::Finished {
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
        if self.timeline.get().is_none()
            || (!self.Pending() && (state != AnimationPlayState::Running || *self.rate.get() == 0.))
        {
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
        if let Some(play) = self.pending_play.get() {
            let Some(now) = self.now() else { return false };
            let current = self.local_time().unwrap_or_default();
            let changing_rate = self.pending_rate.get().is_some();
            self.apply_pending_rate();
            if play {
                if changing_rate || self.start.get().is_none() {
                    // Preserve an explicit seek past the boundary, but let the
                    // normal finish step clamp a boundary crossed since rAF.
                    let already_finished = self.PlayState() == AnimationPlayState::Finished;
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
        }
        self.publish(self.local_time());
        *self.rate.get() != 0.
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
            self.publish(None);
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
        self.set_the_timeline(value);
        // A resolved start time follows the new timeline, even if the previous
        // timeline had reached the effect boundary. Paused seeks keep their hold.
        if self.start.get().is_some() && *self.rate.get() != 0. {
            self.hold.set(None);
        }
        self.schedule();
    }

    fn GetStartTime(&self) -> Option<CSSNumberish> {
        self.start.get().and_then(Finite::new).map(CSSNumberish::Double)
    }

    fn SetStartTime(&self, cx: &mut JSContext, value: Option<CSSNumberish>) -> ErrorResult {
        let value = value.map(Self::milliseconds).transpose()?;
        let previous = self.local_time();
        self.apply_pending_rate();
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

    fn GetCurrentTime(&self) -> Option<CSSNumberish> {
        self.local_time().and_then(Finite::new).map(CSSNumberish::Double)
    }

    fn GetOverallProgress(&self) -> Option<Finite<f64>> {
        let time = self.local_time()?;
        let end = self.associated_effect.get()?.end_time();
        Finite::new(if time < 0. || end.is_infinite() {
            0.
        } else if time >= end {
            1.
        } else {
            time / end
        })
    }

    fn SetCurrentTime(&self, cx: &mut JSContext, value: Option<CSSNumberish>) -> ErrorResult {
        let Some(time) = value.map(Self::milliseconds).transpose()? else {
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
        self.rate.set(rate);
        if self.start.get().is_some() {
            if let (Some(now), Some(time)) = (self.now(), current) {
                self.resume_at(now, time);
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
        self.start.set(None);
        self.hold.set(None);
        self.apply_pending_rate();
        self.pending_play.set(None);
        self.pending_frame_time.set(None);
        self.finish_notified.set(false);
        self.publish(None);
        self.queue_playback_event("cancel".into());
        for promise in [self.ready.take(), self.finished.take()]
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
        self.apply_pending_rate();
        self.start
            .set(self.now().map(|now| now - end / *self.rate.get()));
        self.hold.set(Some(end));
        self.complete_ready(cx);
        self.tick(cx);
        Ok(())
    }

    fn Reverse(&self) -> ErrorResult {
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
        if self.local_time().is_none() {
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
