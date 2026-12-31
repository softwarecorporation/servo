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
use style::context::SharedStyleContext;
use style::dom::TElement;
use style::properties::{ComputedValues, LonghandId, PropertyDeclarationId};
use style_traits::CSSPixel;
use web_atoms::{local_name, ns};
use webrender_api::units::LayoutPixel;

use super::root_transform_for_fragments;
use crate::display_list::StackingContextTree;
use crate::dom::NodeExt;
use crate::layout_impl::LayoutThread;

#[expect(unsafe_code)]
pub(crate) fn client_rect(
    layout: &LayoutThread,
    tree: &StackingContextTree,
    context: &SharedStyleContext,
    node: ServoLayoutNode<'_>,
) -> Option<Rect<Au, CSSPixel>> {
    let rect = node.as_element()?;
    if rect.local_name() != &local_name!("rect") || !node.is_connected() {
        return None;
    }
    // SAFETY: this synchronous CSSOM query runs on the script thread after
    // traversal. No layout workers are running and no DOM handle escapes.
    let mut current = unsafe { rect.dangerous_style_element() };

    let mut transform = Affine::IDENTITY;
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
        if !attribute_geometry(context, &style, element == rect) ||
            element
                .attribute(&ns!(), &local_name!("transform-origin"))
                .is_some()
        {
            return None;
        }
        if let Some(value) = element.attribute_as_str(&ns!(), &local_name!("transform")) {
            transform = transform_list(value)? * transform;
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
        let outer = root_transform_for_fragments(&tree.paint_info.scroll_tree, fragments)?;
        let (view, width, height) = viewport(
            content.size.width.to_f64_px(),
            content.size.height.to_f64_px(),
            root.attribute_as_str(&ns!(), &local_name!("viewBox")),
            root.attribute_as_str(&ns!(), &local_name!("preserveAspectRatio")),
        )?;
        let measure =
            |name, axis| length(rect.attribute_as_str(&ns!(), &name).unwrap_or("0"), axis);
        let shape = Rect::new(
            Point2D::new(
                measure(local_name!("x"), width)?,
                measure(local_name!("y"), height)?,
            ),
            Size2D::new(
                measure(local_name!("width"), width)?,
                measure(local_name!("height"), height)?,
            ),
        );
        let origin =
            Affine::translate((content.origin.x.to_f64_px(), content.origin.y.to_f64_px()));
        let svg = origin * view * transform;
        if shape.is_empty() || !shape.max().is_finite() || !svg.is_finite() {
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
        let bounds = matrix.outer_transformed_rect(&shape)?;
        let [x, y] = bounds.origin.to_array();
        let [w, h] = bounds.size.to_array();
        if ![x, y, w, h]
            .into_iter()
            .all(|n| n.abs() <= MAX_AU.to_f64_px())
        {
            return None;
        }
        Some(Rect::new(
            Point2D::new(Au::from_f64_px(x), Au::from_f64_px(y)),
            Size2D::new(Au::from_f64_px(w), Au::from_f64_px(h)),
        ))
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
