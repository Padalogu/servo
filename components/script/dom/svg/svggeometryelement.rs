/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use app_units::Au;
use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix, local_name, ns};
use js::context::JSContext;
use resvg::tiny_skia;
use script_bindings::num::Finite;
use servo_arc::Arc as ServoArc;
use servo_canvas_traits::canvas::{FillRule as CanvasFillRule, Path};
use style::properties::{ComputedValues, LonghandId};
use style::rule_tree::CascadeOrigin;
use style::values::computed::svg::{
    SVGStrokeDashArray, SVGWidth, StrokeLinecap as StyleLineCap, StrokeLinejoin as StyleLineJoin,
};
use style::values::computed::{
    DProperty, LengthPercentage, NonNegativeLengthPercentageOrAuto, Size,
};
use style::values::generics::basic_shape::FillRule as StyleFillRule;
use style::values::generics::svg::GenericSVGLength;
use style_traits::CssWriter;
use stylo_dom::ElementState;

use crate::dom::bindings::codegen::Bindings::DOMPointBinding::DOMPointInit;
use crate::dom::bindings::codegen::Bindings::SVGGeometryElementBinding::SVGGeometryElementMethods;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::document::Document;
use crate::dom::dompoint::DOMPoint;
use crate::dom::element::Element;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{Node, NodeTraits};
use crate::dom::svg::svganimatednumber::SVGAnimatedNumber;
use crate::dom::svg::svgcircleelement::SVGCircleElement;
use crate::dom::svg::svgelement::SVGElement;
use crate::dom::svg::svgellipseelement::SVGEllipseElement;
use crate::dom::svg::svggraphicselement::{SVGGraphicsElement, parse_view_box};
use crate::dom::svg::svglineelement::SVGLineElement;
use crate::dom::svg::svgpathelement::SVGPathElement;
use crate::dom::svg::svgpolygonelement::SVGPolygonElement;
use crate::dom::svg::svgpolylineelement::SVGPolylineElement;
use crate::dom::svg::svgrectelement::SVGRectElement;
use crate::dom::svg::svgsvgelement::{SVGSVGElement, has_matching_rule_declaration};
use crate::dom::svg::svgsymbolelement::SVGSymbolElement;
use crate::dom::svg::svgtransformlist::parse_transform_attribute;

const DEFAULT_SVG_VIEWPORT_WIDTH: f64 = 300.0;
const DEFAULT_SVG_VIEWPORT_HEIGHT: f64 = 150.0;

#[dom_struct]
pub(crate) struct SVGGeometryElement {
    svggraphicselement: SVGGraphicsElement,
    path_length: MutNullableDom<SVGAnimatedNumber>,
}

/// Look up a namespace-less SVG attribute preserving exact case first and
/// falling back to ASCII lowercase without triggering HTML-lowercase assertions.
fn get_svg_attr_ci(element: &Element, name: &LocalName) -> Option<String> {
    if let Some(value) = element.get_attribute_string_value_with_namespace(&ns!(), name) {
        return Some(value);
    }
    let lower = name.to_ascii_lowercase();
    if lower != *name {
        return element.get_attribute_string_value_with_namespace(&ns!(), &lower);
    }
    None
}

fn is_valid_css_number_syntax(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
        i += 1;
    }
    let int_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let has_int_digits = i > int_start;
    let has_frac_digits = if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let frac_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == frac_start {
            return false;
        }
        true
    } else {
        false
    };
    if !has_int_digits && !has_frac_digits {
        return false;
    }
    if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
        i += 1;
        if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
            i += 1;
        }
        let exp_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp_start {
            return false;
        }
    }
    i == bytes.len()
}

pub(crate) fn parse_svg_path_length_attr(element: &Element) -> Option<f64> {
    let raw = get_svg_attr_ci(element, &local_name!("pathLength"))?;
    let trimmed = raw.trim_ascii();
    if !is_valid_css_number_syntax(trimmed) {
        return None;
    }
    trimmed
        .parse::<f64>()
        .ok()
        .filter(|&v| v.is_finite() && v >= 0.0)
        .map(|v| if v == 0.0 { 0.0 } else { v })
}

fn parse_svg_length_attr(element: &Element, name: &LocalName, basis: f64) -> Option<Option<f64>> {
    let raw = element.get_string_attribute(name);
    let s = raw.str();
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("auto") {
        return Some(None);
    }
    if let Some(pct_str) = trimmed.strip_suffix('%') {
        let pct = pct_str
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())?;
        return Some(Some(pct * 0.01 * basis));
    }
    let numeric = trimmed.strip_suffix("px").unwrap_or(trimmed).trim();
    let px = numeric.parse::<f64>().ok().filter(|v| v.is_finite())?;
    Some(Some(px))
}

fn resolve_lp(lp: &LengthPercentage, basis: f64, zoom: f32) -> f64 {
    let zoom_f64 = if zoom > 0.0 { zoom as f64 } else { 1.0 };
    lp.to_pixel_length(Au::from_f64_px(basis * zoom_f64)).px() as f64 / zoom_f64
}

fn resolve_or_auto(val: &NonNegativeLengthPercentageOrAuto, basis: f64, zoom: f32) -> Option<f64> {
    match val {
        NonNegativeLengthPercentageOrAuto::Auto => None,
        NonNegativeLengthPercentageOrAuto::LengthPercentage(lp) => {
            Some(resolve_lp(&lp.0, basis, zoom))
        },
    }
}

fn resolve_size(size: &Size, basis: f64, zoom: f32) -> f64 {
    match size {
        Size::LengthPercentage(lp) => resolve_lp(&lp.0, basis, zoom),
        _ => 0.0,
    }
}

fn connected_element_style(
    element: &Element,
    allow_reflow: bool,
) -> Option<ServoArc<ComputedValues>> {
    if !element.is_connected() {
        return None;
    }
    if allow_reflow {
        element.style()
    } else {
        element.style_without_reflow()
    }
}

fn size_attr_or_style_dim(
    element: &Element,
    attr: &LocalName,
    default: f64,
    allow_reflow: bool,
) -> f64 {
    if let Some(Some(px)) = parse_svg_length_attr(element, attr, default) {
        if px >= 0.0 {
            return px;
        }
    }
    if let Some(style) = connected_element_style(element, allow_reflow) {
        let pos = style.get_position();
        let zoom = style.effective_zoom.value();
        let size = if attr == &local_name!("width") {
            &pos.width
        } else {
            &pos.height
        };
        if let Size::LengthPercentage(lp) = size {
            let px = resolve_lp(&lp.0, default, zoom);
            if px >= 0.0 {
                return px;
            }
        }
    }
    default
}

fn enclosing_viewport_size(element: &Element, allow_reflow: bool) -> (f64, f64) {
    for ancestor in element.upcast::<Node>().ancestors() {
        let Some(svg_element) = ancestor.downcast::<SVGElement>() else {
            break;
        };
        let vp_el = svg_element.upcast::<Element>();
        if vp_el.local_name() == &local_name!("foreignObject") {
            break;
        }
        if ancestor.is::<SVGSVGElement>() || ancestor.is::<SVGSymbolElement>() {
            if let Some((_, _, vb_w, vb_h)) = get_svg_attr_ci(vp_el, &local_name!("viewBox"))
                .as_deref()
                .and_then(parse_view_box)
            {
                return (vb_w, vb_h);
            }
            let w = size_attr_or_style_dim(
                vp_el,
                &local_name!("width"),
                DEFAULT_SVG_VIEWPORT_WIDTH,
                allow_reflow,
            );
            let h = size_attr_or_style_dim(
                vp_el,
                &local_name!("height"),
                DEFAULT_SVG_VIEWPORT_HEIGHT,
                allow_reflow,
            );
            return (w, h);
        }
    }
    (DEFAULT_SVG_VIEWPORT_WIDTH, DEFAULT_SVG_VIEWPORT_HEIGHT)
}

fn build_points_path(raw: &str, close: bool) -> Path {
    let mut path = Path::new();
    let mut nums = raw
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|tok| !tok.is_empty())
        .filter_map(|tok| tok.parse::<f64>().ok().filter(|v| v.is_finite()));
    let mut first = true;
    while let (Some(x), Some(y)) = (nums.next(), nums.next()) {
        if first {
            path.move_to(x, y);
            first = false;
        } else {
            path.line_to(x, y);
        }
    }
    if close && !first {
        path.close_path();
    }
    path
}

fn mul_affine(a: [f64; 6], b: [f64; 6]) -> [f64; 6] {
    [
        a[0] * b[0] + a[2] * b[1],
        a[1] * b[0] + a[3] * b[1],
        a[0] * b[2] + a[2] * b[3],
        a[1] * b[2] + a[3] * b[3],
        a[0] * b[4] + a[2] * b[5] + a[4],
        a[1] * b[4] + a[3] * b[5] + a[5],
    ]
}

fn cumulative_svg_transform(element: &Element) -> [f64; 6] {
    let mut ctm = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    for node in element
        .upcast::<Node>()
        .inclusive_ancestors(ShadowIncluding::No)
    {
        let Some(svg_el) = node.downcast::<SVGElement>() else {
            break;
        };
        let el = svg_el.upcast::<Element>();
        if el.local_name() == &local_name!("foreignObject") || node.is::<SVGSVGElement>() {
            break;
        }
        let mut local = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
        for t in parse_transform_attribute(el, &local_name!("transform")) {
            local = mul_affine(local, t.matrix);
        }
        ctm = mul_affine(local, ctm);
    }
    ctm
}

fn canvas_path_to_tiny_skia(path: &Path) -> Option<tiny_skia::Path> {
    let svg = path.0.to_svg();
    if svg.is_empty() {
        return None;
    }
    let mut builder = tiny_skia::PathBuilder::new();
    let bytes = svg.as_bytes();
    let mut i = 0;
    let read_num = |idx: &mut usize| -> Option<f32> {
        while *idx < bytes.len() && (bytes[*idx].is_ascii_whitespace() || bytes[*idx] == b',') {
            *idx += 1;
        }
        let start = *idx;
        while *idx < bytes.len() &&
            !bytes[*idx].is_ascii_whitespace() &&
            bytes[*idx] != b',' &&
            !matches!(bytes[*idx], b'M' | b'L' | b'Q' | b'C' | b'Z')
        {
            *idx += 1;
        }
        std::str::from_utf8(&bytes[start..*idx])
            .ok()?
            .parse::<f32>()
            .ok()
    };
    while i < bytes.len() {
        if bytes[i].is_ascii_whitespace() || bytes[i] == b',' {
            i += 1;
            continue;
        }
        let cmd = bytes[i];
        i += 1;
        match cmd {
            b'M' => {
                let (x, y) = (read_num(&mut i)?, read_num(&mut i)?);
                builder.move_to(x, y);
            },
            b'L' => {
                let (x, y) = (read_num(&mut i)?, read_num(&mut i)?);
                builder.line_to(x, y);
            },
            b'Q' => {
                let (x1, y1) = (read_num(&mut i)?, read_num(&mut i)?);
                let (x, y) = (read_num(&mut i)?, read_num(&mut i)?);
                builder.quad_to(x1, y1, x, y);
            },
            b'C' => {
                let (x1, y1) = (read_num(&mut i)?, read_num(&mut i)?);
                let (x2, y2) = (read_num(&mut i)?, read_num(&mut i)?);
                let (x, y) = (read_num(&mut i)?, read_num(&mut i)?);
                builder.cubic_to(x1, y1, x2, y2, x, y);
            },
            b'Z' => builder.close(),
            _ => return None,
        }
    }
    builder.finish()
}

fn tiny_skia_to_canvas_path(path: &tiny_skia::Path) -> Path {
    let mut out = Path::new();
    for seg in path.segments() {
        match seg {
            tiny_skia::PathSegment::MoveTo(p) => out.move_to(p.x as f64, p.y as f64),
            tiny_skia::PathSegment::LineTo(p) => out.line_to(p.x as f64, p.y as f64),
            tiny_skia::PathSegment::QuadTo(p1, p) => {
                out.quadratic_curve_to(p1.x as f64, p1.y as f64, p.x as f64, p.y as f64)
            },
            tiny_skia::PathSegment::CubicTo(p1, p2, p) => out.bezier_curve_to(
                p1.x as f64,
                p1.y as f64,
                p2.x as f64,
                p2.y as f64,
                p.x as f64,
                p.y as f64,
            ),
            tiny_skia::PathSegment::Close => out.close_path(),
        }
    }
    out
}

impl SVGGeometryElement {
    pub(crate) fn new_inherited(
        tag_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGGeometryElement {
        SVGGeometryElement::new_inherited_with_state(
            ElementState::empty(),
            tag_name,
            prefix,
            document,
        )
    }

    pub(crate) fn new_inherited_with_state(
        state: ElementState,
        tag_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGGeometryElement {
        SVGGeometryElement {
            svggraphicselement: SVGGraphicsElement::new_inherited_with_state(
                state, tag_name, prefix, document,
            ),
            path_length: Default::default(),
        }
    }

    fn connected_style(&self, allow_reflow: bool) -> Option<ServoArc<ComputedValues>> {
        connected_element_style(self.upcast::<Element>(), allow_reflow)
    }

    fn to_canvas_path(&self) -> Path {
        self.to_canvas_path_with_reflow(true)
    }

    fn to_canvas_path_with_reflow(&self, allow_reflow: bool) -> Path {
        let element = self.upcast::<Element>();
        let (vw, vh) = enclosing_viewport_size(element, allow_reflow);
        let style = self.connected_style(allow_reflow);
        self.to_canvas_path_with_style_and_viewport(style.as_deref(), vw, vh)
    }

    fn circle_geometry(
        &self,
        style: Option<&ComputedValues>,
        vw: f64,
        vh: f64,
    ) -> (f64, f64, f64) {
        let element = self.upcast::<Element>();
        let zoom = style.map_or(1.0, |s| s.effective_zoom.value());
        let diag = ((vw * vw + vh * vh) * 0.5).sqrt();
        if let Some(style) = style {
            let svg = style.get_svg();
            (
                resolve_lp(&svg.cx, vw, zoom),
                resolve_lp(&svg.cy, vh, zoom),
                resolve_lp(&svg.r.0, diag, zoom),
            )
        } else {
            (
                parse_svg_length_attr(element, &local_name!("cx"), vw)
                    .flatten()
                    .unwrap_or(0.0),
                parse_svg_length_attr(element, &local_name!("cy"), vh)
                    .flatten()
                    .unwrap_or(0.0),
                parse_svg_length_attr(element, &local_name!("r"), diag)
                    .flatten()
                    .unwrap_or(0.0),
            )
        }
    }

    fn ellipse_geometry(
        &self,
        style: Option<&ComputedValues>,
        vw: f64,
        vh: f64,
    ) -> (f64, f64, f64, f64) {
        let element = self.upcast::<Element>();
        let zoom = style.map_or(1.0, |s| s.effective_zoom.value());
        let (cx, cy, rx_opt, ry_opt) = if let Some(style) = style {
            let svg = style.get_svg();
            (
                resolve_lp(&svg.cx, vw, zoom),
                resolve_lp(&svg.cy, vh, zoom),
                resolve_or_auto(&svg.rx, vw, zoom),
                resolve_or_auto(&svg.ry, vh, zoom),
            )
        } else {
            (
                parse_svg_length_attr(element, &local_name!("cx"), vw)
                    .flatten()
                    .unwrap_or(0.0),
                parse_svg_length_attr(element, &local_name!("cy"), vh)
                    .flatten()
                    .unwrap_or(0.0),
                parse_svg_length_attr(element, &local_name!("rx"), vw).flatten(),
                parse_svg_length_attr(element, &local_name!("ry"), vh).flatten(),
            )
        };
        let (rx, ry) = match (rx_opt, ry_opt) {
            (Some(rx), Some(ry)) => (rx, ry),
            (Some(rx), None) => (rx, rx),
            (None, Some(ry)) => (ry, ry),
            (None, None) => (0.0, 0.0),
        };
        (cx, cy, rx, ry)
    }

    fn svg_path_string(&self, style: Option<&ComputedValues>) -> Option<String> {
        let element = self.upcast::<Element>();
        if let Some(style) = style {
            return match &style.get_svg().d {
                DProperty::Path(data) => {
                    let mut s = String::new();
                    let _ = data.to_css(&mut CssWriter::new(&mut s), false);
                    Some(s)
                },
                DProperty::None => {
                    if let Some(d_attr) = get_svg_attr_ci(element, &local_name!("d")) {
                        let d_trimmed = d_attr.trim();
                        if !d_trimmed.is_empty() &&
                            !d_trimmed.eq_ignore_ascii_case("none") &&
                            !has_matching_rule_declaration(
                                style,
                                element.owner_document().shared_style_locks(),
                                LonghandId::D,
                                |origin| !matches!(origin, CascadeOrigin::UA | CascadeOrigin::PresHints),
                            )
                        {
                            return Some(d_attr);
                        }
                    }
                    None
                },
            };
        }
        Some(
            element
                .get_string_attribute(&local_name!("d"))
                .str()
                .to_owned(),
        )
    }

    pub(crate) fn total_length_with_style_and_viewport(
        &self,
        style: Option<&ComputedValues>,
        vw: f64,
        vh: f64,
    ) -> f64 {
        if self.is::<SVGCircleElement>() {
            let (_, _, r) = self.circle_geometry(style, vw, vh);
            return if r.is_finite() && r > 0.0 {
                2.0 * std::f64::consts::PI * r
            } else {
                0.0
            };
        }
        self.to_canvas_path_with_style_and_viewport(style, vw, vh)
            .total_length()
    }

    /// Compute path length using `usvg`'s `0.1` Bezier flattening tolerance for `pathLength`
    /// serialization without changing the analytic values returned by DOM APIs.
    pub(crate) fn total_length_for_usvg_with_style_and_viewport(
        &self,
        style: Option<&ComputedValues>,
        vw: f64,
        vh: f64,
    ) -> f64 {
        const USVG_ARC_TOLERANCE: f64 = 0.1;
        if self.is::<SVGCircleElement>() {
            let (cx, cy, r) = self.circle_geometry(style, vw, vh);
            return Path::from_svg_ellipse_quadrants_with_tolerance(
                cx,
                cy,
                r,
                r,
                USVG_ARC_TOLERANCE,
            )
            .total_length();
        }
        if self.is::<SVGEllipseElement>() {
            let (cx, cy, rx, ry) = self.ellipse_geometry(style, vw, vh);
            return Path::from_svg_ellipse_quadrants_with_tolerance(
                cx,
                cy,
                rx,
                ry,
                USVG_ARC_TOLERANCE,
            )
            .total_length();
        }
        if self.is::<SVGPathElement>() {
            return self.svg_path_string(style).map_or(0.0, |d| {
                Path::from_svg_with_arc_tolerance(&d, USVG_ARC_TOLERANCE).total_length()
            });
        }
        self.total_length_with_style_and_viewport(style, vw, vh)
    }

    pub(crate) fn to_canvas_path_with_style_and_viewport(
        &self,
        style: Option<&ComputedValues>,
        vw: f64,
        vh: f64,
    ) -> Path {
        let element = self.upcast::<Element>();
        let zoom = style.map_or(1.0, |s| s.effective_zoom.value());

        if self.is::<SVGPathElement>() {
            return self
                .svg_path_string(style)
                .map_or_else(Path::new, |d| Path::from_svg(&d));
        }
        if self.is::<SVGLineElement>() {
            let x1 = parse_svg_length_attr(element, &local_name!("x1"), vw)
                .flatten()
                .unwrap_or(0.0);
            let y1 = parse_svg_length_attr(element, &local_name!("y1"), vh)
                .flatten()
                .unwrap_or(0.0);
            let x2 = parse_svg_length_attr(element, &local_name!("x2"), vw)
                .flatten()
                .unwrap_or(0.0);
            let y2 = parse_svg_length_attr(element, &local_name!("y2"), vh)
                .flatten()
                .unwrap_or(0.0);
            let mut path = Path::new();
            path.move_to(x1, y1);
            path.line_to(x2, y2);
            return path;
        }
        if self.is::<SVGCircleElement>() {
            let (cx, cy, r) = self.circle_geometry(style, vw, vh);
            return Path::from_svg_circle(cx, cy, r);
        }
        if self.is::<SVGEllipseElement>() {
            let (cx, cy, rx, ry) = self.ellipse_geometry(style, vw, vh);
            return Path::from_svg_ellipse(cx, cy, rx, ry);
        }
        if self.is::<SVGRectElement>() {
            let (x, y, w, h, rx_opt, ry_opt) = if let Some(ref style) = style {
                let svg = style.get_svg();
                let pos = style.get_position();
                (
                    resolve_lp(&svg.x, vw, zoom),
                    resolve_lp(&svg.y, vh, zoom),
                    resolve_size(&pos.width, vw, zoom),
                    resolve_size(&pos.height, vh, zoom),
                    resolve_or_auto(&svg.rx, vw, zoom),
                    resolve_or_auto(&svg.ry, vh, zoom),
                )
            } else {
                (
                    parse_svg_length_attr(element, &local_name!("x"), vw)
                        .flatten()
                        .unwrap_or(0.0),
                    parse_svg_length_attr(element, &local_name!("y"), vh)
                        .flatten()
                        .unwrap_or(0.0),
                    parse_svg_length_attr(element, &local_name!("width"), vw)
                        .flatten()
                        .unwrap_or(0.0),
                    parse_svg_length_attr(element, &local_name!("height"), vh)
                        .flatten()
                        .unwrap_or(0.0),
                    parse_svg_length_attr(element, &local_name!("rx"), vw)
                        .flatten()
                        .filter(|&v| v >= 0.0),
                    parse_svg_length_attr(element, &local_name!("ry"), vh)
                        .flatten()
                        .filter(|&v| v >= 0.0),
                )
            };
            let (rx, ry) = match (rx_opt, ry_opt) {
                (Some(rx), Some(ry)) => (rx, ry),
                (Some(rx), None) => (rx, rx),
                (None, Some(ry)) => (ry, ry),
                (None, None) => (0.0, 0.0),
            };
            return Path::from_svg_rect(x, y, w, h, rx, ry);
        }
        if self.is::<SVGPolylineElement>() {
            let pts = element.get_string_attribute(&local_name!("points"));
            return build_points_path(&pts.str(), false);
        }
        if self.is::<SVGPolygonElement>() {
            let pts = element.get_string_attribute(&local_name!("points"));
            return build_points_path(&pts.str(), true);
        }
        Path::new()
    }

    pub(crate) fn bounding_box_with_reflow(
        &self,
        allow_reflow: bool,
    ) -> Option<(f64, f64, f64, f64)> {
        if self.is::<SVGCircleElement>() {
            let element = self.upcast::<Element>();
            let (vw, vh) = enclosing_viewport_size(element, allow_reflow);
            let style = self.connected_style(allow_reflow);
            let (cx, cy, r) = self.circle_geometry(style.as_deref(), vw, vh);
            return if cx.is_finite() && cy.is_finite() && r.is_finite() && r > 0.0 {
                Some((cx - r, cy - r, 2.0 * r, 2.0 * r))
            } else {
                None
            };
        }
        if self.is::<SVGEllipseElement>() {
            let element = self.upcast::<Element>();
            let (vw, vh) = enclosing_viewport_size(element, allow_reflow);
            let style = self.connected_style(allow_reflow);
            let (cx, cy, rx, ry) = self.ellipse_geometry(style.as_deref(), vw, vh);
            return if cx.is_finite() &&
                cy.is_finite() &&
                rx.is_finite() &&
                ry.is_finite() &&
                rx > 0.0 &&
                ry > 0.0
            {
                Some((cx - rx, cy - ry, 2.0 * rx, 2.0 * ry))
            } else {
                None
            };
        }
        let path = self.to_canvas_path_with_reflow(allow_reflow);
        if path.0.elements().is_empty() {
            return None;
        }
        let rect = path.bounding_box();
        let (x, y, w, h) = (
            rect.origin.x,
            rect.origin.y,
            rect.size.width,
            rect.size.height,
        );
        if x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite() {
            Some((x, y, w, h))
        } else {
            None
        }
    }
}

impl SVGGeometryElementMethods<crate::DomTypeHolder> for SVGGeometryElement {
    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGGeometryElement__pathLength>
    fn PathLength(&self, cx: &mut JSContext) -> DomRoot<SVGAnimatedNumber> {
        self.path_length
            .or_init(|| SVGAnimatedNumber::new(cx, self.upcast()))
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGGeometryElement__isPointInFill>
    fn IsPointInFill(&self, point: &DOMPointInit) -> bool {
        if !point.x.is_finite() || !point.y.is_finite() {
            return false;
        }
        let path = self.to_canvas_path();
        if path.0.elements().is_empty() {
            return false;
        }
        let fill_rule = if let Some(style) = self.connected_style(true) {
            match style.get_inherited_svg().fill_rule {
                StyleFillRule::Evenodd => CanvasFillRule::Evenodd,
                StyleFillRule::Nonzero => CanvasFillRule::Nonzero,
            }
        } else {
            let attr = self
                .upcast::<Element>()
                .get_string_attribute(&local_name!("fill-rule"));
            if attr.str().trim().eq_ignore_ascii_case("evenodd") {
                CanvasFillRule::Evenodd
            } else {
                CanvasFillRule::Nonzero
            }
        };
        path.is_point_in_path(point.x, point.y, fill_rule)
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGGeometryElement__isPointInStroke>
    fn IsPointInStroke(&self, point: &DOMPointInit) -> bool {
        if !point.x.is_finite() || !point.y.is_finite() {
            return false;
        }
        let canvas_path = self.to_canvas_path();
        let Some(mut tiny_path) = canvas_path_to_tiny_skia(&canvas_path) else {
            return false;
        };
        let element = self.upcast::<Element>();
        let (vw, vh) = enclosing_viewport_size(element, true);
        let diag = ((vw * vw + vh * vh) * 0.5).sqrt();
        let style = self.connected_style(true);
        let zoom = style.as_ref().map_or(1.0, |s| s.effective_zoom.value());

        let (width, miter_limit, line_cap, line_join, mut dashes, mut dash_offset) =
            if let Some(ref style) = style {
                let svg = style.get_inherited_svg();
                let w = match svg.stroke_width {
                    SVGWidth::LengthPercentage(ref lp) => resolve_lp(&lp.0, diag, zoom),
                    GenericSVGLength::ContextValue => 1.0,
                };
                let cap = match svg.stroke_linecap {
                    StyleLineCap::Butt => tiny_skia::LineCap::Butt,
                    StyleLineCap::Round => tiny_skia::LineCap::Round,
                    StyleLineCap::Square => tiny_skia::LineCap::Square,
                };
                let join = match svg.stroke_linejoin {
                    StyleLineJoin::Miter => tiny_skia::LineJoin::Miter,
                    StyleLineJoin::Round => tiny_skia::LineJoin::Round,
                    StyleLineJoin::Bevel => tiny_skia::LineJoin::Bevel,
                };
                let dashes = match &svg.stroke_dasharray {
                    SVGStrokeDashArray::Values(vals) => vals
                        .iter()
                        .map(|v| resolve_lp(&v.0, diag, zoom) as f32)
                        .collect::<Vec<_>>(),
                    SVGStrokeDashArray::ContextValue => Vec::new(),
                };
                let offset = match svg.stroke_dashoffset {
                    GenericSVGLength::LengthPercentage(ref lp) => resolve_lp(lp, diag, zoom),
                    GenericSVGLength::ContextValue => 0.0,
                };
                (
                    w,
                    svg.stroke_miterlimit.0.max(1.0),
                    cap,
                    join,
                    dashes,
                    offset,
                )
            } else {
                (
                    1.0,
                    4.0,
                    tiny_skia::LineCap::Butt,
                    tiny_skia::LineJoin::Miter,
                    Vec::new(),
                    0.0,
                )
            };

        if width <= 0.0 {
            return false;
        }

        if let Some(path_length) = parse_svg_path_length_attr(element) {
            if path_length == 0.0 {
                if dashes.first().copied().unwrap_or(0.0) > 0.0 {
                    dashes.clear();
                    dash_offset = 0.0;
                }
            } else {
                let actual_len = if self.is::<SVGCircleElement>() {
                    self.total_length_with_style_and_viewport(style.as_deref(), vw, vh)
                } else {
                    canvas_path.total_length()
                };
                if actual_len > 0.0 {
                    let scale = actual_len / path_length;
                    for d in &mut dashes {
                        *d *= scale as f32;
                    }
                    dash_offset *= scale;
                }
            }
        }

        if dashes.len() % 2 == 1 {
            let copy = dashes.clone();
            dashes.extend(copy);
        }
        let dash = if !dashes.is_empty() && dashes.iter().any(|&d| d > 0.0) {
            tiny_skia::StrokeDash::new(dashes, dash_offset as f32)
        } else {
            None
        };

        let mut test_x = point.x;
        let mut test_y = point.y;
        let non_scaling = element
            .get_string_attribute(&local_name!("vector-effect"))
            .str()
            .split_ascii_whitespace()
            .any(|tok| tok == "non-scaling-stroke");
        if non_scaling {
            let ctm = cumulative_svg_transform(element);
            let ts = tiny_skia::Transform::from_row(
                ctm[0] as f32,
                ctm[1] as f32,
                ctm[2] as f32,
                ctm[3] as f32,
                ctm[4] as f32,
                ctm[5] as f32,
            );
            let Some(transformed) = tiny_path.transform(ts) else {
                return false;
            };
            tiny_path = transformed;
            let mut pts = [tiny_skia::Point::from_xy(point.x as f32, point.y as f32)];
            ts.map_points(&mut pts);
            test_x = pts[0].x as f64;
            test_y = pts[0].y as f64;
        }

        let stroke = tiny_skia::Stroke {
            width: width as f32,
            miter_limit,
            line_cap,
            line_join,
            dash,
        };
        let Some(stroked_path) = tiny_path.stroke(&stroke, 1.0) else {
            return false;
        };
        let stroked_canvas = tiny_skia_to_canvas_path(&stroked_path);
        stroked_canvas.is_point_in_path(test_x, test_y, CanvasFillRule::Nonzero)
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGGeometryElement__getTotalLength>
    fn GetTotalLength(&self) -> Finite<f32> {
        let element = self.upcast::<Element>();
        let (vw, vh) = enclosing_viewport_size(element, true);
        let style = self.connected_style(true);
        let len = self.total_length_with_style_and_viewport(style.as_deref(), vw, vh) as f32;
        if len.is_finite() && len > 0.0 {
            Finite::wrap(len)
        } else {
            Finite::wrap(0.0)
        }
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGGeometryElement__getPointAtLength>
    fn GetPointAtLength(
        &self,
        cx: &mut JSContext,
        distance: Finite<f32>,
    ) -> Fallible<DomRoot<DOMPoint>> {
        let path = self.to_canvas_path();
        if path.0.elements().is_empty() {
            return Err(Error::InvalidState(None));
        }
        let total = path.total_length();
        let distance = (*distance as f64).clamp(0.0, total);
        let (x, y) = path.point_at_length(distance);
        Ok(DOMPoint::new(cx, &self.global(), x, y, 0.0, 1.0))
    }
}

impl VirtualMethods for SVGGeometryElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<SVGGraphicsElement>() as &dyn VirtualMethods)
    }
}
