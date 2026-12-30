/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use cssparser::{Parser, ParserInput};
use dom_struct::dom_struct;
use js::context::JSContext;
use js::gc::HandleObject;
use layout_api::{BoxAreaType, ScrollContainerQueryFlags};
use script_bindings::inheritance::Castable;
use script_bindings::num::Finite;
use script_bindings::reflector::reflect_dom_object_with_proto_and_cx;
use script_bindings::root::{Dom, DomRoot};
use style::parser::Parse;
use style::properties::StyleBuilder;
use style::rule_cache::RuleCacheConditions;
use style::stylesheets::container_rule::ContainerSizeQuery;
use style::stylesheets::{CssRuleType, UrlExtraData};
use style::values::computed::{Context, Length, ToComputedValue};
use style::values::specified::{LengthPercentage, ViewTimelineInset};
use style::values::specified::animation::{AnimationRangeEnd, AnimationRangeStart, AnimationRangeValue, TimelineRangeName};
use style_traits::ParsingMode;

use crate::css::parser_context_for_document;
use crate::dom::bindings::codegen::Bindings::CSSBinding::CSSMethods;
use crate::dom::bindings::codegen::Bindings::CSSStyleValueBinding::CSSStyleValueMethods;
use crate::dom::bindings::codegen::Bindings::DocumentBinding::DocumentMethods;
use crate::dom::bindings::codegen::Bindings::ScrollTimelineBinding::{
    ScrollAxis, ScrollTimelineMethods,
};
use crate::dom::bindings::codegen::Bindings::ViewTimelineBinding::{
    ViewTimelineMethods, ViewTimelineOptions,
};
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::codegen::UnionTypes::StringOrStringSequence;
use crate::dom::bindings::codegen::UnionTypes::StringOrTimelineRangeOffsetOrCSSNumericValue as Boundary;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::css::css::CSS;
use crate::dom::scrolling_box::{ScrollingBox, ScrollingBoxSource};
use crate::dom::types::{CSSNumericValue, CSSStyleValue, Element, Node, ScrollTimeline, Window};

/// <https://drafts.csswg.org/scroll-animations-1/#viewtimeline-interface>
#[dom_struct]
pub(crate) struct ViewTimeline {
    scroll_timeline: ScrollTimeline,
    subject: Option<Dom<Element>>,
    #[no_trace]
    #[ignore_malloc_size_of = "Stylo specified inset"]
    inset: ViewTimelineInset,
}

/// Keep the attachment boundaries specified on the animation, not its shared effect.
pub(crate) struct AttachmentRange {
    start: AnimationRangeStart,
    end: AnimationRangeEnd,
}

impl AttachmentRange {
    pub(super) fn boundary(&self, start: bool) -> &AnimationRangeValue {
        if start { &self.start.0 } else { &self.end.0 }
    }

    pub(super) fn replace_boundary(&mut self, start: bool, parsed: Self) {
        if start {
            self.start = parsed.start;
        } else {
            self.end = parsed.end;
        }
    }

    // A plain scroll timeline can resolve percentages without a layout pass,
    // including when getComputedTiming is called before the first frame.
    pub(super) fn scroll_bounds(&self, sample: Option<(&Context, i32)>) -> (f64, f64) {
        let percent = |value: &AnimationRangeValue| {
            // Ignore the view range name, not its offset. A later ViewTimeline
            // still needs the original name to resolve its own bounds.
            let fraction = if let Some((context, distance)) = sample {
                let offset = value.lp.to_computed_value(context);
                offset.resolve(Length::new(distance as f32)).px() / distance as f32
            } else {
                match &value.lp {
                    LengthPercentage::Percentage(p) => p.get(),
                    LengthPercentage::Calc(calc) => calc.0.as_percentage()?.get(),
                    LengthPercentage::Length(_) => return None,
                }
            };
            fraction.is_finite().then(|| f64::from(fraction) * 100.)
        };
        (percent(&self.start.0).unwrap_or(0.), percent(&self.end.0).unwrap_or(100.))
    }

    pub(super) fn sample_lengths(&self, target: &Element, distance: i32) -> Option<(f64, f64)> {
        let needs_style = |value: &AnimationRangeValue| match &value.lp {
            LengthPercentage::Percentage(_) => false,
            LengthPercentage::Calc(calc) => calc.0.as_percentage().is_none(),
            LengthPercentage::Length(_) => true,
        };
        if !needs_style(&self.start.0) && !needs_style(&self.end.0) {
            return None;
        }
        // Resolve em on the animated element, not the timeline's scroll source.
        let style = target.style()?;
        let document = target.upcast::<Node>().owner_doc();
        let layout = document.window().layout();
        let builder = StyleBuilder::for_derived_style(layout.device(), None, &style, Some(&style));
        let mut conditions = RuleCacheConditions::default();
        let context = Context::new_for_animation(
            builder,
            document.quirks_mode(),
            &mut conditions,
            ContainerSizeQuery::none(),
        );
        Some(self.scroll_bounds(Some((&context, distance))))
    }

    pub(crate) fn parse(window: &Window, start: Option<Boundary>, end: Option<Boundary>) -> Fallible<Option<Box<Self>>> {
        if start.is_none() && end.is_none() {
            return Ok(None);
        }
        let text = |value: Option<Boundary>| match value {
            None => "normal".to_owned(),
            Some(Boundary::String(text)) => text.to_string(),
            Some(Boundary::CSSNumericValue(value)) => value.upcast::<CSSStyleValue>().Stringifier().to_string(),
            Some(Boundary::TimelineRangeOffset(dict)) => {
                let name = dict.rangeName.as_str();
                let name = if name == "none" { "" } else { name };
                match dict.offset {
                    Some(value) => format!("{name} {}", value.upcast::<CSSStyleValue>().Stringifier()),
                    None => name.to_owned(),
                }
            },
        };
        let document = window.Document();
        let url = UrlExtraData(document.base_url().get_arc());
        let context = parser_context_for_document(&document, CssRuleType::Style, ParsingMode::DEFAULT, &url);
        let start = text(start);
        let end = text(end);
        let mut a = ParserInput::new(&start);
        let mut b = ParserInput::new(&end);
        Ok(Some(Box::new(Self {
            start: Parser::new(&mut a).parse_entirely(|p| AnimationRangeStart::parse(&context, p))
                .map_err(|_| Error::Type(c"Invalid rangeStart".to_owned()))?,
            end: Parser::new(&mut b).parse_entirely(|p| AnimationRangeEnd::parse(&context, p))
                .map_err(|_| Error::Type(c"Invalid rangeEnd".to_owned()))?,
        })))
    }
}

// WebIDL names are case-sensitive, unlike CSS identifiers.
pub(super) fn named_range(name: &str) -> Option<TimelineRangeName> {
    match name {
        "cover" => Some(TimelineRangeName::Cover),
        "contain" => Some(TimelineRangeName::Contain),
        "entry" => Some(TimelineRangeName::Entry),
        "exit" => Some(TimelineRangeName::Exit),
        "entry-crossing" => Some(TimelineRangeName::EntryCrossing),
        "exit-crossing" => Some(TimelineRangeName::ExitCrossing),
        "scroll" => Some(TimelineRangeName::Scroll),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct CoverRange {
    start: f64,
    end: f64,
    position: f64,
    entry_end: f64,
    exit_start: f64,
    scroll_end: f64,
    attachment: (f64, f64),
}

impl CoverRange {
    // Each border edge crosses a scrollport edge either before or after the
    // sticky interval. Use the full available travel, not today's paint offset.
    fn apply_sticky(&mut self, frame: &paint_api::display_list::StickyNodeInfo,
                    vertical: bool, reverse: bool, extent: f64, leading: f64, size: f64) {
        let rect = frame.frame_rect;
        let (min, max, near, far, bounds) = if vertical {
            (rect.min.y, rect.max.y, frame.margins.top, frame.margins.bottom, &frame.vertical_offset_bounds)
        } else {
            (rect.min.x, rect.max.x, frame.margins.left, frame.margins.right, &frame.horizontal_offset_bounds)
        };
        let (min, max, near, far, before, after) = if reverse {
            (extent - f64::from(max), extent - f64::from(min), far, near, -bounds.max, -bounds.min)
        } else {
            (f64::from(min), f64::from(max), near, far, bounds.min, bounds.max)
        };
        let mut adjust = |pinned: f64, travel: f32, at_start: bool| {
            // A partially visible pinned subject lengthens entry or exit rather
            // than containment. Preserve the subject's offset inside its ancestor.
            let shift = |edge: f64, boundary: f64| {
                if (at_start && edge >= boundary) || (!at_start && edge <= boundary) {
                    f64::from(travel)
                } else {
                    0.
                }
            };
            self.start += shift(pinned, extent);
            self.entry_end += shift(pinned + size, extent);
            self.exit_start += shift(pinned, 0.);
            self.end += shift(pinned + size, 0.);
        };
        if let Some(inset) = near {
            adjust(f64::from(inset) + leading - min, after, true);
        }
        if let Some(inset) = far {
            adjust(extent - f64::from(inset) + leading - max, before, false);
        }
        self.attachment = (self.start, self.end);
    }

    pub(super) fn progress(&self) -> Option<f64> {
        let span = self.end - self.start;
        (span > 0.)
            .then(|| (self.position - self.start) * 100. / span)
            .filter(|p| p.is_finite())
    }

    pub(super) fn attachment_percent(&self) -> (f64, f64) {
        let percent = |edge| (edge - self.start) * 100. / (self.end - self.start);
        (percent(self.attachment.0), percent(self.attachment.1))
    }

    pub(super) fn aligned_boundary(&self, backwards: bool) -> bool {
        if backwards {
            self.attachment.0 <= 0.
        } else {
            self.attachment.1 >= self.scroll_end
        }
    }

    // Scrolling changes progress, not the positions of keyframes in the track.
    pub(super) fn geometry(self) -> Self {
        Self { position: 0., ..self }
    }

    fn bounds(&self, name: TimelineRangeName) -> (f64, f64) {
        use TimelineRangeName::*;
        // The two edge crossings swap order when the subject exceeds the port.
        let trailing = self.entry_end;
        let leading = self.exit_start;
        match name {
            Cover | None | Normal => (self.start, self.end),
            Contain => (trailing.min(leading), trailing.max(leading)),
            Entry => (self.start, trailing.min(leading)),
            Exit => (trailing.max(leading), self.end),
            EntryCrossing => (self.start, trailing),
            ExitCrossing => (leading, self.end),
            Scroll => (0., self.scroll_end),
        }
    }

    pub(super) fn range_progress(&self, progress: f64, name: TimelineRangeName) -> Option<f64> {
        if name == TimelineRangeName::Cover {
            return Some(progress);
        }
        // Recover the sampled position, not a new scroll offset read during rAF.
        let position = self.start + (self.end - self.start) * (progress / 100.);
        let (start, end) = self.bounds(name);
        let value = (position - start) * 100. / (end - start);
        value.is_finite().then_some(value)
    }

    pub(super) fn computed_offset(&self, name: TimelineRangeName, percent: f64) -> Option<f64> {
        let (start, end) = self.bounds(name);
        let (a, b) = self.attachment;
        let offset = (start - a + (end - start) * (percent / 100.)) / (b - a);
        offset.is_finite().then_some(offset)
    }
}

impl ViewTimeline {
    // Resolve the anonymous nearest scrollport from layout, not the DOM parent
    // chain. The containing block and even the existence of a box can change.
    fn scrollport(&self) -> Option<(ScrollingBox, DomRoot<Element>)> {
        let subject = self.subject.as_deref()?;
        if !subject.upcast::<Node>().is_connected() {
            return None;
        }
        let port = subject.scrolling_box(ScrollContainerQueryFlags::empty())?;
        let source = match port.target() {
            ScrollingBoxSource::Element(element) => element.clone(),
            ScrollingBoxSource::Viewport(document) => document.GetScrollingElement()?,
        };
        Some((port, source))
    }

    pub(super) fn view_source(&self) -> Option<DomRoot<Element>> {
        self.scrollport().map(|(_, source)| source)
    }

    pub(super) fn cover(&self, attachment: Option<&AttachmentRange>, needs_scroll: bool) -> Option<CoverRange> {
        let (port, source) = self.scrollport()?;
        let subject = self.subject.as_deref()?;
        let node = subject.upcast::<Node>();
        // Measure in layout coordinates so animating a transform on the subject
        // or an intermediate ancestor cannot feed back into the timeline.
        let document = node.owner_doc();
        let layout = document.window().layout();
        let rect = layout.query_layout_box(node.to_trusted_node_address(), BoxAreaType::Border)?;
        let origin = if port.is_viewport() {
            Default::default()
        } else {
            layout.query_layout_box(port.node().to_trusted_node_address(), BoxAreaType::Padding)?.origin
        };
        drop(layout);
        let relative = rect.origin - origin;
        let mode = source.style()?.writing_mode;
        let vertical = match self.scroll_timeline.Axis() {
            ScrollAxis::Block => !mode.is_vertical(),
            ScrollAxis::Inline => mode.is_vertical(),
            ScrollAxis::X => false,
            ScrollAxis::Y => true,
        };
        let scroll = port.scroll_position();
        let (near, size, extent, position, reverse) = if vertical {
            (
                relative.y,
                rect.size.height,
                port.size().height,
                scroll.y,
                mode.is_vertical() && !mode.is_inline_tb(),
            )
        } else {
            (
                relative.x,
                rect.size.width,
                port.size().width,
                scroll.x,
                mode.is_vertical_rl() || (!mode.is_vertical() && !mode.is_bidi_ltr()),
            )
        };
        let size = size.to_f64_px();
        let position = f64::from(position.abs());
        let leading = if reverse {
            f64::from(extent) - near.to_f64_px() - size
        } else {
            near.to_f64_px()
        };
        let scroll_end = if needs_scroll || attachment.is_some_and(|a| {
            a.start.0.name == TimelineRangeName::Scroll || a.end.0.name == TimelineRangeName::Scroll
        }) {
            let content = port.content_size();
            let length = if vertical { content.height } else { content.width };
            f64::from((length - extent).max(0.))
        } else {
            0.
        };
        let style = subject.style()?;
        let layout = document.window().layout();
        let builder = StyleBuilder::for_derived_style(layout.device(), None, &style, Some(&style));
        let mut conditions = RuleCacheConditions::default();
        let context = Context::new_for_animation(
            builder,
            document.quirks_mode(),
            &mut conditions,
            ContainerSizeQuery::none(),
        );
        let inset = self.inset.to_computed_value(&context);
        // Servo does not yet implement scroll-padding, so auto resolves to zero.
        let resolve = |v: &style::values::computed::LengthPercentageOrAuto| {
            v.non_auto().map_or(0., |length| {
                f64::from(length.resolve(Length::new(extent)).px())
            })
        };
        let start = leading - f64::from(extent) + resolve(&inset.end);
        let end = leading + size - resolve(&inset.start);
        let mut cover = CoverRange {
            start,
            end,
            position,
            entry_end: start + size,
            exit_start: end - size,
            scroll_end,
            attachment: (start, end),
        };
        if let Some(frame) = layout.query_sticky_frame(node.to_trusted_node_address()) {
            cover.apply_sticky(&frame, vertical, reverse, f64::from(extent), leading, size);
        }
        if let Some(attachment) = attachment {
            let boundary = |value: &style::values::specified::animation::AnimationRangeValue| {
                let (a, b) = cover.bounds(value.name);
                let offset = value.lp.to_computed_value(&context);
                a + f64::from(offset.resolve(Length::new((b - a) as f32)).px())
            };
            cover.attachment = (boundary(&attachment.start.0), boundary(&attachment.end.0));
        }
        Some(cover)
    }

    fn pixels(&self, cx: &mut JSContext, value: f64) -> Option<DomRoot<CSSNumericValue>> {
        Some(DomRoot::upcast(CSS::Px(cx, self.global().as_window(), Finite::new(value)?)))
    }
}

impl ViewTimelineMethods<crate::DomTypeHolder> for ViewTimeline {
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        options: &ViewTimelineOptions,
    ) -> Fallible<DomRoot<Self>> {
        let invalid = || Error::Type(c"Invalid view timeline inset".to_owned());
        let text = match &options.inset {
            None => String::from("auto"),
            Some(StringOrStringSequence::String(text)) => text.str().to_string(),
            Some(StringOrStringSequence::StringSequence(values)) => match values.as_slice() {
                [] => String::from("auto"),
                [one] => one.str().to_string(),
                [a, b] => format!("{a} {b}"),
                _ => return Err(invalid()),
            },
        };
        let document = window.Document();
        let url = UrlExtraData(document.base_url().get_arc());
        let context =
            parser_context_for_document(&document, CssRuleType::Style, ParsingMode::DEFAULT, &url);
        let mut input = ParserInput::new(&text);
        let inset = Parser::new(&mut input)
            .parse_entirely(|parser| ViewTimelineInset::parse(&context, parser))
            .map_err(|_| invalid())?;
        let timeline = reflect_dom_object_with_proto_and_cx(
            Box::new(Self {
                scroll_timeline: ScrollTimeline::new_inherited(window, None, options.axis),
                subject: options.subject.as_deref().map(Dom::from_ref),
                inset,
            }),
            window,
            proto,
            cx,
        );
        if options.subject.is_some() {
            let scroll = timeline.upcast::<ScrollTimeline>();
            scroll.snapshot_progress();
            document.track_scroll_timeline(scroll);
        }
        Ok(timeline)
    }

    fn GetSubject(&self) -> Option<DomRoot<Element>> {
        self.subject.as_ref().map(Dom::as_rooted)
    }

    fn GetStartOffset(&self, cx: &mut JSContext) -> Option<DomRoot<CSSNumericValue>> {
        self.pixels(cx, self.cover(None, false)?.start)
    }

    fn GetEndOffset(&self, cx: &mut JSContext) -> Option<DomRoot<CSSNumericValue>> {
        self.pixels(cx, self.cover(None, false)?.end)
    }
}
