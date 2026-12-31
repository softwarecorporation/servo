/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Inline SVG has one replaced box. CSSOM needs the geometry of the live shape,
//! even for transparent fill, before an image has loaded or been rasterized.

use app_units::{Au, MAX_AU};
use euclid::{Point2D, Rect, Size2D, Transform2D};
use kurbo::Affine;
use layout_api::{
    BoxAreaType, DangerousStyleElement, LayoutElement, LayoutElementType, LayoutNode,
    LayoutNodeType,
};
use script::layout_dom::{ServoLayoutElement, ServoLayoutNode};
use selectors::Element as _;
use style::computed_values::object_fit::T as ObjectFit;
use style::computed_values::pointer_events::T as PointerEvents;
use style::computed_values::visibility::T as Visibility;
use style::context::SharedStyleContext;
use style::dom::{OpaqueNode, TElement};
use style::properties::{ComputedValues, LonghandId, PropertyDeclarationId};
use style::values::computed::basic_shape::ClipPath;
use style_traits::CSSPixel;
use web_atoms::{local_name, ns};
use webrender_api::units::{LayoutPixel, LayoutPoint};

use super::root_transform_for_fragments;
use crate::display_list::StackingContextTree;
use crate::dom::NodeExt;
use crate::layout_impl::LayoutThread;

// Stylo handles the cascade, but Servo does not parse SVG pointer-events:all.
// Recognize only simple class rules affecting interaction, and remember any
// possible re-enablers. Never infer a miss from inherited none in their scope.
fn interaction_sheet(node: ServoLayoutNode<'_>) -> Option<Vec<String>> {
    let mut children = node.dom_children();
    let text = children.next()?;
    if text.type_id() != Some(LayoutNodeType::Text) || children.next().is_some() {
        return None;
    }
    let css = text.text_content();
    if css.len() > 8192 {
        return None;
    }
    let mut rest = css.trim_ascii();
    let mut enabled = Vec::new();
    while !rest.is_empty() {
        let (selector, body) = rest.split_once('{')?;
        let class = selector.trim_ascii().strip_prefix('.')?;
        if class.is_empty() ||
            !class
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return None;
        }
        let (body, tail) = body.split_once('}')?;
        for declaration in body
            .split(';')
            .map(str::trim_ascii)
            .filter(|s| !s.is_empty())
        {
            let (name, value) = declaration.split_once(':')?;
            match (name.trim_ascii(), value.trim_ascii()) {
                ("pointer-events", "all") if enabled.len() < 64 => enabled.push(class.to_owned()),
                ("pointer-events", "none" | "auto") => {},
                ("cursor", v) if v.bytes().all(|b| b.is_ascii_alphabetic() || b == b'-') => {},
                _ => return None,
            }
        }
        rest = tail.trim_ascii();
    }
    Some(enabled)
}

// Only enter groups whose paint can be reduced to their children's fills.
// A stroke can cover a point outside the fill, and an effect can move pixels.
fn simple_paint(element: ServoLayoutElement<'_>, allow_clip: bool) -> bool {
    [
        "clip-path",
        "mask",
        "filter",
        "stroke",
        "marker",
        "marker-start",
        "marker-mid",
        "marker-end",
        "transform-origin",
    ]
    .iter()
    .all(|name| element.attribute(&ns!(), &(*name).into()).is_none()) &&
        element
            .attribute_as_str(&ns!(), &local_name!("style"))
            .is_none_or(|css| {
                css.split(';')
                    .map(str::trim_ascii)
                    .filter(|s| !s.is_empty())
                    .all(|decl| {
                        let Some((name, value)) = decl.split_once(':') else {
                            return false;
                        };
                        match (name.trim_ascii(), value.trim_ascii()) {
                            ("opacity", v) => v.parse::<f32>().is_ok_and(f32::is_finite),
                            // A clip only removes pixels. Traverse an inert group for
                            // blockers, but never promote a rectangle through its clip.
                            ("clip-path", v) if allow_clip => v
                                .strip_prefix("url(")
                                .and_then(|v| v.strip_suffix(')'))
                                .and_then(|v| v.trim_matches(['\'', '"']).strip_prefix('#'))
                                .is_some_and(|id| {
                                    !id.is_empty() &&
                                        id.bytes().all(|b| {
                                            b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
                                        })
                                }),
                            ("position", "absolute" | "relative") => {
                                element.local_name() == &local_name!("svg")
                            },
                            ("z-index", v) => {
                                element.local_name() == &local_name!("svg") &&
                                    v.parse::<i32>().is_ok()
                            },
                            _ => false,
                        }
                    })
            }) &&
        element
            .attribute_as_str(&ns!(), &"pointer-events".into())
            .is_none_or(|v| matches!(v.trim_ascii(), "auto" | "visiblePainted")) &&
        element
            .attribute_as_str(&ns!(), &"fill".into())
            .is_none_or(|v| !v.trim_ascii().eq_ignore_ascii_case("none") && !v.contains('('))
}

pub(crate) fn hits(
    layout: &LayoutThread,
    tree: &StackingContextTree,
    context: &SharedStyleContext,
    root: ServoLayoutNode<'_>,
    point: LayoutPoint,
    cache: &dyn net_traits::image_cache::ImageCache,
) -> Vec<OpaqueNode> {
    if !root.as_element().is_some_and(|e| simple_paint(e, false)) {
        return Vec::new();
    }
    // Embedded styles affect the entire image. Servo also appends referenced
    // clones at serialization time. Neither respects a local sibling barrier.
    // Inspect even definitions and descendants of unsupported elements.
    let mut budget = 4096;
    let mut sheet = None;
    let mut labels = 0;
    let mut pending = vec![(root, 0)];
    while let Some((node, depth)) = pending.pop() {
        let in_text = node
            .as_element()
            .is_some_and(|e| matches!(*e.local_name(), local_name!("text") | local_name!("tspan")));
        for child in node.dom_children() {
            if budget == 0 || depth >= 64 {
                return Vec::new();
            }
            budget -= 1;
            if let Some(element) = child.as_element() {
                if in_text && element.local_name() != &local_name!("tspan") {
                    return Vec::new();
                }
                match *element.local_name() {
                    local_name!("use") => return Vec::new(),
                    local_name!("style") => {
                        if depth != 0 || sheet.is_some() {
                            return Vec::new();
                        }
                        sheet = interaction_sheet(child);
                        if sheet.is_none() {
                            return Vec::new();
                        }
                    },
                    local_name!("text") if child.dom_children().next().is_some() => labels += 1,
                    _ => {},
                }
                pending.push((child, depth + 1));
            }
        }
    }

    // resvg paints children in order. Visit them in reverse and stop the
    // entire walk, not just the current group, at the first unknown layer.
    let mut hits = Vec::new();
    let mut text_miss = None;
    let enables = |element: ServoLayoutElement<'_>| {
        sheet.as_ref().is_some_and(|classes| {
            element
                .attribute_as_str(&ns!(), &local_name!("class"))
                .is_some_and(|value| {
                    value
                        .split_ascii_whitespace()
                        .any(|name| classes.iter().any(|c| c.eq_ignore_ascii_case(name)))
                })
        })
    };
    let root_all = root.as_element().is_some_and(enables);
    let mut layers: Vec<_> = root.dom_children().map(|n| (n, root_all)).collect();
    while let Some((node, inherited_all)) = layers.pop() {
        let Some(element) = node.as_element() else {
            continue;
        };
        let may_enable = inherited_all || enables(element);
        let disabled = element.style_data().is_some_and(|data| {
            data.element_data
                .borrow()
                .styles
                .get_primary()
                .is_some_and(|style| style.get_inherited_ui().pointer_events == PointerEvents::None)
        });
        match *element.local_name() {
            local_name!("defs") | local_name!("title") | local_name!("desc") | local_name!("style") => {},
            local_name!("g") | local_name!("a") if simple_paint(element, disabled) => {
                // Servo does not cascade the SVG pointer-events attribute.
                // Either value admitted by simple_paint can restore hits.
                let may_enable = may_enable ||
                    element.attribute(&ns!(), &"pointer-events".into()).is_some();
                layers.extend(node.dom_children().map(|n| (n, may_enable)));
            },
            local_name!("text") if sheet.is_some() => {
                // Only the renderer knows glyph positions. Query the current
                // tree once, in canvas pixels, even for multiple label groups.
                let clear = text_miss.get_or_insert_with(|| {
                    root.query_fragments(None, |fragments| {
                        let [fragment] = fragments else { return None };
                        let image = root.svg_data()?.source?.ok()?;
                        let outer = root_transform_for_fragments(&tree.paint_info.scroll_tree, fragments)?;
                        let p = outer.to_transform().cast::<f64>().inverse()?.transform_point2d(point.cast())?;
                        let rect = fragment.cumulative_box_area_rect(BoxAreaType::Content, layout.into())?;
                        if rect.size.width.to_f64_px() != f64::from(image.metadata.width) ||
                            rect.size.height.to_f64_px() != f64::from(image.metadata.height)
                        {
                            return None;
                        }
                        Some(cache.inline_svg_text_misses(image.id, labels,
                            p.x - rect.origin.x.to_f64_px(), p.y - rect.origin.y.to_f64_px()))
                    }).unwrap_or(false)
                });
                if !*clear {
                    break;
                }
            },
            local_name!("rect") | local_name!("path") | local_name!("line") |
            local_name!("circle") | local_name!("ellipse") | local_name!("polygon") |
            local_name!("polyline") if disabled && !may_enable &&
                !node.dom_children().any(|n| n.as_element().is_some()) &&
                element.attribute(&ns!(), &"pointer-events".into()).is_none() &&
                element.attribute_as_str(&ns!(), &local_name!("style")).is_none_or(|s| {
                    !s.contains('\\') && !s.to_ascii_lowercase().contains("pointer-events") ||
                        s.trim_ascii().trim_end_matches(';').replace(' ', "") == "pointer-events:none"
                }) => {
                continue;
            },
            local_name!("rect") => match client_rect(layout, tree, context, node, Some(point)) {
                Some((_, true)) if disabled => break,
                Some((_, true)) => hits.push(node.opaque()),
                Some((_, false)) => {},
                None => break,
            },
            _ => break,
        }
    }
    hits
}

// None means unknown coverage. Only a proven miss may expose a lower layer.
#[expect(unsafe_code)]
pub(crate) fn client_rect(
    layout: &LayoutThread,
    tree: &StackingContextTree,
    context: &SharedStyleContext,
    node: ServoLayoutNode<'_>,
    hit: Option<LayoutPoint>,
) -> Option<(Rect<Au, CSSPixel>, bool)> {
    let rect = node.as_element()?;
    let line = hit.is_none() && rect.local_name() == &local_name!("line");
    if (!line && rect.local_name() != &local_name!("rect")) || !node.is_connected() {
        return None;
    }
    // SAFETY: this synchronous CSSOM query runs on the script thread after
    // traversal. No layout workers are running and no DOM handle escapes.
    let mut current = unsafe { rect.dangerous_style_element() };

    let mut transform = Affine::IDENTITY;
    let mut paint_steps =
        smallvec::SmallVec::<[Transform2D<f32, LayoutPixel, LayoutPixel>; 4]>::new();
    let root = loop {
        let element = current.layout_element();
        let parent = current.parent_element()?;
        if !current.is_svg_element() ||
            current.traversal_parent() != Some(parent) ||
            current.has_animations(context) ||
            !unconditional(element)
        {
            return None;
        }
        let direct = parent.layout_element().type_id() ==
            Some(LayoutNodeType::Element(LayoutElementType::SVGSVGElement));
        // A normal layout flush styles visible descendants. Missing styles
        // below display:none must not be replaced by attribute geometry.
        let style = current.borrow_data()?.styles.get_primary().cloned()?;
        if hit.is_some() {
            if !simple_paint(element, false) {
                return None;
            }
            if element == rect &&
                (element
                    .as_node()
                    .dom_children()
                    .any(|n| n.as_element().is_some()) ||
                    ["rx", "ry"]
                        .iter()
                        .any(|name| element.attribute(&ns!(), &(*name).into()).is_some()))
            {
                return None;
            }
            if style.get_svg().clip_path != ClipPath::None ||
                style.get_inherited_box().visibility != Visibility::Visible ||
                element.attribute(&ns!(), &"visibility".into()).is_some()
            {
                return None;
            }
        }
        if !attribute_geometry(context, &style, !line && element == rect) ||
            element
                .attribute(&ns!(), &local_name!("transform-origin"))
                .is_some()
        {
            return None;
        }
        if let Some(value) = element.attribute_as_str(&ns!(), &local_name!("transform")) {
            let mut next = transform_list(value)?;
            if hit.is_some() {
                // usvg narrows each transform to f32 and can replace a degenerate
                // scale with identity. Never use such a transform to prove a miss.
                let coeffs = next.as_coeffs().map(|n| n as f32);
                let [a, b, c, d, _, _] = coeffs;
                let determinant = a * d - b * c;
                if !coeffs.iter().all(|v| v.is_finite()) ||
                    a.hypot(c) <= f32::EPSILON ||
                    b.hypot(d) <= f32::EPSILON ||
                    !determinant.is_finite() ||
                    determinant.abs() <= f32::EPSILON
                {
                    return None;
                }
                paint_steps.push(Transform2D::from_array(coeffs));
                next = Affine::new(coeffs.map(f64::from));
            }
            transform = next * transform;
        }
        if direct {
            break parent.layout_element();
        }
        // No geometry for definitions, instances, conditional branches or
        // foreign content. A nested viewport must itself have a replaced box.
        if !matches!(
            *parent.layout_element().local_name(),
            local_name!("g") | local_name!("a")
        ) {
            return None;
        }
        current = parent;
    };
    if !unconditional(root) || root.attribute(&ns!(), &local_name!("transform")).is_some() {
        return None;
    }

    root.as_node().query_fragments(None, |fragments| {
        let [fragment] = fragments else { return None };
        let root_box = fragment.retrieve_box_fragment()?;
        if !root_box.is_replaced() || root_box.style().effective_zoom.value() != 1.0 {
            return None;
        }
        let content = fragment.cumulative_box_area_rect(BoxAreaType::Content, layout.into())?;
        if hit.is_some() {
            // resvg resolves the viewBox in the serialized image's own viewport.
            // CSS resizing or object fitting can change that mapping.
            let position = root_box.style().clone_object_position();
            if root_box.style().clone_object_fit() != ObjectFit::Fill ||
                position.horizontal.to_used_value(Au(0)) != Au(0) ||
                position.vertical.to_used_value(Au(0)) != Au(0) ||
                root_box.style().get_svg().clip_path != ClipPath::None ||
                root.attribute(&ns!(), &"visibility".into()).is_some()
            {
                return None;
            }
            for (name, size) in [
                (local_name!("width"), content.size.width),
                (local_name!("height"), content.size.height),
            ] {
                let dimension = root.attribute_as_str(&ns!(), &name)?;
                if dimension.trim_ascii().ends_with('%') ||
                    size.to_f64_px().fract() != 0.0 ||
                    length(dimension, 0.0)? != size.to_f64_px()
                {
                    return None;
                }
            }
        }
        let outer = root_transform_for_fragments(&tree.paint_info.scroll_tree, fragments)?;
        let (view, width, height) = viewport(
            content.size.width.to_f64_px(),
            content.size.height.to_f64_px(),
            root.attribute_as_str(&ns!(), &local_name!("viewBox")),
            root.attribute_as_str(&ns!(), &local_name!("preserveAspectRatio")),
        )?;
        let measure = |name, axis| {
            let value = rect.attribute_as_str(&ns!(), &name).unwrap_or("0");
            if hit.is_some() && value.trim_ascii().ends_with('%') {
                return None;
            }
            length(value, axis)
        };
        let shape = if line {
            // The SVG object bounding box excludes the stroke. A horizontal or
            // vertical line still has a position even when one extent is zero.
            Rect::from_points([
                Point2D::new(measure("x1".into(), width)?, measure("y1".into(), height)?),
                Point2D::new(measure("x2".into(), width)?, measure("y2".into(), height)?),
            ])
        } else {
            Rect::new(
                Point2D::new(
                    measure(local_name!("x"), width)?,
                    measure(local_name!("y"), height)?,
                ),
                Size2D::new(
                    measure(local_name!("width"), width)?,
                    measure(local_name!("height"), height)?,
                ),
            )
        };
        let origin =
            Affine::translate((content.origin.x.to_f64_px(), content.origin.y.to_f64_px()));
        let svg = origin * view * transform;
        if (!line && shape.is_empty()) || !shape.max().is_finite() || !svg.is_finite() {
            return None;
        }
        // Only take an axis-aligned envelope *after* applying every transform.
        // The spatial tree already includes ancestor scrolling and CSS transforms.
        let matrix = Transform2D::<f64, LayoutPixel, LayoutPixel>::from_array(svg.as_coeffs())
            .to_3d()
            .then(&outer.to_transform().cast::<f64>());
        // This fallback describes affine rectangles only. Projecting the four
        // corners through perspective can cross the camera plane.
        let determinant = matrix.determinant();
        if !matrix.is_2d() || !determinant.is_finite() || determinant == 0.0 {
            return None;
        }
        let covered = if let Some(point) = hit {
            let point = point.cast::<f64>();
            let local = matrix.inverse()?.transform_point2d(point)?;
            let in_root = outer
                .to_transform()
                .cast::<f64>()
                .inverse()?
                .transform_point2d(point)?;
            if !local.is_finite() || !in_root.is_finite() {
                return None;
            }
            // usvg narrows each length before tiny-skia adds the far edges.
            // A translation can bring that rounding error into the viewport.
            let painted = shape.cast::<f32>().to_box2d();
            let inside = shape.contains(local);
            if !painted.is_finite() ||
                painted.is_empty() ||
                painted.cast::<f64>().contains(local) != inside
            {
                return None;
            }
            // resvg composes groups from the viewport inward, rounding after
            // each step. Compare the final edges too, but never substitute an
            // axis-aligned envelope for a rotated or skewed rectangle.
            if !paint_steps.is_empty() &&
                paint_steps
                    .iter()
                    .all(|m| m.m12 == 0.0 && m.m21 == 0.0 && m.m11 > 0.0 && m.m22 > 0.0)
            {
                let viewport = Transform2D::<f32, LayoutPixel, LayoutPixel>::from_array(
                    view.as_coeffs().map(|v| v as f32),
                );
                let raster = paint_steps
                    .iter()
                    .rev()
                    .fold(viewport, |parent, step| step.then(&parent));
                let edges = raster.outer_transformed_box(&painted).cast::<f64>();
                let canvas = Point2D::new(
                    in_root.x - content.origin.x.to_f64_px(),
                    in_root.y - content.origin.y.to_f64_px(),
                );
                if !edges.is_finite() || edges.is_empty() || edges.contains(canvas) != inside {
                    return None;
                }
            }
            inside && content.contains(in_root.map(Au::from_f64_px).cast_unit())
        } else {
            false
        };
        let bounds = matrix.outer_transformed_rect(&shape)?;
        let [x, y] = bounds.origin.to_array();
        let [w, h] = bounds.size.to_array();
        if ![x, y, w, h]
            .into_iter()
            .all(|n| n.abs() <= MAX_AU.to_f64_px())
        {
            return None;
        }
        let bounds = Rect::new(
            Point2D::new(Au::from_f64_px(x), Au::from_f64_px(y)),
            Size2D::new(Au::from_f64_px(w), Au::from_f64_px(h)),
        );
        Some((bounds, covered))
    })
}

fn unconditional(element: ServoLayoutElement<'_>) -> bool {
    [
        local_name!("requiredFeatures"),
        local_name!("requiredExtensions"),
        local_name!("systemLanguage"),
    ]
    .iter()
    .all(|name| element.attribute(&ns!(), name).is_none()) &&
        element
            .attribute_as_str(&ns!(), &local_name!("display"))
            .is_none_or(|value| matches!(value.trim_ascii(), "inline" | "block"))
}

fn attribute_geometry(context: &SharedStyleContext, style: &ComputedValues, rect: bool) -> bool {
    if style.get_box().display.is_none() ||
        style.is_display_contents() ||
        style.get_ui().specifies_animations() ||
        style.effective_zoom.value() != 1.0
    {
        return false;
    }
    for rule in style
        .rules
        .iter()
        .flat_map(|path| path.self_and_ancestors())
    {
        let Some(source) = rule.style_source() else {
            continue;
        };
        let level = rule.cascade_level();
        let declarations = source.read(level.guard(&context.guards));
        let has = |id| declarations.contains(PropertyDeclarationId::Longhand(id));
        if has(LonghandId::Transform) ||
            has(LonghandId::TransformOrigin) ||
            has(LonghandId::Scale) ||
            has(LonghandId::Translate) ||
            has(LonghandId::Rotate) ||
            has(LonghandId::Perspective) ||
            has(LonghandId::OffsetPath) ||
            (rect &&
                (has(LonghandId::Width) ||
                    has(LonghandId::Height) ||
                    has(LonghandId::InlineSize) ||
                    has(LonghandId::BlockSize)))
        {
            return false;
        }
    }
    true
}

fn length(value: &str, axis: f64) -> Option<f64> {
    let value = value.trim_ascii();
    let n = match value.strip_suffix('%') {
        Some(p) => p.parse::<f64>().ok()? / 100.0 * axis,
        None => value
            .strip_suffix("px")
            .unwrap_or(value)
            .parse::<f64>()
            .ok()?,
    };
    n.is_finite().then_some(n)
}

// SVG's comma-wsp separators allow either commas or whitespace, not empty
// arguments. An array bounds the work space even for a malformed long list.
fn numbers<'a>(input: &str, out: &'a mut [f64]) -> Option<&'a [f64]> {
    let mut count = 0;
    for part in input.split(',') {
        if part.trim_ascii().is_empty() {
            return None;
        }
        for word in part.split_ascii_whitespace() {
            let n = word.parse::<f64>().ok()?;
            *out.get_mut(count)? = n.is_finite().then_some(n)?;
            count += 1;
        }
    }
    Some(&out[..count])
}

fn transform_list(input: &str) -> Option<Affine> {
    let mut rest = input.trim_ascii();
    let mut result = Affine::IDENTITY;
    while !rest.is_empty() {
        let (name, tail) = rest.split_once('(')?;
        let (body, tail) = tail.split_once(')')?;
        let mut values = [0.0; 6];
        result *= match (name.trim_ascii_end(), numbers(body, &mut values)?) {
            ("matrix", &[a, b, c, d, e, f]) => Affine::new([a, b, c, d, e, f]),
            ("translate", &[x]) => Affine::translate((x, 0.0)),
            ("translate", &[x, y]) => Affine::translate((x, y)),
            ("scale", &[s]) => Affine::scale(s),
            ("scale", &[x, y]) => Affine::scale_non_uniform(x, y),
            ("rotate", &[a]) => Affine::rotate(a.to_radians()),
            ("rotate", &[a, x, y]) => Affine::rotate_about(a.to_radians(), (x, y)),
            ("skewX", &[a]) if a.rem_euclid(180.0) != 90.0 => {
                Affine::skew(a.to_radians().tan(), 0.0)
            },
            ("skewY", &[a]) if a.rem_euclid(180.0) != 90.0 => {
                Affine::skew(0.0, a.to_radians().tan())
            },
            _ => return None,
        };
        rest = tail.trim_ascii_start();
        if let Some(after_comma) = rest.strip_prefix(',') {
            rest = after_comma.trim_ascii_start();
            if rest.is_empty() {
                return None;
            }
        }
    }
    Some(result)
}

/// <https://svgwg.org/svg2-draft/coords.html#ComputingAViewportsTransform>
fn viewport(
    width: f64,
    height: f64,
    view_box: Option<&str>,
    preserve: Option<&str>,
) -> Option<(Affine, f64, f64)> {
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    let Some(view_box) = view_box else {
        return Some((Affine::IDENTITY, width, height));
    };
    let mut values = [0.0; 4];
    let &[x, y, w, h] = numbers(view_box, &mut values)? else {
        return None;
    };
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let mut tokens = preserve.unwrap_or("xMidYMid meet").split_ascii_whitespace();
    let align = tokens.next()?;
    let sx = width / w;
    let sy = height / h;
    let scale = match tokens.next() {
        None | Some("meet") => sx.min(sy),
        Some("slice") => sx.max(sy),
        _ => return None,
    };
    if tokens.next().is_some() {
        return None;
    }
    let map = if align == "none" {
        Affine::scale_non_uniform(sx, sy)
    } else {
        let (ax, ay) = align.strip_prefix('x')?.split_once('Y')?;
        let factor = |value: &str| match value {
            "Min" => Some(0.0),
            "Mid" => Some(0.5),
            "Max" => Some(1.0),
            _ => None,
        };
        Affine::translate((
            (width - w * scale) * factor(ax)?,
            (height - h * scale) * factor(ay)?,
        )) * Affine::scale(scale)
    };
    Some((map * Affine::translate((-x, -y)), w, h))
}
