/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Style-thread sampling of normalized, replace-only Web Animation effects.

use std::sync::Arc;

use servo_arc::Arc as ServoArc;
use style::context::SharedStyleContext;
use style::dom::AttributeTracker;
use style::properties::animated_properties::{AnimationValue, AnimationValueMap};
use style::properties::{
    ComputedValues, LonghandId, PropertyDeclaration, PropertyDeclarationBlock,
    PropertyDeclarationId, StyleBuilder,
};
use style::rule_cache::RuleCacheConditions;
use style::selector_parser::PseudoElement;
use style::shared_lock::{Locked, SharedRwLock};
use style::stylesheets::container_rule::ContainerSizeQuery;
use style::values::animated::{Animate, Procedure};
use style::values::computed::Context;
use style::values::computed::transform::TransformOperation;
use style::values::generics::easing::BeforeFlag;
use style::values::specified::{Inset, LengthPercentage, Margin};

use crate::dom::animations::keyframeeffect::keyframe_input::{Composite, Keyframe};

/// Publish active or filling effects in composite order, with effect-level
/// direction and easing already applied. Share the same slice across ticks.
#[derive(Clone, MallocSizeOf)]
pub(crate) struct SampledEffect {
    pub(crate) order: u64,
    pub(crate) pseudo: Option<PseudoElement>,
    #[conditional_malloc_size_of]
    pub(crate) frames: Arc<Vec<Keyframe>>,
    pub(crate) progress: f64,
    pub(crate) accumulate: u64,
    pub(crate) replace: bool,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SampledEffect>();
};

impl SampledEffect {
    /// Replace only properties for which we have a supported sample. Never use
    /// the parent's opacity or transform as an implicit underlying endpoint.
    pub(crate) fn apply(
        &self,
        shared: &SharedStyleContext,
        parent: &ComputedValues,
        values: &mut AnimationValueMap,
    ) {
        if !self.progress.is_finite() {
            return;
        }
        let device = shared.stylist.device();
        let initial = device.default_computed_values();
        let builder =
            StyleBuilder::for_derived_style(device, Some(shared.stylist), parent, Some(parent));
        let mut conditions = RuleCacheConditions::default();
        // Unlike a normal cascade, this keeps out-of-range opacity endpoints
        // unclamped until after interpolation. No DOM or element lookup is needed.
        let mut context = Context::new_for_animation(
            builder,
            shared.quirks_mode(),
            &mut conditions,
            ContainerSizeQuery::none(),
        );
        for property in [
            LonghandId::Opacity,
            LonghandId::Transform,
            LonghandId::Top,
            LonghandId::Right,
            LonghandId::Bottom,
            LonghandId::Left,
            LonghandId::MarginTop,
            LonghandId::MarginRight,
            LonghandId::MarginBottom,
            LonghandId::MarginLeft,
        ] {
            let id = PropertyDeclarationId::Longhand(property);
            if let Some(value) = self.sample(id, &mut context, parent, initial) {
                values.insert(id.to_owned(), value);
            }
        }
    }

    fn sample(
        &self,
        id: PropertyDeclarationId,
        context: &mut Context,
        parent: &ComputedValues,
        initial: &ComputedValues,
    ) -> Option<AnimationValue> {
        // Find neighbors in this property's track, not the union of offsets.
        // At a repeated offset the last declaration starts the outgoing interval.
        let mut previous = None;
        let mut next = None;
        for frame in self.frames.iter() {
            let Some((declaration, _)) = frame.declarations.get(id) else {
                continue;
            };
            // A unique final endpoint still uses the preceding segment's
            // easing (linear() need not map 1 to 1). Repeated final offsets
            // instead select the very last value.
            if self.progress >= 1.0 && frame.computed_offset == 1.0 {
                if next.is_some() || previous.is_none() {
                    previous = Some((frame, declaration));
                }
                next = Some((frame, declaration));
                continue;
            }
            // An overshooting easing extrapolates the edge interval. Keep the
            // original progress as input to the keyframe's own timing function.
            if self.progress < 0.0 && frame.computed_offset == 0.0 && previous.is_none() {
                previous = Some((frame, declaration));
                continue;
            }
            if frame.computed_offset > self.progress {
                next = Some((frame, declaration));
                break;
            }
            previous = Some((frame, declaration));
        }
        let (from, start) = previous?;
        let (to, end) = next?;
        let mut endpoint = |frame: &Keyframe, declaration: &PropertyDeclaration| {
            if !matches!(frame.composite, Composite::Replace)
                && !(self.replace && matches!(frame.composite, Composite::Auto))
            {
                return None;
            }
            match declaration {
                PropertyDeclaration::Opacity(_) => {},
                PropertyDeclaration::Top(inset)
                | PropertyDeclaration::Right(inset)
                | PropertyDeclaration::Bottom(inset)
                | PropertyDeclaration::Left(inset) => {
                    let Inset::LengthPercentage(value) = inset else {
                        return None;
                    };
                    if !independent(value) {
                        return None;
                    }
                },
                PropertyDeclaration::MarginTop(margin)
                | PropertyDeclaration::MarginRight(margin)
                | PropertyDeclaration::MarginBottom(margin)
                | PropertyDeclaration::MarginLeft(margin) => {
                    let Margin::LengthPercentage(value) = margin else {
                        return None;
                    };
                    if !independent(value) {
                        return None;
                    }
                },
                // Stylo's specified matrix conversion rejects lengths requiring
                // a target or reference box. Keep the original transform list
                // for interpolation; the matrix is only a dependency check.
                PropertyDeclaration::Transform(list) => {
                    list.to_transform_3d_matrix(None).ok()?;
                },
                // In particular, don't resolve var() or revert against a parent
                // masquerading as the target's underlying style.
                _ => return None,
            }
            let value = AnimationValue::from_declaration(
                declaration,
                context,
                parent,
                initial,
                &mut AttributeTracker::new_dummy(),
            )?;
            if matches!(&value, AnimationValue::Opacity(number) if !number.is_finite()) {
                return None;
            }
            // Stylo requires matching variants when calling Animate::animate.
            (value.id() == id).then_some(value)
        };
        // Accumulate the track's final value onto each endpoint before easing.
        let accumulated = if self.accumulate > 0 {
            let last = self.frames.last()?;
            let (declaration, _) = last.declarations.get(id)?;
            if matches!(declaration, PropertyDeclaration::Transform(_)) {
                return None;
            }
            Some(endpoint(last, declaration)?)
        } else {
            None
        };
        let mut endpoint = |frame: &Keyframe, declaration: &PropertyDeclaration| {
            let value = endpoint(frame, declaration)?;
            match &accumulated {
                Some(last) => last
                    .animate(
                        &value,
                        Procedure::Accumulate {
                            count: self.accumulate,
                        },
                    )
                    .ok(),
                None => Some(value),
            }
        };
        let start = endpoint(from, start)?;
        let span = to.computed_offset - from.computed_offset;
        if span == 0.0 && (self.progress >= 1.0 || self.progress < 0.0) {
            return Some(start);
        }
        if !span.is_finite() || span <= 0.0 {
            return None;
        }
        let local = (self.progress - from.computed_offset) / span;
        let progress = from.easing.calculate_output(local, BeforeFlag::Unset, 1e-7);
        if !(progress as f32).is_finite() {
            return None;
        }
        if progress == 0.0 {
            return Some(start);
        }
        let end = endpoint(to, end)?;
        if progress == 1.0 {
            return Some(end);
        }
        let value = start
            .animate(&end, Procedure::Interpolate { progress })
            .ok()?;
        match &value {
            AnimationValue::Opacity(number) if !number.is_finite() => return None,
            // Servo cannot render unresolved matrix interpolation operations.
            AnimationValue::Transform(list)
                if list.0.iter().any(|op| {
                    matches!(
                        op,
                        TransformOperation::InterpolateMatrix { .. }
                            | TransformOperation::AccumulateMatrix { .. }
                    )
                }) =>
            {
                return None;
            },
            _ => {},
        }
        Some(value)
    }
}

fn independent(value: &LengthPercentage) -> bool {
    match value {
        LengthPercentage::Percentage(_) => true,
        LengthPercentage::Length(length) => length.to_px_if_absolute().is_some(),
        LengthPercentage::Calc(_) => false,
    }
}

/// Consume the existing CSS animation map, not the separate transitions map.
/// Only the final declaration block needs to be wrapped in the author lock.
pub(crate) fn animation_rule<'a>(
    shared: &SharedStyleContext,
    parent: &ComputedValues,
    author: &SharedRwLock,
    mut values: AnimationValueMap,
    effects: impl Iterator<Item = &'a SampledEffect>,
) -> Option<ServoArc<Locked<PropertyDeclarationBlock>>> {
    for effect in effects {
        effect.apply(shared, parent, &mut values);
    }
    if values.is_empty() {
        return None;
    }
    let block = PropertyDeclarationBlock::from_animation_value_map(&values);
    Some(ServoArc::new(author.wrap(block)))
}
