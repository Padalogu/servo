/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use app_units::Au;
use dom_struct::dom_struct;
use euclid::default::Transform3D;
use euclid::{Point2D, Rect, Size2D};
use html5ever::{LocalName, Prefix, local_name, ns};
use js::context::JSContext;
use layout_api::{BoxAreaType, FragmentType, QueryMsg, combine_id_with_fragment_type};
use servo_arc::Arc as ServoArc;
use style::computed_values::position::T as ComputedPosition;
use style::properties::{ComputedValues, LonghandId};
use style::rule_tree::CascadeOrigin;
use style::values::computed::TransformBox;
use style::values::generics::transform::{GenericRotate, GenericScale, GenericTranslate};
use style_traits::CSSPixel;
use stylo_atoms::Atom;
use stylo_dom::ElementState;
use webrender_api::ExternalScrollId;

use crate::dom::bindings::codegen::Bindings::SVGGraphicsElementBinding::{
    SVGBoundingBoxOptions, SVGGraphicsElementMethods,
};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::document::Document;
use crate::dom::dommatrix::DOMMatrix;
use crate::dom::domrect::DOMRect;
use crate::dom::element::attributes::storage::AttrRef;
use crate::dom::element::{AttributeMutation, Element};
use crate::dom::globalscope::GlobalScope;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::{Node, NodeTraits};
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::shadowroot::shadowroot::ShadowRoot;
use crate::dom::svg::svganimatedtransformlist::SVGAnimatedTransformList;
use crate::dom::svg::svgelement::SVGElement;
use crate::dom::svg::svggeometryelement::SVGGeometryElement;
use crate::dom::svg::svgsvgelement::{
    IDENTITY_AFFINE, SVGSVGElement, SvgViewport, compute_css_transform_affine,
    compute_svg_viewport_with_zero, get_attr_value_ci, get_use_href, has_matching_rule_declaration,
    mul_affine, parse_elem_transform_affine, parse_preserve_aspect_ratio_value,
    parse_signed_svg_length, parse_simple_svg_length, resolve_element_by_id_in_scope,
    svg_element_transform_ref_box, viewbox_transform_affine,
};
use crate::dom::svg::svgsymbolelement::SVGSymbolElement;
use crate::dom::svg::svguseelement::SVGUseElement;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct SVGGraphicsElement {
    svgelement: SVGElement,
    transform: MutNullableDom<SVGAnimatedTransformList>,
}

impl SVGGraphicsElement {
    pub(crate) fn new_inherited(
        tag_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGGraphicsElement {
        SVGGraphicsElement::new_inherited_with_state(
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
    ) -> SVGGraphicsElement {
        SVGGraphicsElement {
            svgelement: SVGElement::new_inherited_with_state(state, tag_name, prefix, document),
            transform: Default::default(),
        }
    }

    pub(crate) fn bounding_box(&self) -> Option<(f64, f64, f64, f64)> {
        self.compute_bounding_box(None, false, false)
    }

    fn enclosing_svg_viewport(
        &self,
        mut cx: Option<&mut JSContext>,
        window: &Window,
    ) -> Option<SvgViewport> {
        if let Some(cx_ref) = cx.as_deref_mut() {
            window.layout_reflow(cx_ref, QueryMsg::BoxArea);
        }
        let chain = collect_svg_ancestor_chain(self.upcast::<Element>())?;
        let styles = resolve_svg_chain_styles(window, &chain);
        let (mut vp, _) =
            outermost_svg_viewport_and_viewbox(window, &chain[0], styles[0].as_deref(), true);
        for (elem, style) in chain.iter().zip(styles.iter()).skip(1) {
            if elem.is::<SVGSVGElement>() {
                vp = compute_svg_viewport_with_zero(elem, style.as_deref(), vp, true);
            }
        }
        Some(vp)
    }

    fn compute_bounding_box(
        &self,
        mut cx: Option<&mut JSContext>,
        allow_reflow: bool,
        include_child_css_transforms: bool,
    ) -> Option<(f64, f64, f64, f64)> {
        let self_elem = self.upcast::<Element>();
        let window = self_elem.owner_window();
        let vp_opt = self.enclosing_svg_viewport(cx.as_deref_mut(), &window);
        let vp = vp_opt.unwrap_or(SvgViewport {
            vb_x: 0.0,
            vb_y: 0.0,
            vb_w: 300.0,
            vb_h: 150.0,
            vw: 300.0,
            vh: 150.0,
        });
        if self.is::<SVGSVGElement>() && vp_opt.is_some() {
            return self.container_children_bbox(
                cx,
                &window,
                allow_reflow,
                include_child_css_transforms,
                false,
                0,
                vp,
            );
        }
        self.local_bbox_recursive(
            cx,
            &window,
            allow_reflow,
            include_child_css_transforms,
            false,
            0,
            vp,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn local_bbox_recursive(
        &self,
        mut cx: Option<&mut JSContext>,
        window: &Window,
        allow_reflow: bool,
        include_child_css_transforms: bool,
        skip_display_none: bool,
        depth: usize,
        parent_vp: SvgViewport,
    ) -> Option<(f64, f64, f64, f64)> {
        if depth > 16 {
            return None;
        }
        let self_elem = self.upcast::<Element>();
        if skip_display_none
            && svg_elem_is_explicitly_display_none(
                self_elem,
                is_outermost_svg_element(self_elem),
                window.resolve_style_without_reflow(self_elem).as_deref(),
            )
        {
            return None;
        }

        if let Some(geometry) = self.downcast::<SVGGeometryElement>() {
            return geometry.bounding_box_with_reflow(allow_reflow);
        }

        if self.is::<SVGUseElement>() {
            let target_elem = resolve_use_target_element(cx.as_deref_mut(), self_elem)?;
            if svg_elem_is_explicitly_display_none(
                &target_elem,
                is_outermost_svg_element(&target_elem),
                window.resolve_style_without_reflow(&target_elem).as_deref(),
            ) {
                return None;
            }
            let target_gfx = target_elem.downcast::<SVGGraphicsElement>()?;
            let ux = get_attr_value_ci(self_elem, &local_name!("x"))
                .and_then(|raw| parse_signed_svg_length(&raw, parent_vp.vb_w))
                .unwrap_or(0.0);
            let uy = get_attr_value_ci(self_elem, &local_name!("y"))
                .and_then(|raw| parse_signed_svg_length(&raw, parent_vp.vb_h))
                .unwrap_or(0.0);

            if target_elem.is::<SVGSymbolElement>() || target_elem.is::<SVGSVGElement>() {
                let width_raw = get_attr_value_ci(self_elem, &local_name!("width"))
                    .or_else(|| {
                        target_elem
                            .is::<SVGSVGElement>()
                            .then(|| get_attr_value_ci(&target_elem, &local_name!("width")))
                            .flatten()
                    });
                let height_raw = get_attr_value_ci(self_elem, &local_name!("height"))
                    .or_else(|| {
                        target_elem
                            .is::<SVGSVGElement>()
                            .then(|| get_attr_value_ci(&target_elem, &local_name!("height")))
                            .flatten()
                    });
                let uw = match width_raw {
                    Some(raw) => parse_simple_svg_length(&raw, parent_vp.vb_w)?,
                    None => parent_vp.vb_w,
                };
                let uh = match height_raw {
                    Some(raw) => parse_simple_svg_length(&raw, parent_vp.vb_h)?,
                    None => parent_vp.vb_h,
                };
                if uw <= 0.0 || uh <= 0.0 {
                    return None;
                }
                let vbox = get_attr_value_ci(&target_elem, &local_name!("viewBox"))
                    .and_then(|s| parse_view_box(&s));
                let par_raw = get_attr_value_ci(&target_elem, &local_name!("preserveAspectRatio"));
                let par = parse_preserve_aspect_ratio_value(par_raw.as_deref());
                let (vb_m, inner_vp) = if let Some((vx, vy, vw, vh)) = vbox {
                    (
                        viewbox_transform_affine((vx, vy, vw, vh), uw, uh, par),
                        SvgViewport {
                            vb_x: vx,
                            vb_y: vy,
                            vb_w: vw,
                            vb_h: vh,
                            vw: uw,
                            vh: uh,
                        },
                    )
                } else {
                    (
                        IDENTITY_AFFINE,
                        SvgViewport {
                            vb_x: 0.0,
                            vb_y: 0.0,
                            vb_w: uw,
                            vb_h: uh,
                            vw: uw,
                            vh: uh,
                        },
                    )
                };
                let child_bbox = target_gfx.container_children_bbox(
                    cx,
                    window,
                    allow_reflow,
                    include_child_css_transforms,
                    true,
                    depth + 1,
                    inner_vp,
                )?;
                let m = mul_affine([1.0, 0.0, 0.0, 1.0, ux, uy], vb_m);
                return Some(transform_affine_rect(m, child_bbox));
            }

            let target_bbox = target_gfx.local_bbox_recursive(
                cx,
                window,
                allow_reflow,
                include_child_css_transforms,
                true,
                depth + 1,
                parent_vp,
            )?;
            let target_m = if include_child_css_transforms {
                let target_style = window.resolve_style_without_reflow(&target_elem);
                svg_element_local_transform(&target_elem, target_style.as_deref(), parent_vp)
            } else {
                parse_elem_transform_affine(&target_elem)
            };
            let m = mul_affine([1.0, 0.0, 0.0, 1.0, ux, uy], target_m);
            return Some(transform_affine_rect(m, target_bbox));
        }

        let own_vp = if self.is::<SVGSVGElement>() {
            let own_style = window.resolve_style_without_reflow(self_elem);
            let (_, vp) = nested_svg_transform_and_viewport(
                self_elem,
                own_style.as_deref(),
                parent_vp,
                true,
            );
            vp
        } else {
            parent_vp
        };

        self.container_children_bbox(
            cx,
            window,
            allow_reflow,
            include_child_css_transforms,
            skip_display_none,
            depth,
            own_vp,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn container_children_bbox(
        &self,
        mut cx: Option<&mut JSContext>,
        window: &Window,
        allow_reflow: bool,
        include_child_css_transforms: bool,
        skip_display_none: bool,
        depth: usize,
        cur_vp: SvgViewport,
    ) -> Option<(f64, f64, f64, f64)> {
        let mut union: Option<(f64, f64, f64, f64)> = None;
        for node in self.upcast::<Node>().children() {
            let Some(child_elem) = node.downcast::<Element>() else {
                continue;
            };
            if is_non_rendered_svg_container(child_elem) {
                continue;
            }
            let Some(child_gfx) = child_elem.downcast::<SVGGraphicsElement>() else {
                continue;
            };
            let child_style = if include_child_css_transforms || skip_display_none {
                window.resolve_style_without_reflow(child_elem)
            } else {
                None
            };
            if skip_display_none
                && svg_elem_is_explicitly_display_none(child_elem, false, child_style.as_deref())
            {
                continue;
            }
            let (child_m, child_vp) = if child_elem.is::<SVGSVGElement>() {
                nested_svg_transform_and_viewport(
                    child_elem,
                    child_style.as_deref(),
                    cur_vp,
                    true,
                )
            } else if include_child_css_transforms {
                (
                    svg_element_local_transform(child_elem, child_style.as_deref(), cur_vp),
                    cur_vp,
                )
            } else {
                (parse_elem_transform_affine(child_elem), cur_vp)
            };

            let child_bbox = if child_elem.is::<SVGSVGElement>() {
                child_gfx.container_children_bbox(
                    cx.as_deref_mut(),
                    window,
                    allow_reflow,
                    include_child_css_transforms,
                    skip_display_none,
                    depth + 1,
                    child_vp,
                )
            } else {
                child_gfx.local_bbox_recursive(
                    cx.as_deref_mut(),
                    window,
                    allow_reflow,
                    include_child_css_transforms,
                    skip_display_none,
                    depth + 1,
                    child_vp,
                )
            };
            let Some(child_bbox) = child_bbox else {
                continue;
            };

            let (x, y, w, h) = transform_affine_rect(child_m, child_bbox);
            let (x2, y2) = (x + w, y + h);
            union = Some(match union {
                None => (x, y, x2, y2),
                Some((min_x, min_y, max_x, max_y)) => {
                    (min_x.min(x), min_y.min(y), max_x.max(x2), max_y.max(y2))
                },
            });
        }
        union.map(|(min_x, min_y, max_x, max_y)| (min_x, min_y, max_x - min_x, max_y - min_y))
    }

    pub(crate) fn enclosing_svg_element(&self) -> Option<DomRoot<SVGSVGElement>> {
        let mut outermost: Option<DomRoot<SVGSVGElement>> = None;
        for ancestor in self.upcast::<Node>().ancestors() {
            let Some(svg_element) = ancestor.downcast::<SVGElement>() else {
                break;
            };
            if svg_element.upcast::<Element>().local_name() == &local_name!("foreignObject") {
                break;
            }
            if let Some(svg) = ancestor.downcast::<SVGSVGElement>() {
                outermost = Some(DomRoot::from_ref(svg));
            }
        }
        outermost
    }

    fn client_bounding_rect_inner(&self, mut cx: Option<&mut JSContext>) -> Option<Rect<Au, CSSPixel>> {
        let _outermost_svg = self.enclosing_svg_element()?;
        let self_elem = self.upcast::<Element>();
        let window = self_elem.owner_window();
        if let Some(cx_ref) = cx.as_deref_mut() {
            window.layout_reflow(cx_ref, QueryMsg::BoxArea);
        }

        let chain = collect_svg_ancestor_chain(self_elem)?;
        let styles = resolve_svg_chain_styles(&window, &chain);
        if !svg_chain_is_rendered(&chain, &styles) {
            return None;
        }

        let (screen_ctm, self_vp) =
            self.compute_screen_transform_3d_with_viewport_and_styles(&window, &chain, &styles)?;

        let local_rect = if self.is::<SVGSVGElement>() {
            self.container_children_bbox(cx, &window, false, true, true, 0, self_vp)?
        } else {
            self.local_bbox_recursive(cx, &window, false, true, true, 0, self_vp)?
        };
        let (x, y, w, h) = transform_rect_3d_homogeneous(&screen_ctm, local_rect)?;
        if !x.is_finite() || !y.is_finite() || !w.is_finite() || !h.is_finite() {
            return None;
        }
        Some(Rect::new(
            Point2D::new(Au::from_f64_px(x), Au::from_f64_px(y)),
            Size2D::new(Au::from_f64_px(w.max(0.0)), Au::from_f64_px(h.max(0.0))),
        ))
    }

    pub(crate) fn client_bounding_rect(&self, cx: &mut JSContext) -> Option<Rect<Au, CSSPixel>> {
        self.client_bounding_rect_inner(Some(cx))
    }

    pub(crate) fn client_bounding_rect_without_reflow(&self) -> Option<Rect<Au, CSSPixel>> {
        self.client_bounding_rect_inner(None)
    }
}

pub(crate) fn parse_view_box(s: &str) -> Option<(f64, f64, f64, f64)> {
    let mut iter = s
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|part| !part.is_empty());
    let min_x = iter.next()?.parse::<f64>().ok().filter(|v| v.is_finite())?;
    let min_y = iter.next()?.parse::<f64>().ok().filter(|v| v.is_finite())?;
    let width = iter
        .next()?
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v > 0.0)?;
    let height = iter
        .next()?
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v > 0.0)?;
    iter.next()
        .is_none()
        .then_some((min_x, min_y, width, height))
}

fn dom_matrix_from_affine(
    cx: &mut JSContext,
    global: &GlobalScope,
    m: [f64; 6],
) -> DomRoot<DOMMatrix> {
    let matrix = Transform3D::new(
        m[0], m[1], 0.0, 0.0, //
        m[2], m[3], 0.0, 0.0, //
        0.0, 0.0, 1.0, 0.0, //
        m[4], m[5], 0.0, 1.0,
    );
    DOMMatrix::new(cx, global, true, matrix)
}

fn collect_svg_ancestor_chain(element: &Element) -> Option<Vec<DomRoot<Element>>> {
    let node = element.upcast::<Node>();
    if !node.is_connected() {
        return None;
    }

    let mut chain = Vec::new();
    for ancestor in node.inclusive_ancestors(ShadowIncluding::Yes) {
        if ancestor.is::<ShadowRoot>() {
            continue;
        }
        let Some(svg_elem) = ancestor.downcast::<SVGElement>() else {
            break;
        };
        let elem = svg_elem.upcast::<Element>();
        if !chain.is_empty() && elem.local_name() == &local_name!("foreignObject") {
            break;
        }
        chain.push(DomRoot::from_ref(elem));
    }

    chain.reverse();
    if !chain.first().is_some_and(|root| root.is::<SVGSVGElement>()) {
        return None;
    }
    Some(chain)
}

fn resolve_svg_chain_styles(
    window: &Window,
    chain: &[DomRoot<Element>],
) -> Vec<Option<ServoArc<ComputedValues>>> {
    let mut styles: Vec<Option<ServoArc<ComputedValues>>> = chain
        .iter()
        .map(|elem| elem.style_without_reflow())
        .collect();
    let missing: Vec<(usize, _)> = chain
        .iter()
        .enumerate()
        .filter_map(|(idx, elem)| {
            styles[idx]
                .is_none()
                .then(|| (idx, elem.upcast::<Node>().to_trusted_node_address()))
        })
        .collect();
    if !missing.is_empty() {
        let addrs: Vec<_> = missing.iter().map(|(_, addr)| *addr).collect();
        let resolved = window.resolve_styles_without_reflow(&addrs);
        for ((idx, _), style_opt) in missing.into_iter().zip(resolved) {
            styles[idx] = style_opt;
        }
    }
    styles
}

fn outermost_svg_viewport_and_viewbox(
    window: &Window,
    root_svg: &Element,
    style: Option<&ComputedValues>,
    allow_inline_content_box: bool,
) -> (SvgViewport, [f64; 6]) {
    let root_node = root_svg.upcast::<Node>();
    let content_rect = window
        .box_area_query_without_reflow(root_node, BoxAreaType::Content, true)
        .or_else(|| {
            allow_inline_content_box
                .then(|| root_node.content_box_without_reflow())
                .flatten()
        });
    let (vw, vh) = if style.is_some_and(|s| s.get_box().display.is_none()) {
        (0.0, 0.0)
    } else if let Some(content_rect) = content_rect {
        (
            content_rect.size.width.to_f64_px(),
            content_rect.size.height.to_f64_px(),
        )
    } else {
        let fallback = SvgViewport {
            vb_x: 0.0,
            vb_y: 0.0,
            vb_w: 300.0,
            vb_h: 150.0,
            vw: 300.0,
            vh: 150.0,
        };
        let vp = compute_svg_viewport_with_zero(root_svg, style, fallback, true);
        (vp.vw, vp.vh)
    };

    let vbox = get_attr_value_ci(root_svg, &local_name!("viewBox")).and_then(|s| parse_view_box(&s));
    let par_raw = get_attr_value_ci(root_svg, &local_name!("preserveAspectRatio"));
    let par = parse_preserve_aspect_ratio_value(par_raw.as_deref());
    let vb_transform = vbox.map_or(IDENTITY_AFFINE, |vb| viewbox_transform_affine(vb, vw, vh, par));
    let (vb_x, vb_y, vb_w, vb_h) = vbox.unwrap_or((0.0, 0.0, vw, vh));
    (
        SvgViewport {
            vb_x,
            vb_y,
            vb_w,
            vb_h,
            vw,
            vh,
        },
        vb_transform,
    )
}

fn svg_element_local_transform(
    elem: &Element,
    style: Option<&ComputedValues>,
    viewport: SvgViewport,
) -> [f64; 6] {
    let attr_m = parse_elem_transform_affine(elem);
    let attr_opt = (attr_m != IDENTITY_AFFINE).then_some(attr_m);
    if let Some(style) = style {
        let ref_box = svg_element_transform_ref_box(
            elem,
            style.get_box().transform_box,
            (viewport.vb_x, viewport.vb_y, viewport.vb_w, viewport.vb_h),
        );
        let use_zero_origin = !has_matching_rule_declaration(
            style,
            elem.owner_document().shared_style_locks(),
            LonghandId::TransformOrigin,
            |origin| !matches!(origin, CascadeOrigin::UA),
        );
        compute_css_transform_affine(style, ref_box, attr_opt, use_zero_origin)
            .unwrap_or(IDENTITY_AFFINE)
    } else {
        attr_m
    }
}

fn is_non_rendered_svg_container(elem: &Element) -> bool {
    elem.is::<SVGSymbolElement>()
        || matches!(
            elem.local_name(),
            &local_name!("defs")
                | &local_name!("pattern")
                | &local_name!("clipPath")
                | &local_name!("mask")
                | &local_name!("marker")
                | &local_name!("linearGradient")
                | &local_name!("radialGradient")
                | &local_name!("filter")
                | &local_name!("metadata")
        )
}

pub(crate) fn is_outermost_svg_element(elem: &Element) -> bool {
    elem.is::<SVGSVGElement>()
        && elem
            .upcast::<Node>()
            .ancestors()
            .next()
            .is_none_or(|p| !p.is::<SVGElement>() || p.downcast::<Element>().is_some_and(|e| e.local_name() == &local_name!("foreignObject")))
}

pub(crate) fn element_has_explicit_display_none(elem: &Element, style: &ComputedValues) -> bool {
    if !style.get_box().display.is_none() {
        return false;
    }
    if !elem.is::<SVGElement>() || is_outermost_svg_element(elem) {
        return true;
    }
    has_matching_rule_declaration(
        style,
        elem.owner_document().shared_style_locks(),
        LonghandId::Display,
        |origin| !matches!(origin, CascadeOrigin::UA),
    )
}

fn svg_elem_is_explicitly_display_none(
    elem: &Element,
    is_outermost_svg: bool,
    style: Option<&ComputedValues>,
) -> bool {
    let Some(style) = style else {
        return get_attr_value_ci(elem, &local_name!("display"))
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("none"));
    };
    if is_outermost_svg {
        return style.get_box().display.is_none();
    }
    element_has_explicit_display_none(elem, style)
}

fn svg_chain_is_rendered(
    chain: &[DomRoot<Element>],
    styles: &[Option<ServoArc<ComputedValues>>],
) -> bool {
    let Some(root_svg) = chain.first() else {
        return false;
    };
    if root_svg.upcast::<Node>().border_box_without_reflow().is_none() {
        return false;
    }
    for (idx, (elem, style)) in chain.iter().zip(styles.iter()).enumerate() {
        if is_non_rendered_svg_container(elem) {
            return false;
        }
        if svg_elem_is_explicitly_display_none(elem, idx == 0, style.as_deref()) {
            return false;
        }
    }
    true
}

fn transform_affine_rect(m: [f64; 6], rect: (f64, f64, f64, f64)) -> (f64, f64, f64, f64) {
    let (x, y, w, h) = rect;
    let corners = [(x, y), (x + w, y), (x, y + h), (x + w, y + h)];
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (cx, cy) in corners {
        let px = m[0] * cx + m[2] * cy + m[4];
        let py = m[1] * cx + m[3] * cy + m[5];
        min_x = min_x.min(px);
        min_y = min_y.min(py);
        max_x = max_x.max(px);
        max_y = max_y.max(py);
    }
    (
        min_x,
        min_y,
        (max_x - min_x).max(0.0),
        (max_y - min_y).max(0.0),
    )
}

fn resolve_use_target_element(
    cx: Option<&mut JSContext>,
    use_elem: &Element,
) -> Option<DomRoot<Element>> {
    let href = get_use_href(use_elem)?;
    let raw_id = href.trim().strip_prefix('#')?;
    if raw_id.is_empty() {
        return None;
    }
    let scope_node = use_elem.upcast::<Node>();
    let doc = use_elem.owner_document();
    if let Some(cx) = cx {
        return resolve_element_by_id_in_scope(cx, scope_node, &doc, DOMString::from(raw_id));
    }
    let root = scope_node
        .containing_shadow_root()
        .map(DomRoot::upcast::<Node>)
        .unwrap_or_else(|| DomRoot::upcast(doc));
    let id_atom = Atom::from(raw_id);
    root.traverse_preorder(ShadowIncluding::No).find_map(|node| {
        node.downcast::<Element>()
            .filter(|el| el.get_id().as_ref() == Some(&id_atom))
            .map(DomRoot::from_ref)
    })
}

fn nested_svg_transform_and_viewport(
    svg_elem: &Element,
    style: Option<&ComputedValues>,
    parent_vp: SvgViewport,
    include_viewbox: bool,
) -> ([f64; 6], SvgViewport) {
    let local_m = svg_element_local_transform(svg_elem, style, parent_vp);
    let nx = get_attr_value_ci(svg_elem, &local_name!("x"))
        .and_then(|raw| parse_signed_svg_length(&raw, parent_vp.vb_w))
        .unwrap_or(0.0);
    let ny = get_attr_value_ci(svg_elem, &local_name!("y"))
        .and_then(|raw| parse_signed_svg_length(&raw, parent_vp.vb_h))
        .unwrap_or(0.0);
    let vp = compute_svg_viewport_with_zero(svg_elem, style, parent_vp, true);
    let translate_xy = [1.0, 0.0, 0.0, 1.0, nx, ny];
    let combined = if include_viewbox {
        let vbox =
            get_attr_value_ci(svg_elem, &local_name!("viewBox")).and_then(|s| parse_view_box(&s));
        let par_raw = get_attr_value_ci(svg_elem, &local_name!("preserveAspectRatio"));
        let par = parse_preserve_aspect_ratio_value(par_raw.as_deref());
        let vb_m = vbox.map_or(IDENTITY_AFFINE, |vb| {
            viewbox_transform_affine(vb, vp.vw, vp.vh, par)
        });
        mul_affine(local_m, mul_affine(translate_xy, vb_m))
    } else {
        mul_affine(local_m, translate_xy)
    };
    (combined, vp)
}

fn css_box_transform_in_icb(
    border_rect: (f64, f64, f64, f64),
    content_rect: (f64, f64, f64, f64),
    style: Option<&ComputedValues>,
    attr_transform: Option<[f64; 6]>,
) -> Option<[f64; 6]> {
    let (bx, by, bw, bh) = border_rect;
    let (cx, cy, cw, ch) = content_rect;
    let m = if let Some(style) = style {
        let ref_box = match style.get_box().transform_box {
            TransformBox::ContentBox | TransformBox::FillBox => (cx - bx, cy - by, cw, ch),
            _ => (0.0, 0.0, bw, bh),
        };
        compute_css_transform_affine(style, ref_box, attr_transform, false)?
    } else {
        attr_transform?
    };
    Some(mul_affine(
        [1.0, 0.0, 0.0, 1.0, bx, by],
        mul_affine(m, [1.0, 0.0, 0.0, 1.0, -bx, -by]),
    ))
}

fn rect_au_tuple(rect: Rect<Au, CSSPixel>) -> (f64, f64, f64, f64) {
    (
        rect.origin.x.to_f64_px(),
        rect.origin.y.to_f64_px(),
        rect.size.width.to_f64_px(),
        rect.size.height.to_f64_px(),
    )
}

fn collect_containing_block_ancestors(root_node: &Node) -> Vec<DomRoot<Element>> {
    let mut ancestors = Vec::new();
    let mut cursor = DomRoot::from_ref(root_node);
    for _ in 0..256 {
        let Some(cb_node) = cursor.containing_block_node_without_reflow() else {
            break;
        };
        if let Some(cb_elem) = cb_node.downcast::<Element>() {
            ancestors.push(DomRoot::from_ref(cb_elem));
        }
        cursor = cb_node;
    }
    ancestors
}

fn elem_has_box_transform(elem: &Element, style: Option<&ComputedValues>, check_attr: bool) -> bool {
    (check_attr && parse_elem_transform_affine(elem) != IDENTITY_AFFINE)
        || style.is_some_and(|s| {
            compute_css_transform_affine(s, (0.0, 0.0, 0.0, 0.0), None, false).is_some()
        })
}

fn outermost_svg_screen_transform(
    window: &Window,
    root_svg: &Element,
    svg_style: Option<&ComputedValues>,
    ancestors: &[DomRoot<Element>],
    has_any_box_transform: bool,
) -> [f64; 6] {
    let root_node = root_svg.upcast::<Node>();
    if !has_any_box_transform {
        if let Some(content_rect) = root_node.content_box_without_reflow() {
            return [
                1.0,
                0.0,
                0.0,
                1.0,
                content_rect.origin.x.to_f64_px(),
                content_rect.origin.y.to_f64_px(),
            ];
        }
        return IDENTITY_AFFINE;
    }

    let Some(svg_border_rect) =
        window.box_area_query_without_reflow(root_node, BoxAreaType::Border, true)
    else {
        return root_node
            .content_box_without_reflow()
            .map_or(IDENTITY_AFFINE, |cr| {
                [
                    1.0,
                    0.0,
                    0.0,
                    1.0,
                    cr.origin.x.to_f64_px(),
                    cr.origin.y.to_f64_px(),
                ]
            });
    };
    let svg_content_rect = window
        .box_area_query_without_reflow(root_node, BoxAreaType::Content, true)
        .unwrap_or(svg_border_rect);

    let fixed_to_viewport = ancestors
        .last()
        .map_or(root_svg, |elem| &**elem)
        .style_without_reflow()
        .is_some_and(|s| s.get_box().position == ComputedPosition::Fixed);

    let mut ctm = if !fixed_to_viewport {
        let scroll = {
            window
                .layout()
                .scroll_offset(window.pipeline_id().root_scroll_id())
                .unwrap_or_default()
        };
        [1.0, 0.0, 0.0, 1.0, -(scroll.x as f64), -(scroll.y as f64)]
    } else {
        IDENTITY_AFFINE
    };

    let pipeline_id = window.pipeline_id().into();
    for anc in ancestors.iter().rev() {
        let anc_node = anc.upcast::<Node>();
        if let Some(anc_border_rect) =
            window.box_area_query_without_reflow(anc_node, BoxAreaType::Border, true)
        {
            let anc_content_rect = window
                .box_area_query_without_reflow(anc_node, BoxAreaType::Content, true)
                .unwrap_or(anc_border_rect);
            let anc_style = anc.style_without_reflow();
            if let Some(m_anc) = css_box_transform_in_icb(
                rect_au_tuple(anc_border_rect),
                rect_au_tuple(anc_content_rect),
                anc_style.as_deref(),
                None,
            ) {
                ctm = mul_affine(ctm, m_anc);
            }
        }

        if !anc.is_document_element() {
            let external_scroll_id = ExternalScrollId(
                combine_id_with_fragment_type(
                    anc_node.to_opaque().id(),
                    FragmentType::FragmentBody,
                ),
                pipeline_id,
            );
            let scroll = { window.layout().scroll_offset(external_scroll_id) };
            if let Some(scroll) = scroll {
                if scroll.x != 0.0 || scroll.y != 0.0 {
                    ctm = mul_affine(
                        ctm,
                        [1.0, 0.0, 0.0, 1.0, -(scroll.x as f64), -(scroll.y as f64)],
                    );
                }
            }
        }
    }

    let attr_m = parse_elem_transform_affine(root_svg);
    let attr_opt = (attr_m != IDENTITY_AFFINE).then_some(attr_m);
    let svg_border_tuple = rect_au_tuple(svg_border_rect);
    let svg_content_tuple = rect_au_tuple(svg_content_rect);
    if let Some(m_svg) =
        css_box_transform_in_icb(svg_border_tuple, svg_content_tuple, svg_style, attr_opt)
    {
        ctm = mul_affine(ctm, m_svg);
    }

    mul_affine(
        ctm,
        [
            1.0,
            0.0,
            0.0,
            1.0,
            svg_content_tuple.0,
            svg_content_tuple.1,
        ],
    )
}

fn affine_to_transform3d(m: [f64; 6]) -> Transform3D<f64> {
    Transform3D::new(
        m[0], m[1], 0.0, 0.0, //
        m[2], m[3], 0.0, 0.0, //
        0.0, 0.0, 1.0, 0.0, //
        m[4], m[5], 0.0, 1.0,
    )
}

fn transform_rect_3d_homogeneous(
    m: &Transform3D<f64>,
    rect: (f64, f64, f64, f64),
) -> Option<(f64, f64, f64, f64)> {
    let (x, y, w, h) = rect;
    let corners = [(x, y), (x + w, y), (x + w, y + h), (x, y + h)];
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for (px, py) in corners {
        let ox = px * m.m11 + py * m.m21 + m.m41;
        let oy = px * m.m12 + py * m.m22 + m.m42;
        let ow = px * m.m14 + py * m.m24 + m.m44;
        if !ox.is_finite() || !oy.is_finite() || !ow.is_finite() || ow.abs() <= 1e-12 {
            return None;
        }
        let sx = ox / ow;
        let sy = oy / ow;
        if !sx.is_finite() || !sy.is_finite() {
            return None;
        }
        min_x = min_x.min(sx);
        min_y = min_y.min(sy);
        max_x = max_x.max(sx);
        max_y = max_y.max(sy);
    }
    Some((
        min_x,
        min_y,
        (max_x - min_x).max(0.0),
        (max_y - min_y).max(0.0),
    ))
}

fn outermost_svg_screen_transform_3d(
    window: &Window,
    root_svg: &Element,
    svg_style: Option<&ComputedValues>,
) -> Transform3D<f64> {
    let root_node = root_svg.upcast::<Node>();
    if let (Some(m32), Some(svg_content_rect)) = (
        window.node_to_root_transform_without_reflow(root_node),
        window.box_area_query_without_reflow(root_node, BoxAreaType::Content, true),
    ) {
        let m_icb_to_root = Transform3D::<f64>::from_array(m32.map(f64::from));
        let svg_content_tuple = rect_au_tuple(svg_content_rect);
        let t_content_origin =
            Transform3D::translation(svg_content_tuple.0, svg_content_tuple.1, 0.0);
        let attr_m = parse_elem_transform_affine(root_svg);
        let has_css_transform = svg_style.is_some_and(|s| {
            !s.get_box().transform.0.is_empty() ||
                !matches!(s.get_translate(), GenericTranslate::None) ||
                !matches!(s.get_rotate(), GenericRotate::None) ||
                !matches!(s.get_scale(), GenericScale::None)
        });
        if !has_css_transform && attr_m != IDENTITY_AFFINE {
            let svg_border_rect = window
                .box_area_query_without_reflow(root_node, BoxAreaType::Border, true)
                .unwrap_or(svg_content_rect);
            let svg_border_tuple = rect_au_tuple(svg_border_rect);
            if let Some(m_attr_icb) = css_box_transform_in_icb(
                svg_border_tuple,
                svg_content_tuple,
                svg_style,
                Some(attr_m),
            ) {
                return t_content_origin
                    .then(&affine_to_transform3d(m_attr_icb))
                    .then(&m_icb_to_root);
            }
        }
        return t_content_origin.then(&m_icb_to_root);
    }

    let ancestors = collect_containing_block_ancestors(root_node);
    let has_any_box_transform = elem_has_box_transform(root_svg, svg_style, true) ||
        ancestors
            .iter()
            .any(|anc| elem_has_box_transform(anc, anc.style_without_reflow().as_deref(), false));
    affine_to_transform3d(outermost_svg_screen_transform(
        window,
        root_svg,
        svg_style,
        &ancestors,
        has_any_box_transform,
    ))
}

impl SVGGraphicsElement {
    fn compute_ctm(&self, cx: &mut JSContext, to_screen: bool) -> [f64; 6] {
        if to_screen {
            let self_elem = self.upcast::<Element>();
            let Some(chain) = collect_svg_ancestor_chain(self_elem) else {
                return IDENTITY_AFFINE;
            };
            let window = self_elem.owner_window();
            window.layout_reflow(cx, QueryMsg::BoxArea);
            let styles = resolve_svg_chain_styles(&window, &chain);
            return self
                .compute_screen_transform_3d_with_viewport_and_styles(&window, &chain, &styles)
                .map_or(IDENTITY_AFFINE, |(m, _)| {
                    [m.m11, m.m12, m.m21, m.m22, m.m41, m.m42]
                });
        }
        self.compute_ctm_with_viewport(Some(cx), false, true)
            .map_or(IDENTITY_AFFINE, |(ctm, _)| ctm)
    }

    fn compute_ctm_with_viewport(
        &self,
        cx: Option<&mut JSContext>,
        to_screen: bool,
        allow_reflow: bool,
    ) -> Option<([f64; 6], SvgViewport)> {
        let self_elem = self.upcast::<Element>();
        let chain = collect_svg_ancestor_chain(self_elem)?;
        let window = self_elem.owner_window();
        if allow_reflow
            && let Some(cx_ref) = cx
        {
            window.layout_reflow(cx_ref, QueryMsg::BoxArea);
        }
        let styles = resolve_svg_chain_styles(&window, &chain);
        self.compute_ctm_with_viewport_and_styles(&window, &chain, &styles, to_screen)
    }

    fn compute_local_svg_chain_transform_and_viewport(
        &self,
        window: &Window,
        chain: &[DomRoot<Element>],
        styles: &[Option<ServoArc<ComputedValues>>],
        to_screen: bool,
        allow_inline_content_box: bool,
    ) -> ([f64; 6], SvgViewport) {
        let (root_vp, root_vb_m) = outermost_svg_viewport_and_viewbox(
            window,
            &chain[0],
            styles[0].as_deref(),
            allow_inline_content_box,
        );

        let start_idx = if to_screen || chain.len() == 1 {
            0
        } else {
            (0..chain.len() - 1)
                .rev()
                .find(|&idx| chain[idx].is::<SVGSVGElement>())
                .unwrap_or(0)
        };

        let mut ctm = IDENTITY_AFFINE;
        let mut cur_vp = root_vp;
        for idx in 0..chain.len() {
            let (elem_m, next_vp) = if idx == 0 {
                (root_vb_m, root_vp)
            } else if chain[idx].is::<SVGSVGElement>() {
                nested_svg_transform_and_viewport(
                    &chain[idx],
                    styles[idx].as_deref(),
                    cur_vp,
                    true,
                )
            } else {
                (
                    svg_element_local_transform(&chain[idx], styles[idx].as_deref(), cur_vp),
                    cur_vp,
                )
            };

            if to_screen || idx >= start_idx {
                ctm = mul_affine(ctm, elem_m);
            }
            cur_vp = next_vp;
        }

        (ctm, cur_vp)
    }

    fn compute_screen_transform_3d_with_viewport_and_styles(
        &self,
        window: &Window,
        chain: &[DomRoot<Element>],
        styles: &[Option<ServoArc<ComputedValues>>],
    ) -> Option<(Transform3D<f64>, SvgViewport)> {
        let (local_ctm, cur_vp) = self.compute_local_svg_chain_transform_and_viewport(
            window,
            chain,
            styles,
            true,
            !elem_has_box_transform(&chain[0], styles[0].as_deref(), true),
        );
        let root_screen_3d =
            outermost_svg_screen_transform_3d(window, &chain[0], styles[0].as_deref());
        let full_3d = affine_to_transform3d(local_ctm).then(&root_screen_3d);
        Some((full_3d, cur_vp))
    }

    fn compute_ctm_with_viewport_and_styles(
        &self,
        window: &Window,
        chain: &[DomRoot<Element>],
        styles: &[Option<ServoArc<ComputedValues>>],
        to_screen: bool,
    ) -> Option<([f64; 6], SvgViewport)> {
        let ancestors = collect_containing_block_ancestors(chain[0].upcast::<Node>());
        let has_any_box_transform = elem_has_box_transform(&chain[0], styles[0].as_deref(), true)
            || ancestors.iter().any(|anc| {
                elem_has_box_transform(anc, anc.style_without_reflow().as_deref(), false)
            });

        let (local_ctm, cur_vp) = self.compute_local_svg_chain_transform_and_viewport(
            window,
            chain,
            styles,
            to_screen,
            !has_any_box_transform,
        );

        let root_ctm = if to_screen {
            outermost_svg_screen_transform(
                window,
                &chain[0],
                styles[0].as_deref(),
                &ancestors,
                has_any_box_transform,
            )
        } else {
            IDENTITY_AFFINE
        };

        Some((mul_affine(root_ctm, local_ctm), cur_vp))
    }
}

impl SVGGraphicsElementMethods<crate::DomTypeHolder> for SVGGraphicsElement {
    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGGraphicsElement__transform>
    fn Transform(&self, cx: &mut JSContext) -> DomRoot<SVGAnimatedTransformList> {
        self.transform.or_init(|| {
            SVGAnimatedTransformList::new(cx, self.upcast::<Element>(), local_name!("transform"))
        })
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGGraphicsElement__getBBox>
    fn GetBBox(&self, cx: &mut JSContext, _options: &SVGBoundingBoxOptions) -> DomRoot<DOMRect> {
        let (x, y, width, height) = self
            .compute_bounding_box(Some(cx), true, false)
            .unwrap_or((0.0, 0.0, 0.0, 0.0));
        DOMRect::new(cx, &self.global(), x, y, width, height)
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGGraphicsElement__getCTM>
    fn GetCTM(&self, cx: &mut JSContext) -> Option<DomRoot<DOMMatrix>> {
        let ctm = self.compute_ctm(cx, false);
        Some(dom_matrix_from_affine(cx, &self.global(), ctm))
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGGraphicsElement__getScreenCTM>
    fn GetScreenCTM(&self, cx: &mut JSContext) -> Option<DomRoot<DOMMatrix>> {
        let ctm = self.compute_ctm(cx, true);
        Some(dom_matrix_from_affine(cx, &self.global(), ctm))
    }
}

impl VirtualMethods for SVGGraphicsElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<SVGElement>() as &dyn VirtualMethods)
    }

    fn attribute_mutated(
        &self,
        cx: &mut JSContext,
        attr: AttrRef<'_>,
        mutation: AttributeMutation,
    ) {
        self.super_type()
            .unwrap()
            .attribute_mutated(cx, attr, mutation);
        if *attr.namespace() == ns!() &&
            *attr.local_name() == local_name!("transform") &&
            let Some(transform) = self.transform.get()
        {
            transform.synchronize_from_attribute(cx);
        }
    }
}
