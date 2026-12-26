/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::sync::Arc;

use cssparser::ToCss;
use dom_struct::dom_struct;
use js::context::JSContext;
use js::gc::RootedVec;
use js::jsapi::{Heap, JSObject};
use js::jsval::{DoubleValue, NullValue, ObjectValue};
use js::rust::HandleObject;
use js::v8_glue::{js_new_object, set_property, string_to_jsval};
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericUnionTypes::{
    UnrestrictedDoubleOrKeyframeEffectOptions, UnrestrictedDoubleOrString,
};
use script_bindings::reflector::{DomObject, reflect_dom_object_with_proto_and_cx};
use script_bindings::root::{Dom, DomRoot};
use style_traits::ToCss as _;

use super::sample::Keyframes;
use super::viewtimeline::CoverRange;
use crate::dom::animationeffect::AnimationEffect;
use crate::dom::bindings::codegen::Bindings::AnimationEffectBinding::EffectTiming;
use crate::dom::bindings::codegen::Bindings::KeyframeEffectBinding::{
    CompositeOperation, IterationCompositeOperation, KeyframeEffectMethods,
};
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::root::MutNullableDom;
use crate::dom::bindings::str::DOMString;
use crate::dom::element::Element;
use crate::dom::window::{ParsedPseudo, Window, parse_pseudo};

#[path = "keyframe_input.rs"]
pub(crate) mod keyframe_input;

/// <https://drafts.csswg.org/web-animations-1/#keyframeeffect>
#[dom_struct]
pub(crate) struct KeyframeEffect {
    animationeffect: AnimationEffect,

    /// The window that this keyframe was constructed in
    window: Dom<Window>,

    /// <https://drafts.csswg.org/web-animations-1/#effect-target-target-element>
    target_element: MutNullableDom<Element>,

    /// <https://drafts.csswg.org/web-animations-1/#effect-target-target-pseudo-selector>
    #[no_trace]
    pseudo_element: Cell<Option<ParsedPseudo>>,
    composite: Cell<CompositeOperation>,
    iteration_composite: Cell<IterationCompositeOperation>,

    #[no_trace]
    #[ignore_malloc_size_of = "Shared with sampled effects"]
    keyframes: DomRefCell<Arc<Keyframes>>,
    #[no_trace]
    #[ignore_malloc_size_of = "Shared with sampled effects"]
    resolved: DomRefCell<Option<(CoverRange, Arc<Keyframes>)>>,
}

impl KeyframeEffect {
    pub(crate) fn frames(&self) -> Arc<Keyframes> {
        self.keyframes.borrow().clone()
    }

    pub(super) fn needs_scroll_range(&self) -> bool {
        self.keyframes.borrow().unreachable.iter().any(|frame| {
            frame.name == style::values::specified::animation::TimelineRangeName::Scroll
        })
    }

    fn sampling_frames(&self) -> Arc<Keyframes> {
        let frames = self.frames();
        if frames.unreachable.is_empty() {
            return frames;
        }
        let Some(cover) = self.animationeffect.animation().get().and_then(|a| a.view_snapshot()) else {
            return frames;
        };
        if let Some((geometry, resolved)) = self.resolved.borrow().as_ref() && *geometry == cover {
            return resolved.clone();
        }
        // Restore source order before the stable sort so ties retain their
        // cascade order. Never reorder the specified frames for getKeyframes.
        let mut named = frames.unreachable.iter().peekable();
        let mut ordinary = frames.entries.iter();
        let count = frames.entries.len() + frames.unreachable.len();
        let mut entries = Vec::with_capacity(count);
        for index in 0..count {
            if let Some(range) = named.next_if(|r| r.index == index) {
                if let Some(offset) = cover.computed_offset(range.name, *range.percent) {
                    let mut frame = range.frame.clone();
                    frame.computed_offset = offset;
                    entries.push(frame);
                }
            } else if let Some(frame) = ordinary.next() {
                entries.push(frame.clone());
            }
        }
        entries.sort_by(|a, b| a.computed_offset.partial_cmp(&b.computed_offset).unwrap());
        let resolved = Arc::new(Keyframes::new(entries, Vec::new()));
        *self.resolved.borrow_mut() = Some((cover, resolved.clone()));
        resolved
    }

    pub(crate) fn pseudo(&self) -> Option<ParsedPseudo> {
        self.pseudo_element.get()
    }

    pub(crate) fn publish(&self, order: u64, progress: Option<(f64, f64)>) {
        if let Some(target) = self.target_element.get() {
            target.publish_sample(order, progress.and_then(|p| self.sample(order, p)));
        }
    }

    pub(super) fn sample(&self, order: u64, (iteration, progress): (f64, f64)) -> Option<super::sample::SampledEffect> {
        // An unsupported pseudo must never fall back to styling its host.
        let pseudo = match self.pseudo() {
            None => None,
            Some(ParsedPseudo::Style(p)) if p.is_before_or_after() => Some(p),
            Some(_) => return None,
        };
        let frames = self.sampling_frames();
        if frames.properties.is_empty() && frames.custom.is_empty() {
            return None;
        }
        Some(super::sample::SampledEffect {
            order,
            pseudo,
            progress,
            accumulate: match self.iteration_composite.get() {
                IterationCompositeOperation::Replace => 0,
                IterationCompositeOperation::Accumulate => iteration as u64,
            },
            replace: self.composite.get() == CompositeOperation::Replace,
            frames,
        })
    }

    pub(crate) fn new_inherited(window: &Window) -> Self {
        Self {
            window: Dom::from_ref(window),
            animationeffect: AnimationEffect::new_inherited(),
            target_element: Default::default(),
            pseudo_element: Cell::new(None),
            composite: Cell::new(CompositeOperation::Replace),
            iteration_composite: Cell::new(IterationCompositeOperation::Replace),
            keyframes: Default::default(),
            resolved: Default::default(),
        }
    }

    fn new_with_proto_and_cx(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
    ) -> DomRoot<Self> {
        reflect_dom_object_with_proto_and_cx(
            Box::new(Self::new_inherited(window)),
            window,
            proto,
            cx,
        )
    }

    fn retarget(&self, update: impl FnOnce()) {
        let owner = self.animationeffect.animation().get();
        if let Some(animation) = &owner {
            animation.unpublish();
        }
        update();
        if let Some(animation) = owner {
            animation.publish(animation.local_time());
        }
    }
}

impl KeyframeEffectMethods<crate::DomTypeHolder> for KeyframeEffect {
    fn GetTarget(&self) -> Option<DomRoot<Element>> {
        self.target_element.get()
    }

    fn SetTarget(&self, target: Option<&Element>) {
        if self.target_element.get().as_deref() != target {
            self.retarget(|| self.target_element.set(target));
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-pseudoelement>
    fn GetPseudoElement(&self) -> Option<DOMString> {
        self.pseudo().map(|p| match p {
            ParsedPseudo::Style(p) => p.to_css_string().into(),
            ParsedPseudo::FirstLine => "::first-line".into(),
        })
    }

    fn SetPseudoElement(&self, value: Option<DOMString>) -> ErrorResult {
        let pseudo = value
            .map(|s| {
                parse_pseudo(&s.str(), self.window.get_url()).ok_or(Error::Syntax(None))
            })
            .transpose()?;
        if self.pseudo_element.get() != pseudo {
            self.retarget(|| self.pseudo_element.set(pseudo));
        }
        Ok(())
    }

    fn IterationComposite(&self) -> IterationCompositeOperation {
        self.iteration_composite.get()
    }

    fn SetIterationComposite(&self, value: IterationCompositeOperation) {
        if self.iteration_composite.replace(value) != value
            && let Some(owner) = self.animationeffect.animation().get()
        {
            owner.publish(owner.local_time());
        }
    }

    fn Composite(&self) -> CompositeOperation {
        self.composite.get()
    }

    fn SetComposite(&self, value: CompositeOperation) {
        if self.composite.replace(value) != value
            && let Some(owner) = self.animationeffect.animation().get()
        {
            owner.publish(owner.local_time());
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-keyframeeffect>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        target: Option<&Element>,
        keyframes: *mut JSObject,
        options: UnrestrictedDoubleOrKeyframeEffectOptions,
    ) -> Fallible<DomRoot<KeyframeEffect>> {
        // Step 1. Create a new KeyframeEffect object, effect.
        let effect = KeyframeEffect::new_with_proto_and_cx(cx, window, proto);

        // Step 2. Set the target element of effect to target.
        effect.target_element.set(target);

        // Steps 3–5. Validate the pseudo-selector before the specified timing.
        let timing = match options {
            UnrestrictedDoubleOrKeyframeEffectOptions::UnrestrictedDouble(duration) => {
                EffectTiming {
                    duration: UnrestrictedDoubleOrString::UnrestrictedDouble(duration),
                    ..EffectTiming::default()
                }
            },
            UnrestrictedDoubleOrKeyframeEffectOptions::KeyframeEffectOptions(options) => {
                effect.SetPseudoElement(options.pseudoElement)?;
                effect.composite.set(options.composite);
                effect.iteration_composite.set(options.iterationComposite);
                options.parent
            },
        };
        effect.animationeffect.set_timing(window, timing)?;

        // Step 7. Initialize the set of keyframes by performing the procedure defined for setKeyframes()
        // passing keyframes as the input.
        effect.SetKeyframes(cx, keyframes)?;

        Ok(effect)
    }

    fn Constructor_(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        source: &KeyframeEffect,
    ) -> Fallible<DomRoot<KeyframeEffect>> {
        let effect = Self::new_with_proto_and_cx(cx, window, proto);
        effect.target_element.set(source.target_element.get().as_deref());
        effect.pseudo_element.set(source.pseudo_element.get());
        effect.composite.set(source.composite.get());
        effect.iteration_composite.set(source.iteration_composite.get());
        effect.animationeffect.copy_timing_from(&source.animationeffect);
        // setKeyframes replaces the immutable list, so copies can share it until then.
        *effect.keyframes.borrow_mut() = source.keyframes.borrow().clone();
        Ok(effect)
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-getkeyframes>
    fn GetKeyframes(
        &self,
        mut cx: crate::script_runtime::JSContext,
        result: &mut RootedVec<'_, Box<Heap<*mut JSObject>>>,
    ) -> ErrorResult {
        use keyframe_input::Composite;
        use crate::dom::bindings::codegen::Bindings::CSSBinding::CSSMethods;
        use crate::dom::css::css::CSS;

        let frames = self.frames();
        // Resolve all named offsets against one live layout snapshot. The
        // specified values and the spacing of ordinary frames stay untouched.
        let geometry = if frames.unreachable.is_empty() {
            None
        } else {
            let needs_scroll = self.needs_scroll_range();
            self.animationeffect.animation().get().and_then(|a| a.keyframe_range(needs_scroll))
        };
        let mut named = frames.unreachable.iter().peekable();
        let mut next = 0;
        for index in 0..frames.entries.len() + frames.unreachable.len() {
            let object = js_new_object();
            result.push(Heap::boxed(object));
            let define = |name: &str, value| {
                set_property(object, name, value)
                    .then_some(())
                    .ok_or(Error::JSFailed)
            };
            let frame = if let Some(range) = named.next_if(|r| r.index == index) {
                let percent = CSS::Percent(&mut cx, &self.window, range.percent);
                let offset = js_new_object();
                define("offset", ObjectValue(offset))?;
                if !set_property(offset, "rangeName", string_to_jsval(&range.name.to_css_string())) ||
                    !set_property(offset, "offset", ObjectValue(percent.reflector().get_jsobject().get()))
                {
                    return Err(Error::JSFailed);
                }
                let computed = geometry.as_ref().and_then(|cover| {
                    cover.computed_offset(range.name, *range.percent)
                });
                define("computedOffset", computed.map_or_else(NullValue, DoubleValue))?;
                &range.frame
            } else {
                let frame = &frames.entries[next];
                next += 1;
                define("offset", frame.offset.map_or_else(NullValue, DoubleValue))?;
                define("computedOffset", DoubleValue(frame.computed_offset))?;
                frame
            };
            define("easing", string_to_jsval(&frame.easing.to_css_string()))?;
            let composite = match frame.composite {
                Composite::Auto => "auto",
                Composite::Replace => "replace",
                Composite::Add => "add",
                Composite::Accumulate => "accumulate",
            };
            define("composite", string_to_jsval(composite))?;
            for (name, css) in &frame.properties {
                define(name, string_to_jsval(css))?;
            }
        }
        Ok(())
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-setkeyframes>
    fn SetKeyframes(&self, cx: &mut JSContext, keyframes: *mut JSObject) -> ErrorResult {
        // Getters can re-enter setKeyframes. Borrow only after all conversions succeed.
        let frames = keyframe_input::process(cx, &self.window, keyframes)?;
        *self.keyframes.borrow_mut() = Arc::new(frames);
        self.resolved.borrow_mut().take();
        if let Some(animation) = self.animationeffect.animation().get() {
            animation.schedule();
        }
        Ok(())
    }
}
