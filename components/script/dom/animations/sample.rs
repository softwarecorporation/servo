/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Style-thread sampling of normalized Web Animation effects.

use std::sync::Arc;

use servo_arc::Arc as ServoArc;
use style::context::SharedStyleContext;
use style::dom::AttributeTracker;
use style::properties::animated_properties::{AnimationValue, AnimationValueMap};
use style::properties::{
    CSSWideKeyword, ComputedValues, LonghandId, LonghandIdSet, PropertyDeclaration, PropertyDeclarationBlock,
    PropertyDeclarationId, StyleBuilder,
};
use style::rule_cache::RuleCacheConditions;
use style::selector_parser::PseudoElement;
use style::shared_lock::{Locked, SharedRwLock};
use style::stylesheets::container_rule::ContainerSizeQuery;
use style::values::animated::{Animate, Procedure};
use style::values::computed::Context;
use style::values::computed::transform::{Matrix3D, TransformOperation};
use style::values::generics::easing::BeforeFlag;
use style::values::generics::image::Image;
use style::values::specified::calc::{CalcNode, Leaf};
use style::values::specified::length::NonNegativeLengthPercentageOrNormal;
use style::values::specified::text::Spacing;
use style::values::specified::{
    ClipRectOrAuto, Color, ColorPropertyValue, Filter, FlexBasis, Inset, Length, LengthOrAuto,
    LengthPercentage, LetterSpacing, Margin, MaxSize, SimpleShadow, Size, WordSpacing,
};

use crate::dom::animations::keyframeeffect::keyframe_input::{Composite, Keyframe, UnreachableKeyframe};
use crate::dom::bindings::codegen::Bindings::KeyframeEffectBinding::CompositeOperation;

#[derive(Default, MallocSizeOf)]
pub(crate) struct Keyframes {
    pub(super) entries: Vec<Keyframe>,
    pub(super) unreachable: Vec<UnreachableKeyframe>,
    #[ignore_malloc_size_of = "Inline bitset"]
    pub(crate) properties: LonghandIdSet,
    pub(crate) custom: Vec<style::custom_properties::Name>,
    sparse_tracks: Vec<Vec<usize>>,
    needs_target_style: bool,
}

impl Keyframes {
    pub(crate) fn ids(&self) -> impl Iterator<Item = PropertyDeclarationId<'_>> {
        self.properties.iter().map(PropertyDeclarationId::Longhand)
            .chain(self.custom.iter().map(PropertyDeclarationId::Custom))
    }

    pub(super) fn new(entries: Vec<Keyframe>, unreachable: Vec<UnreachableKeyframe>) -> Self {
        let mut properties = LonghandIdSet::new();
        let mut custom = rustc_hash::FxHashSet::default();
        let mut needs_target_style = false;
        let mut counts = std::collections::HashMap::new();
        for frame in &entries {
            for declaration in frame.declarations.declarations() {
                if let PropertyDeclarationId::Longhand(id) = declaration.id() {
                    properties.insert(id);
                    needs_target_style |= id.is_logical() || border_or_outline_geometry(id);
                    if entries.len() >= 32 {
                        *counts.entry(id).or_insert(0usize) += 1;
                    }
                } else if let PropertyDeclarationId::Custom(name) = declaration.id() {
                    custom.insert(name.clone());
                    needs_target_style = true;
                }
                needs_target_style |= match declaration {
                    PropertyDeclaration::LineHeight(_) | PropertyDeclaration::WithVariables(_) |
                    PropertyDeclaration::BackgroundPositionX(_) | PropertyDeclaration::BackgroundPositionY(_) |
                    PropertyDeclaration::BackgroundSize(_) | PropertyDeclaration::ClipPath(_) |
                    PropertyDeclaration::Perspective(_) | PropertyDeclaration::PerspectiveOrigin(_) |
                    PropertyDeclaration::Translate(_) => true,
                    PropertyDeclaration::Transform(list) => list.to_transform_3d_matrix(None).is_err(),
                    PropertyDeclaration::FlexBasis(basis) => matches!(&**basis,
                        FlexBasis::Size(Size::LengthPercentage(value)) if !independent(&value.0)),
                    PropertyDeclaration::PaddingTop(value) | PropertyDeclaration::PaddingRight(value) |
                    PropertyDeclaration::PaddingBottom(value) | PropertyDeclaration::PaddingLeft(value) |
                    PropertyDeclaration::ColumnGap(NonNegativeLengthPercentageOrNormal::LengthPercentage(value)) |
                    PropertyDeclaration::RowGap(NonNegativeLengthPercentageOrNormal::LengthPercentage(value)) |
                    PropertyDeclaration::MinWidth(Size::LengthPercentage(value) | Size::FitContentFunction(value)) |
                    PropertyDeclaration::MinHeight(Size::LengthPercentage(value) | Size::FitContentFunction(value)) |
                    PropertyDeclaration::MaxWidth(MaxSize::LengthPercentage(value) | MaxSize::FitContentFunction(value)) |
                    PropertyDeclaration::MaxHeight(MaxSize::LengthPercentage(value) | MaxSize::FitContentFunction(value)) |
                    PropertyDeclaration::Width(Size::LengthPercentage(value)) |
                    PropertyDeclaration::Height(Size::LengthPercentage(value)) => !independent(&value.0),
                    PropertyDeclaration::LetterSpacing(LetterSpacing(Spacing::Value(value))) |
                    PropertyDeclaration::WordSpacing(WordSpacing(Spacing::Value(value))) |
                    PropertyDeclaration::Top(Inset::LengthPercentage(value)) |
                    PropertyDeclaration::Right(Inset::LengthPercentage(value)) |
                    PropertyDeclaration::Bottom(Inset::LengthPercentage(value)) |
                    PropertyDeclaration::Left(Inset::LengthPercentage(value)) |
                    PropertyDeclaration::MarginTop(Margin::LengthPercentage(value)) |
                    PropertyDeclaration::MarginRight(Margin::LengthPercentage(value)) |
                    PropertyDeclaration::MarginBottom(Margin::LengthPercentage(value)) |
                    PropertyDeclaration::MarginLeft(Margin::LengthPercentage(value)) => !independent(value),
                    PropertyDeclaration::BoxShadow(list) => list.0.iter().any(|shadow| {
                        !independent_shadow(&shadow.base) || shadow.spread.as_ref().is_some_and(|v| !absolute(v))
                    }),
                    PropertyDeclaration::TextShadow(list) => list.0.iter().any(|shadow| !independent_shadow(shadow)),
                    PropertyDeclaration::Filter(list) => list.0.iter().any(|item| {
                        matches!(item, Filter::DropShadow(shadow) if !independent_shadow(shadow))
                    }),
                    _ => false,
                };
            }
        }
        // Keep short effects allocation-free. Index only sparse tracks, in
        // property iteration order, so dense effects share the offset search.
        let mut sparse_tracks = Vec::new();
        let mut slots = std::collections::HashMap::new();
        for (slot, property) in properties.iter().enumerate() {
            if let Some(&count) = counts.get(&property) && count <= entries.len() / 4 {
                slots.insert(property, slot);
                sparse_tracks.resize_with(slot + 1, Vec::new);
                sparse_tracks[slot].reserve_exact(count);
            }
        }
        if !slots.is_empty() {
            for (index, frame) in entries.iter().enumerate() {
                for declaration in frame.declarations.declarations() {
                    if let PropertyDeclarationId::Longhand(id) = declaration.id() && let Some(&slot) = slots.get(&id) {
                        sparse_tracks[slot].push(index);
                    }
                }
            }
        }
        Self { entries, unreachable, properties, custom: custom.into_iter().collect(), sparse_tracks, needs_target_style }
    }
}

/// Publish active or filling effects in composite order, with effect-level
/// direction and easing already applied. Share the same slice across ticks.
#[derive(Clone, MallocSizeOf)]
pub(crate) struct SampledEffect {
    pub(crate) order: u64,
    pub(crate) pseudo: Option<PseudoElement>,
    #[conditional_malloc_size_of]
    pub(crate) frames: Arc<Keyframes>,
    pub(crate) progress: f64,
    pub(crate) accumulate: u64,
    pub(crate) composite: CompositeOperation,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SampledEffect>();
};

impl SampledEffect {
    pub(crate) fn apply<'a>(
        &self,
        shared: &SharedStyleContext,
        parent: &ComputedValues,
        values: &mut AnimationValueMap,
        base_style: &dyn Fn() -> &'a ComputedValues,
        reference: Option<&euclid::default::Rect<style::values::computed::Length>>,
    ) {
        if !self.progress.is_finite() {
            return;
        }
        let device = shared.stylist.device();
        let initial = device.default_computed_values();
        // Resolve dependent tracks against the target's unanimated style.
        let base = if self.frames.needs_target_style {
            base_style()
        } else {
            parent
        };
        let builder =
            StyleBuilder::for_derived_style(device, Some(shared.stylist), base, Some(parent));
        let mut conditions = RuleCacheConditions::default();
        // Unlike a normal cascade, this keeps out-of-range opacity endpoints
        // unclamped until after interpolation. No DOM or element lookup is needed.
        let mut context = Context::new_for_animation(
            builder,
            shared.quirks_mode(),
            &mut conditions,
            ContainerSizeQuery::none(),
        );
        // A logical property and its current physical counterpart form one
        // track. Sample it from the logical slot, never twice against the stack.
        let mut logical_targets = LonghandIdSet::new();
        if self.frames.needs_target_style {
            for id in self.frames.properties.iter().filter(|id| id.is_logical()) {
                logical_targets.insert(id.to_physical(base.writing_mode));
            }
        }
        let split = self.frames.entries.partition_point(|frame| frame.computed_offset <= self.progress);
        for (slot, id) in self.frames.ids().enumerate() {
            if id.as_longhand().is_some_and(|p| logical_targets.contains(p)) {
                continue;
            }
            let physical = id.to_physical(base.writing_mode);
            // Both endpoints see the same lower stack, never the previous tick.
            let underlying = || values.get(&physical.to_owned()).cloned()
                .or_else(|| AnimationValue::from_computed_values(physical, base_style()));
            let track = self.frames.sparse_tracks.get(slot).map(Vec::as_slice).unwrap_or_default();
            if let Some(value) = self.sample(id, split, track, &mut context, parent, initial, underlying, reference) {
                values.insert(physical.to_owned(), value);
            }
        }
    }

    fn sample(
        &self,
        id: PropertyDeclarationId,
        split: usize,
        track: &[usize],
        context: &mut Context,
        parent: &ComputedValues,
        initial: &ComputedValues,
        underlying: impl Fn() -> Option<AnimationValue>,
        reference: Option<&euclid::default::Rect<style::values::computed::Length>>,
    ) -> Option<AnimationValue> {
        let physical = id.to_physical(context.builder.writing_mode);
        let mixed = id != physical && physical.as_longhand().is_some_and(|p| self.frames.properties.contains(p));
        let contains = |frame: &&Keyframe| frame.declarations.contains(id) ||
            (mixed && frame.declarations.contains(physical));
        // An index for one spelling can miss the other spelling's neighbors.
        let track = if mixed { &[] } else { track };
        // Find neighbors in this property's track, not the union of offsets.
        // At a repeated offset the last declaration starts the outgoing interval.
        let frames = &self.frames.entries;
        let (before, after) = track.split_at(track.partition_point(|i| *i < split));
        let scan = if track.is_empty() { frames.as_slice() } else { &[] };
        let (start, end) = scan.split_at(split.min(scan.len()));
        let mut left = before.iter().rev().map(|&i| &frames[i])
            .chain(start.iter().rev().filter(contains)).peekable();
        let mut right = after.iter().map(|&i| &frames[i])
            .chain(end.iter().filter(contains)).peekable();
        // A missing boundary is a neutral additive keyframe with linear easing.
        let opacity = id == PropertyDeclarationId::Longhand(LonghandId::Opacity);
        let caret = id == PropertyDeclarationId::Longhand(LonghandId::CaretColor);
        // Stylo repeats background layers and pads shadow lists even at exact endpoints.
        let list = matches!(id, PropertyDeclarationId::Longhand(
            LonghandId::Filter | LonghandId::BoxShadow | LonghandId::TextShadow |
            LonghandId::BackgroundPositionX | LonghandId::BackgroundPositionY | LonghandId::BackgroundSize
        ));
        let margin_or_inset = matches!(physical, PropertyDeclarationId::Longhand(
            LonghandId::Top | LonghandId::Right | LonghandId::Bottom | LonghandId::Left |
            LonghandId::MarginTop | LonghandId::MarginBottom | LonghandId::MarginLeft | LonghandId::MarginRight
        ));
        let size = matches!(physical, PropertyDeclarationId::Longhand(LonghandId::Width | LonghandId::Height));
        let size_limit = matches!(physical, PropertyDeclarationId::Longhand(
            LonghandId::MinWidth | LonghandId::MinHeight | LonghandId::MaxWidth | LonghandId::MaxHeight
        ));
        let edge = physical.as_longhand().is_some_and(|id| border_or_outline_geometry(id) || matches!(id,
            LonghandId::PaddingTop | LonghandId::PaddingRight | LonghandId::PaddingBottom | LonghandId::PaddingLeft
        ));
        let geometry = margin_or_inset || size || size_limit || edge || matches!(physical, PropertyDeclarationId::Longhand(
            LonghandId::Clip | LonghandId::Transform |
            LonghandId::Perspective | LonghandId::PerspectiveOrigin |
            LonghandId::Translate | LonghandId::Rotate | LonghandId::Scale | LonghandId::ClipPath
        ));
        let accepts_wide_keywords = opacity || caret || list || geometry || matches!(id, PropertyDeclarationId::Longhand(
            LonghandId::FontStretch | LonghandId::Order | LonghandId::Display |
            LonghandId::FontOpticalSizing | LonghandId::FontVariationSettings |
            LonghandId::ListStyleImage | LonghandId::ListStylePosition | LonghandId::ListStyleType |
            LonghandId::BackgroundImage | LonghandId::BorderImageSource | LonghandId::Cursor |
            LonghandId::BackgroundAttachment | LonghandId::FontVariantCaps | LonghandId::PointerEvents
        ));
        let neutral = accepts_wide_keywords || id.is_discrete_animatable() || matches!(physical,
            PropertyDeclarationId::Longhand(
                LonghandId::Visibility | LonghandId::FontStyle |
                LonghandId::BorderTopColor | LonghandId::BorderRightColor |
                LonghandId::BorderBottomColor | LonghandId::BorderLeftColor)
        );
        // Named offsets can extend beyond the attachment. Extrapolate only
        // after exhausting real neighbors on this property's track.
        let (from, to) = if self.progress >= 1.0 && right.peek().is_none() {
            let last = left.next()?;
            if last.computed_offset != 1.0 {
                (Some(last), None)
            } else {
                let prior = match left.next() {
                    Some(frame) if frame.computed_offset == 1.0 => Some(last),
                    None if !neutral => Some(last),
                    frame => frame,
                };
                (prior, Some(last))
            }
        } else if self.progress < 0.0 && left.peek().is_none() {
            let first = right.next()?;
            if first.computed_offset != 0.0 {
                (None, Some(first))
            } else {
                (Some(first), right.next())
            }
        } else {
            (left.next(), right.next())
        };
        if !neutral && (from.is_none() || to.is_none()) {
            return None;
        }
        // Inherited and neutral endpoints can supply images absent from the declaration.
        let supported_resource = |value: &AnimationValue| match value {
            AnimationValue::Cursor(cursor) => cursor.images.is_empty(),
            AnimationValue::BackgroundImage(images) => images.0.iter().all(simple_image),
            AnimationValue::ListStyleImage(image) | AnimationValue::BorderImageSource(image) => simple_image(image),
            _ => true,
        };
        let mut endpoint = |frame: Option<&Keyframe>| {
            let Some(frame) = frame else {
                return underlying().filter(supported_resource);
            };
            let declaration = if mixed {
                // Input expansion puts the highest priority declaration last.
                // Keep its original id for var() substitution in shorthands.
                frame.declarations.declarations().iter().rfind(|d| d.id() == id || d.id() == physical)?
            } else {
                frame.declarations.get(id)?.0
            };
            let composite = match frame.composite {
                Composite::Auto => self.composite,
                Composite::Replace => CompositeOperation::Replace,
                Composite::Add => CompositeOperation::Add,
                Composite::Accumulate => CompositeOperation::Accumulate,
            };
            match declaration {
                PropertyDeclaration::CSSWideKeyword(keyword) if accepts_wide_keywords && matches!(keyword.keyword,
                    CSSWideKeyword::Initial | CSSWideKeyword::Inherit | CSSWideKeyword::Unset) => {},
                PropertyDeclaration::WithVariables(_) if opacity || caret || margin_or_inset || size || edge => {},
                PropertyDeclaration::CSSWideKeyword(_) | PropertyDeclaration::WithVariables(_) => return None,
                _ if edge || size_limit => {},
                PropertyDeclaration::CaretColor(_) => {},
                PropertyDeclaration::FlexBasis(basis) if matches!(&**basis,
                    FlexBasis::Content | FlexBasis::Size(Size::Auto | Size::MinContent | Size::MaxContent |
                        Size::FitContent | Size::Stretch | Size::LengthPercentage(_))) => {},
                PropertyDeclaration::ColumnGap(_) | PropertyDeclaration::RowGap(_) |
                PropertyDeclaration::LetterSpacing(_) | PropertyDeclaration::WordSpacing(_) |
                PropertyDeclaration::Custom(_) => {},
                PropertyDeclaration::BackgroundPositionX(_) | PropertyDeclaration::BackgroundPositionY(_) |
                PropertyDeclaration::BackgroundSize(_) | PropertyDeclaration::ClipPath(_) |
                PropertyDeclaration::Perspective(_) | PropertyDeclaration::PerspectiveOrigin(_) |
                PropertyDeclaration::Translate(_) | PropertyDeclaration::Rotate(_) | PropertyDeclaration::Scale(_) |
                PropertyDeclaration::Opacity(_) | PropertyDeclaration::FlexGrow(_) | PropertyDeclaration::FlexShrink(_) |
                PropertyDeclaration::Visibility(_) | PropertyDeclaration::FontStyle(_) |
                PropertyDeclaration::FontVariationSettings(_) |
                PropertyDeclaration::FontStretch(_) | PropertyDeclaration::Order(_) => {},
                // Leave resource, generated content and relative track resolution
                // to the normal style cascade for now.
                PropertyDeclaration::Cursor(cursor) if !cursor.images.is_empty() => return None,
                PropertyDeclaration::BackgroundImage(images) if !images.0.iter().all(simple_image) => return None,
                PropertyDeclaration::ListStyleImage(image) | PropertyDeclaration::BorderImageSource(image)
                    if !simple_image(image) => return None,
                PropertyDeclaration::Content(_) | PropertyDeclaration::MaskImage(_) |
                PropertyDeclaration::GridAutoColumns(_) | PropertyDeclaration::GridAutoRows(_) => return None,
                _ if id.is_discrete_animatable() => {},
                PropertyDeclaration::Clip(clip) => {
                    if let ClipRectOrAuto::Rect(rect) = &**clip {
                        for edge in [&rect.top, &rect.right, &rect.bottom, &rect.left] {
                            if let LengthOrAuto::LengthPercentage(length) = edge && !absolute(length) {
                                return None;
                            }
                        }
                    }
                },
                PropertyDeclaration::Filter(list) if list.0.iter().all(|item| match item {
                    Filter::DropShadow(_) => true,
                    _ => item.to_computed_value_without_context().is_ok(),
                }) => {},
                PropertyDeclaration::BoxShadow(_) | PropertyDeclaration::TextShadow(_) => {},
                PropertyDeclaration::Color(ColorPropertyValue(Color::Absolute(_))) |
                PropertyDeclaration::OutlineColor(Color::Absolute(_)) |
                PropertyDeclaration::TextDecorationColor(Color::Absolute(_)) |
                PropertyDeclaration::BorderBottomColor(Color::Absolute(_) | Color::CurrentColor) |
                PropertyDeclaration::BorderLeftColor(Color::Absolute(_) | Color::CurrentColor) |
                PropertyDeclaration::BorderRightColor(Color::Absolute(_) | Color::CurrentColor) |
                PropertyDeclaration::BorderTopColor(Color::Absolute(_) | Color::CurrentColor) |
                PropertyDeclaration::BorderBlockEndColor(Color::Absolute(_) | Color::CurrentColor) |
                PropertyDeclaration::BorderBlockStartColor(Color::Absolute(_) | Color::CurrentColor) |
                PropertyDeclaration::BorderInlineEndColor(Color::Absolute(_) | Color::CurrentColor) |
                PropertyDeclaration::BorderInlineStartColor(Color::Absolute(_) | Color::CurrentColor) |
                PropertyDeclaration::BackgroundColor(Color::Absolute(_)) => {},
                PropertyDeclaration::LineHeight(_) => {},
                PropertyDeclaration::Width(value) | PropertyDeclaration::Height(value) |
                PropertyDeclaration::InlineSize(value) | PropertyDeclaration::BlockSize(value)
                    if matches!(value, Size::MinContent | Size::MaxContent | Size::FitContent |
                        Size::Auto | Size::Stretch | Size::LengthPercentage(_)) => {},
                PropertyDeclaration::Top(inset)
                | PropertyDeclaration::Right(inset)
                | PropertyDeclaration::Bottom(inset)
                | PropertyDeclaration::Left(inset)
                | PropertyDeclaration::InsetInlineStart(inset)
                | PropertyDeclaration::InsetInlineEnd(inset)
                | PropertyDeclaration::InsetBlockStart(inset)
                | PropertyDeclaration::InsetBlockEnd(inset) if matches!(inset, Inset::Auto | Inset::LengthPercentage(_)) => {},
                PropertyDeclaration::MarginTop(margin)
                | PropertyDeclaration::MarginInlineStart(margin)
                | PropertyDeclaration::MarginInlineEnd(margin)
                | PropertyDeclaration::MarginBlockStart(margin)
                | PropertyDeclaration::MarginBlockEnd(margin)
                | PropertyDeclaration::MarginRight(margin)
                | PropertyDeclaration::MarginBottom(margin)
                | PropertyDeclaration::MarginLeft(margin) if matches!(margin, Margin::Auto | Margin::LengthPercentage(_)) => {},
                PropertyDeclaration::Transform(_) => {},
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
            if matches!(declaration, PropertyDeclaration::CSSWideKeyword(_)) && !supported_resource(&value) {
                return None;
            }
            if let AnimationValue::Opacity(number) = value {
                let number = if composite == CompositeOperation::Replace { number } else {
                    let AnimationValue::Opacity(base) = underlying()? else { return None };
                    base + number
                };
                return number.is_finite().then_some(AnimationValue::Opacity(number));
            }
            // Stylo requires matching variants when calling Animate::animate.
            if value.id() != physical {
                return None;
            }
            // Discrete values replace the underlying value for all operations.
            // For other types let Stylo combine the computed values, falling
            // back to replacement when this particular pair cannot compose.
            let procedure = match composite {
                CompositeOperation::Replace => return Some(value),
                _ if id.is_discrete_animatable() => return Some(value),
                CompositeOperation::Add => Procedure::Add,
                CompositeOperation::Accumulate => Procedure::Accumulate { count: 1 },
            };
            renderable(animate(&underlying()?, &value, procedure).unwrap_or(value))
        };
        // Accumulate the track's final value onto each endpoint before easing.
        let accumulated = if self.accumulate > 0 {
            let last = if neutral {
                frames.iter().rev().take_while(|f| f.computed_offset == 1.0)
                    .find(contains)
            } else {
                frames.last()
            };
            Some(endpoint(last)?)
        } else {
            None
        };
        let mut endpoint = |frame: Option<&Keyframe>| {
            let value = endpoint(frame)?;
            match &accumulated {
                // Incompatible lists skip accumulation only at this endpoint.
                Some(last) => renderable(animate(last, &value, Procedure::Accumulate {
                    count: self.accumulate,
                }).unwrap_or(value)),
                None => Some(value),
            }
        };
        let start_offset = from.map_or(0.0, |f| f.computed_offset);
        let span = to.map_or(1.0, |f| f.computed_offset) - start_offset;
        if span == 0.0 && (self.progress >= 1.0 || self.progress < 0.0) {
            return endpoint(from);
        }
        if !span.is_finite() || span <= 0.0 {
            return None;
        }
        let local = (self.progress - start_offset) / span;
        let progress = from.map_or(local, |f| f.easing.calculate_output(local, BeforeFlag::Unset, 1e-7));
        if !(progress as f32).is_finite() {
            return None;
        }
        if opacity && progress == 1.0 {
            return endpoint(to);
        }
        let Some(start) = endpoint(from) else {
            return if progress == 1.0 { endpoint(to) } else { None };
        };
        // The next effect can interpolate against this result. Even at an exact
        // endpoint it must see a mismatched transform suffix as a matrix, not
        // the original operations (e.g. a full turn that would rotate again).
        // Mixed radii, border-image widths and clip shapes retain zero percentage terms.
        let interpolate_endpoints = list || physical.as_longhand().is_some_and(border_length_percentage) ||
            matches!(id, PropertyDeclarationId::Longhand(
                LonghandId::ClipPath | LonghandId::Transform |
                LonghandId::Translate | LonghandId::Rotate | LonghandId::Scale
            ));
        if !interpolate_endpoints && progress == 0.0 {
            return Some(start);
        }
        let Some(end) = endpoint(to) else {
            return (progress == 0.0).then_some(start);
        };
        if !interpolate_endpoints && progress == 1.0 {
            return Some(end);
        }
        // CSS Display keeps the non-none value throughout the open interval.
        // Two non-none values still switch at the usual discrete midpoint.
        if let (AnimationValue::Display(a), AnimationValue::Display(b)) = (&start, &end) {
            if a.is_none() && progress > 0.0 {
                return Some(end);
            }
            if b.is_none() && progress < 1.0 {
                return Some(start);
            }
        }
        match animate(&start, &end, Procedure::Interpolate { progress }) {
            Ok(mut value) => {
                // Only the mismatched suffix needs matrix interpolation. Preserve
                // matching functions and their relative units in the inline list.
                if let (Some(rect), AnimationValue::Transform(list)) = (reference, &mut value) {
                    for op in list.0.iter_mut() {
                        if let TransformOperation::InterpolateMatrix { from_list, to_list, progress } = op {
                            let from = Matrix3D::from(from_list.to_transform_3d_matrix(Some(rect)).ok()?.0);
                            let to = Matrix3D::from(to_list.to_transform_3d_matrix(Some(rect)).ok()?.0);
                            let procedure = Procedure::Interpolate { progress: progress.0.into() };
                            let matrix = if from.is_3d() || to.is_3d() {
                                from.animate(&to, procedure).ok()?
                            } else {
                                use style::values::animated::transform::MatrixDecomposed2D;
                                let mut parts = MatrixDecomposed2D::from(from)
                                    .animate(&MatrixDecomposed2D::from(to), procedure).ok()?;
                                // Stylo promotes zero degrees to a full turn for shortest-path
                                // interpolation. Reduce it before taking the sine in f32.
                                parts.angle %= 360.0;
                                Matrix3D::from(parts)
                            };
                            *op = TransformOperation::Matrix3D(matrix);
                        }
                    }
                }
                renderable(value)
            },
            Err(()) if list || margin_or_inset || size_limit || matches!(start,
                AnimationValue::Transform(_) | AnimationValue::Perspective(_) |
                AnimationValue::Custom(_) | AnimationValue::Clip(_) | AnimationValue::LineHeight(_) |
                AnimationValue::ClipPath(_) | AnimationValue::Width(_) | AnimationValue::Height(_) |
                AnimationValue::BorderImageWidth(_) | AnimationValue::BorderImageSlice(_) |
                AnimationValue::BorderImageOutset(_) |
                AnimationValue::FontVariationSettings(_) |
                AnimationValue::FlexBasis(_) | AnimationValue::ColumnGap(_) | AnimationValue::RowGap(_) |
                AnimationValue::Visibility(_) | AnimationValue::FontStyle(_) | AnimationValue::CaretColor(_)
            ) => Some(if progress < 0.5 { start } else { end }),
            Err(()) => None,
        }
    }
}

// Servo resolves URLs against the document base when parsing the keyframes.
// Keep that URL through sampling, including when the lower layer supplies it.
fn simple_image<G, U, C, P, R>(image: &Image<G, U, C, P, R>) -> bool {
    matches!(image, Image::None | Image::Url(_))
}

fn animate(from: &AnimationValue, to: &AnimationValue, procedure: Procedure) -> Result<AnimationValue, ()> {
    use style::values::generics::{ClipRect, ClipRectOrAuto::Rect};

    // Stylo rejects even matching auto edges during composition for SMIL.
    // Web Animations keeps those edges; a mismatch still fails the whole rect.
    if matches!(procedure, Procedure::Add | Procedure::Accumulate { .. }) &&
        let (AnimationValue::Clip(Rect(a)), AnimationValue::Clip(Rect(b))) = (from, to)
    {
        return Ok(AnimationValue::Clip(Rect(ClipRect {
            top: a.top.animate(&b.top, procedure)?,
            right: a.right.animate(&b.right, procedure)?,
            bottom: a.bottom.animate(&b.bottom, procedure)?,
            left: a.left.animate(&b.left, procedure)?,
        })));
    }
    // Stylo's 2D decomposition accepts singular matrices. Failure applies to
    // the whole transform list, except for addition which only concatenates.
    if procedure != Procedure::Add &&
        let (AnimationValue::Transform(a), AnimationValue::Transform(b)) = (from, to) &&
        a.0.iter().chain(&*b.0).any(|op| match op {
            TransformOperation::Matrix(m) => m.a * m.d == m.b * m.c,
            TransformOperation::Matrix3D(m) => m.determinant() == 0.0,
            _ => false,
        })
    {
        return Err(());
    }
    from.animate(to, procedure)
}

fn border_length_percentage(id: LonghandId) -> bool {
    matches!(id,
        LonghandId::BorderImageWidth |
        LonghandId::BorderTopLeftRadius | LonghandId::BorderTopRightRadius |
        LonghandId::BorderBottomLeftRadius | LonghandId::BorderBottomRightRadius
    )
}

fn border_or_outline_geometry(id: LonghandId) -> bool {
    border_length_percentage(id) || matches!(id,
        LonghandId::BorderTopWidth | LonghandId::BorderRightWidth |
        LonghandId::BorderBottomWidth | LonghandId::BorderLeftWidth |
        LonghandId::BorderImageSlice | LonghandId::BorderImageOutset |
        LonghandId::BorderSpacing | LonghandId::OutlineWidth | LonghandId::OutlineOffset
    )
}

fn absolute(value: &Length) -> bool {
    value.to_computed_pixel_length_without_context().is_ok_and(f32::is_finite)
}

fn independent_shadow(shadow: &SimpleShadow) -> bool {
    absolute(&shadow.horizontal) && absolute(&shadow.vertical) &&
        shadow.blur.as_ref().is_none_or(|b| absolute(&b.0)) &&
        shadow.color.as_ref().is_none_or(|c| c.to_computed_color(None).is_ok())
}

fn renderable(value: AnimationValue) -> Option<AnimationValue> {
    match &value {
        AnimationValue::Opacity(number) if !number.is_finite() => None,
        // Servo cannot render unresolved matrix interpolation operations.
        AnimationValue::Transform(list)
            if list.0.iter().any(|op| {
                matches!(
                    op,
                    TransformOperation::InterpolateMatrix { .. }
                        | TransformOperation::AccumulateMatrix { .. }
                )
            }) => None,
        _ => Some(value),
    }
}

fn independent(value: &LengthPercentage) -> bool {
    let supported = |node: &CalcNode| match node {
        CalcNode::Leaf(Leaf::Percentage(_)) => true,
        CalcNode::Leaf(Leaf::Length(length)) => {
            let unit = length.length_unit();
            unit.is_absolute() || unit.is_viewport_percentage()
        },
        _ => false,
    };
    match value {
        LengthPercentage::Percentage(_) => true,
        LengthPercentage::Length(length) => supported(&CalcNode::Leaf(Leaf::Length(*length))),
        LengthPercentage::Calc(calc) => match &calc.0.node {
            CalcNode::Sum(terms) => terms.iter().all(supported),
            node => supported(node),
        },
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
    base_style: impl FnOnce() -> ServoArc<ComputedValues>,
) -> Option<ServoArc<Locked<PropertyDeclarationBlock>>> {
    let base_style = std::cell::LazyCell::new(base_style);
    for effect in effects {
        effect.apply(shared, parent, &mut values, &|| &base_style, None);
    }
    if values.is_empty() {
        return None;
    }
    let block = PropertyDeclarationBlock::from_animation_value_map(&values);
    Some(ServoArc::new(author.wrap(block)))
}
