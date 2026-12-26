/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use cssparser::{Parser, ParserInput};
use dom_struct::dom_struct;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericUnionTypes::UnrestrictedDoubleOrString;
use script_bindings::num::Finite;
use script_bindings::reflector::Reflector;
use style::parser::Parse;
use style::stylesheets::{CssRuleType, UrlExtraData};
use style::values::computed::TimingFunction as ComputedEasing;
use style::values::generics::easing::{BeforeFlag, TimingKeyword};
use style::values::specified::easing::TimingFunction;
use style_traits::{ParsingMode, ToCss};

use crate::css::parser_context_for_document;
use crate::dom::animation::Animation;
use crate::dom::bindings::codegen::Bindings::AnimationEffectBinding::{
    AnimationEffectMethods, ComputedEffectTiming, EffectTiming, FillMode, OptionalEffectTiming,
    PlaybackDirection,
};
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::MutNullableDom;
use crate::dom::bindings::str::DOMString;
use crate::dom::node::NodeTraits;
use crate::dom::window::Window;

#[derive(Clone, JSTraceable, MallocSizeOf)]
struct Timing {
    delay: Finite<f64>,
    end_delay: Finite<f64>,
    fill: FillMode,
    iteration_start: Finite<f64>,
    iterations: f64,
    /// None represents the specified duration "auto", not a computed duration of zero.
    duration: Option<f64>,
    /// Exact active span when the iterations fill a finite timeline range.
    active_span: Option<f64>,
    direction: PlaybackDirection,
    #[no_trace]
    #[ignore_malloc_size_of = "Stylo timing function"]
    easing: ComputedEasing,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            delay: Default::default(),
            end_delay: Default::default(),
            fill: FillMode::Auto,
            iteration_start: Default::default(),
            iterations: 1.0,
            duration: None,
            active_span: None,
            direction: PlaybackDirection::Normal,
            easing: ComputedEasing::Keyword(TimingKeyword::Linear),
        }
    }
}

impl Timing {
    fn from_dictionary(input: EffectTiming, window: &Window) -> Fallible<Self> {
        // Restricted doubles and enums have already passed WebIDL conversion.
        if *input.iterationStart < 0.0 {
            return Err(Error::Type(
                c"iterationStart must be non-negative".to_owned(),
            ));
        }
        if input.iterations.is_nan() || input.iterations < 0.0 {
            return Err(Error::Type(
                c"iterations must be non-negative and not NaN".to_owned(),
            ));
        }
        let duration = match input.duration {
            UnrestrictedDoubleOrString::String(value) if value == "auto" => None,
            UnrestrictedDoubleOrString::UnrestrictedDouble(value)
                if !value.is_nan() && value >= 0.0 =>
            {
                Some(value)
            },
            _ => {
                return Err(Error::Type(
                    c"duration must be auto or a non-negative number".to_owned(),
                ));
            },
        };

        let document = window.Document();
        let url_data = UrlExtraData(document.owner_global().api_base_url().get_arc());
        let context = parser_context_for_document(
            &document,
            CssRuleType::Style,
            ParsingMode::DEFAULT,
            &url_data,
        );
        let text = input.easing.str();
        let mut parser_input = ParserInput::new(&text);
        let easing = Parser::new(&mut parser_input)
            .parse_entirely(|parser| TimingFunction::parse(&context, parser))
            .map_err(|_| Error::Type(c"Invalid easing function".to_owned()))?;
        // Resolve context-free CSS math before serializing the specified easing.
        let easing = easing.to_computed_value_without_context();

        Ok(Self {
            delay: input.delay,
            end_delay: input.endDelay,
            fill: input.fill,
            iteration_start: input.iterationStart,
            iterations: input.iterations,
            duration,
            active_span: None,
            direction: input.direction,
            easing,
        })
    }

    fn to_dictionary(&self) -> EffectTiming {
        EffectTiming {
            delay: self.delay,
            endDelay: self.end_delay,
            fill: self.fill,
            iterationStart: self.iteration_start,
            iterations: self.iterations,
            duration: match self.duration {
                Some(value) => UnrestrictedDoubleOrString::UnrestrictedDouble(value),
                None => UnrestrictedDoubleOrString::String(DOMString::from("auto")),
            },
            direction: self.direction,
            easing: self.easing.to_css_string().into(),
        }
    }

    fn active_duration(&self) -> f64 {
        let duration = self.duration.unwrap_or_default();
        if self.iterations == 0. || duration == 0. {
            0.
        } else {
            self.active_span.unwrap_or(self.iterations * duration)
        }
    }

    fn end_time(&self) -> f64 {
        (*self.delay + self.active_duration() + *self.end_delay).max(0.)
    }

    // Keep specified timing intact for getTiming() and timeline switches.
    // On a finite timeline, local time and all sampling boundaries use percent.
    fn for_timeline(&self, span: Option<f64>) -> std::borrow::Cow<'_, Self> {
        let Some(span) = span else {
            return std::borrow::Cow::Borrowed(self);
        };
        let mut timing = self.clone();
        let end = self.end_time();
        if let Some(duration) = self.duration.filter(|_| end > 0. && end.is_finite()) {
            timing.delay = Finite::new(*self.delay / end * span).unwrap_or_default();
            timing.end_delay = Finite::new(*self.end_delay / end * span).unwrap_or_default();
            timing.duration = Some(duration / end * span);
        } else {
            timing.delay = Finite::wrap(0.);
            timing.end_delay = Finite::wrap(0.);
            // Infinite duration makes finite delays negligible. Like auto, it
            // divides the range across iterations; a collapsed interval stays zero.
            timing.duration = Some(if (self.duration.is_none() || end.is_infinite()) && self.iterations > 0. {
                span / self.iterations
            } else {
                0.
            });
        }
        timing.active_span = (*timing.delay == 0. && *timing.end_delay == 0.).then_some(span);
        std::borrow::Cow::Owned(timing)
    }

    fn sample(&self, time: f64, backwards: bool, owner: Option<&Animation>) -> Option<(f64, f64)> {
        let duration = self.duration.unwrap_or_default();
        let active = self.active_duration();
        let end = self.end_time();
        let start = self.delay.clamp(0., end);
        let finish = (*self.delay + active).clamp(0., end);
        // A local endpoint reached inside the scroll range is still exclusive.
        let before = time < start || (time == start && backwards &&
            !(*self.delay <= 0. && owner.is_some_and(|a| a.aligned_boundary(true))));
        let after = time > finish || (time == finish && !backwards &&
            !(*self.end_delay <= 0. && owner.is_some_and(|a| a.aligned_boundary(false))));
        if (before && !matches!(self.fill, FillMode::Backwards | FillMode::Both))
            || (after && !matches!(self.fill, FillMode::Forwards | FillMode::Both))
        {
            return None;
        }
        let elapsed = (time - *self.delay).clamp(0., active);
        let overall = *self.iteration_start
            + if duration == 0. {
                if before { 0. } else { self.iterations }
            } else if elapsed == active {
                // Dividing by the rounded iteration duration can start a spurious next iteration.
                self.iterations
            } else {
                elapsed / duration
            };
        let mut fraction = if overall.is_infinite() {
            self.iteration_start.fract()
        } else {
            overall.fract()
        };
        if !before && fraction == 0. && elapsed == active && self.iterations != 0. {
            fraction = 1.;
        }
        let iteration = if after && self.iterations.is_infinite() {
            f64::INFINITY
        } else if fraction == 1. {
            overall.floor() - 1.
        } else {
            overall.floor()
        };
        let odd = iteration % 2. == 1.;
        let reverse = match self.direction {
            PlaybackDirection::Normal => false,
            PlaybackDirection::Reverse => true,
            PlaybackDirection::Alternate => odd,
            PlaybackDirection::Alternate_reverse => !odd,
        };
        let directed = if reverse { 1. - fraction } else { fraction };
        let flag = if (before && !reverse) || (after && reverse) {
            BeforeFlag::Set
        } else {
            BeforeFlag::Unset
        };
        Some((
            iteration,
            self.easing.calculate_output(directed, flag, 1e-7),
        ))
    }
}

/// <https://drafts.csswg.org/web-animations-1/#animationeffect>
#[dom_struct]
pub(crate) struct AnimationEffect {
    reflector: Reflector,
    animation: MutNullableDom<Animation>,
    timing: DomRefCell<Timing>,
}

impl AnimationEffect {
    pub(super) fn copy_timing_from(&self, source: &Self) {
        *self.timing.borrow_mut() = source.timing.borrow().clone();
    }

    pub(crate) fn end_time(&self) -> f64 {
        let timing = self.timing.borrow();
        let span = self.animation.get().and_then(|a| a.progress_duration());
        match span {
            Some(_) if timing.duration.is_some() && timing.end_time() == 0. => 0.,
            Some(span) => span,
            None => timing.end_time(),
        }
    }

    pub(crate) fn animation(&self) -> &MutNullableDom<Animation> {
        &self.animation
    }

    pub(crate) fn new_inherited() -> Self {
        Self {
            reflector: Reflector::new(),
            animation: Default::default(),
            timing: DomRefCell::new(Timing::default()),
        }
    }

    pub(crate) fn progress(&self, time: f64, backwards: bool) -> Option<(f64, f64)> {
        let owner = self.animation.get();
        let span = owner.as_ref().and_then(|a| a.progress_duration());
        self.timing.borrow().for_timeline(span).sample(time, backwards, owner.as_deref())
    }

    pub(super) fn commit_progress(&self, time: f64, backwards: bool) -> Option<(f64, f64)> {
        let span = self.animation.get().and_then(|a| a.progress_duration());
        let mut timing = self.timing.borrow().for_timeline(span).into_owned();
        // Only the exact active boundaries are inclusive for commitStyles.
        if time == *timing.delay || time == *timing.delay + timing.active_duration() {
            timing.fill = FillMode::Both;
        }
        timing.sample(time, backwards, self.animation.get().as_deref())
    }

    pub(crate) fn set_timing(&self, window: &Window, input: EffectTiming) -> ErrorResult {
        let timing = Timing::from_dictionary(input, window)?;
        *self.timing.borrow_mut() = timing;
        if let Some(animation) = self.animation.get() {
            animation.schedule();
        }
        Ok(())
    }
}

impl AnimationEffectMethods<crate::DomTypeHolder> for AnimationEffect {
    fn GetComputedTiming(&self, cx: &mut js::context::JSContext) -> ComputedEffectTiming {
        use crate::dom::bindings::codegen::Bindings::CSSBinding::CSSMethods;
        use crate::dom::bindings::codegen::UnionTypes::UnrestrictedDoubleOrCSSNumericValue as DurationValue;
        use crate::dom::bindings::root::DomRoot;
        use crate::dom::css::css::CSS;

        let owner = self.animation.get();
        let specified = self.timing.borrow();
        let span = owner.as_ref().and_then(|a| a.progress_duration());
        let progress = span.is_some();
        let timing = specified.for_timeline(span);
        let time = owner.as_ref().and_then(|a| a.local_time());
        let local_time = owner.as_ref().and_then(|a| a.typed_time(cx, time?));
        let sample = time.and_then(|t| timing.sample(t, owner.as_ref().is_some_and(|a| a.effective_rate() < 0.), owner.as_deref()));
        let mut duration = |value| {
            if progress && let Some(number) = Finite::new(value) {
                DurationValue::CSSNumericValue(DomRoot::upcast(CSS::Percent(cx, self.global().as_window(), number)))
            } else {
                DurationValue::UnrestrictedDouble(value)
            }
        };
        ComputedEffectTiming {
            delay: specified.delay,
            endDelay: specified.end_delay,
            fill: if timing.fill == FillMode::Auto { FillMode::None } else { timing.fill },
            iterationStart: timing.iteration_start,
            iterations: timing.iterations,
            direction: timing.direction,
            easing: timing.easing.to_css_string().into(),
            duration: duration(timing.duration.unwrap_or_default()),
            endTime: duration(timing.end_time()),
            activeDuration: duration(timing.active_duration()),
            localTime: local_time,
            progress: sample.and_then(|(_, value)| Finite::new(value)),
            currentIteration: sample.map(|(iteration, _)| iteration),
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animationeffect-gettiming>
    fn GetTiming(&self) -> EffectTiming {
        self.timing.borrow().to_dictionary()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animationeffect-updatetiming>
    fn UpdateTiming(&self, options: &OptionalEffectTiming) -> ErrorResult {
        // Validate a detached snapshot so a failure never applies part of an update.
        let mut timing = self.GetTiming();
        if let Some(value) = options.delay {
            timing.delay = value;
        }
        if let Some(value) = options.endDelay {
            timing.endDelay = value;
        }
        if let Some(value) = options.fill {
            timing.fill = value;
        }
        if let Some(value) = options.iterationStart {
            timing.iterationStart = value;
        }
        if let Some(value) = options.iterations {
            if value.is_infinite() && self.animation.get().is_some_and(|a| a.is_progress()) {
                return Err(Error::Type(c"Scroll timelines require finite iterations".to_owned()));
            }
            timing.iterations = value;
        }
        if let Some(value) = &options.duration {
            timing.duration = match value {
                UnrestrictedDoubleOrString::UnrestrictedDouble(value) => {
                    UnrestrictedDoubleOrString::UnrestrictedDouble(*value)
                },
                UnrestrictedDoubleOrString::String(value) => {
                    UnrestrictedDoubleOrString::String(value.clone())
                },
            };
        }
        if let Some(value) = options.direction {
            timing.direction = value;
        }
        if let Some(value) = &options.easing {
            timing.easing = value.clone();
        }
        self.set_timing(self.global().as_window(), timing)
    }
}
