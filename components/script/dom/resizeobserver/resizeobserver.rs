/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use app_units::Au;
use dom_struct::dom_struct;
use euclid::num::Zero;
use euclid::{Point2D, Rect, Size2D};
use html5ever::{LocalName, local_name, ns};
use js::context::{JSContext, NoGC};
use js::rust::HandleObject;
use layout_api::{BoxAreaType, QueryMsg};
use script_bindings::callback::{RootedCallback, TracedCallback};
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_proto};
use style::properties::{LonghandId, PropertyId};
use style_traits::CSSPixel;

use crate::dom::bindings::callback::ExceptionHandling;
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::codegen::Bindings::ResizeObserverBinding::{
    ResizeObserverBoxOptions, ResizeObserverCallback, ResizeObserverMethods, ResizeObserverOptions,
};
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::document::RenderingUpdateReason;
use crate::dom::domrectreadonly::DOMRectReadOnly;
use crate::dom::element::Element;
use crate::dom::node::{Node, NodeTraits};
use crate::dom::resizeobserverentry::ResizeObserverEntry;
use crate::dom::resizeobserversize::{ResizeObserverSize, ResizeObserverSizeImpl};
use crate::dom::svg::svggraphicselement::SVGGraphicsElement;
use crate::dom::window::Window;

/// <https://drafts.csswg.org/resize-observer/#calculate-depth-for-node>
#[derive(Debug, Default, PartialEq, PartialOrd)]
pub(crate) struct ResizeObservationDepth(usize);

impl ResizeObservationDepth {
    pub(crate) fn max() -> ResizeObservationDepth {
        ResizeObservationDepth(usize::MAX)
    }
}

/// <https://drafts.csswg.org/resize-observer/#resize-observer-slots>
/// See `ObservationState` for active and skipped observation targets.
#[dom_struct]
pub(crate) struct ResizeObserver {
    reflector_: Reflector,

    /// <https://drafts.csswg.org/resize-observer/#dom-resizeobserver-callback-slot>
    callback: TracedCallback<ResizeObserverCallback>,

    /// <https://drafts.csswg.org/resize-observer/#dom-resizeobserver-observationtargets-slot>
    ///
    /// This list simultaneously also represents the
    /// [`[[activeTargets]]`](https://drafts.csswg.org/resize-observer/#dom-resizeobserver-activetargets-slot)
    /// and [`[[skippedTargets]]`](https://drafts.csswg.org/resize-observer/#dom-resizeobserver-skippedtargets-slot)
    /// internal slots.
    observation_targets: DomRefCell<Vec<(ResizeObservation, Dom<Element>)>>,
}

impl ResizeObserver {
    pub(crate) fn new_inherited(
        callback: RootedCallback<ResizeObserverCallback>,
    ) -> ResizeObserver {
        ResizeObserver {
            reflector_: Reflector::new(),
            callback: callback.to_traced(),
            observation_targets: Default::default(),
        }
    }

    fn new(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        callback: RootedCallback<ResizeObserverCallback>,
    ) -> DomRoot<ResizeObserver> {
        let observer = Box::new(ResizeObserver::new_inherited(callback));
        reflect_dom_object_with_proto(cx, observer, window, proto)
    }

    /// Step 2 of <https://drafts.csswg.org/resize-observer/#gather-active-observations-h>
    ///
    /// <https://drafts.csswg.org/resize-observer/#has-active-resize-observations>
    pub(crate) fn gather_active_resize_observations_at_depth(
        &self,
        cx: &mut JSContext,
        depth: &ResizeObservationDepth,
        has_active: &mut bool,
    ) {
        // Step 2.1 Clear observer’s [[activeTargets]], and [[skippedTargets]].
        // NOTE: This happens as part of Step 2.2

        // Step 2.2 For each observation in observer.[[observationTargets]] run this step:
        for (observation, target) in self.observation_targets.borrow().iter() {
            observation.state.set(Default::default());

            // Step 2.2.1 If observation.isActive() is true
            if observation.is_active(target) {
                // Step 2.2.1.1 Let targetDepth be result of calculate depth for node for observation.target.
                let target_depth = calculate_depth_for_node(cx, target);

                // Step 2.2.1.2 If targetDepth is greater than depth then add observation to [[activeTargets]].
                if target_depth > *depth {
                    observation.state.set(ObservationState::Active);
                    *has_active = true;
                }
                // Step 2.2.1.3 Else add observation to [[skippedTargets]].
                else {
                    observation.state.set(ObservationState::Skipped);
                }
            }
        }
    }

    /// Step 2 of <https://drafts.csswg.org/resize-observer/#broadcast-active-resize-observations>
    pub(crate) fn broadcast_active_resize_observations(
        &self,
        cx: &mut JSContext,
        shallowest_target_depth: &mut ResizeObservationDepth,
    ) {
        // Step 2.1 If observer.[[activeTargets]] slot is empty, continue.
        let Some(first_active_target) = self.observation_targets.borrow().iter().find_map(
            |(observation, target)| {
                (observation.state.get() == ObservationState::Active)
                    .then(|| DomRoot::from_ref(&**target))
            },
        ) else {
            return;
        };

        first_active_target
            .owner_window()
            .layout_reflow(cx, QueryMsg::BoxArea);

        // Step 2.2 Let entries be an empty list of ResizeObserverEntryies.
        let mut entries: Vec<DomRoot<ResizeObserverEntry>> = Default::default();

        // Step 2.3 For each observation in [[activeTargets]] perform these steps:
        for (observation, target) in self.observation_targets.borrow().iter() {
            let ObservationState::Active = observation.state.get() else {
                continue;
            };

            let window = target.owner_window();
            let entry = create_and_populate_a_resizeobserverentry(cx, &window, target, observation);
            entries.push(entry);
            observation.state.set(ObservationState::Done);

            let target_depth = calculate_depth_for_node(cx.no_gc(), target);
            if target_depth < *shallowest_target_depth {
                *shallowest_target_depth = target_depth;
            }
        }

        // Step 2.4 Invoke observer.[[callback]] with entries.
        let _ = self
            .callback
            .Call_(cx, self, entries, self, ExceptionHandling::Report);

        // Step 2.5 Clear observer.[[activeTargets]].
        // NOTE: The observation state was modified in Step 2.2
    }

    /// <https://drafts.csswg.org/resize-observer/#has-skipped-observations-h>
    pub(crate) fn has_skipped_resize_observations(&self) -> bool {
        self.observation_targets
            .borrow()
            .iter()
            .any(|(observation, _)| observation.state.get() == ObservationState::Skipped)
    }
}

/// <https://drafts.csswg.org/resize-observer/#create-and-populate-a-resizeobserverentry>
fn create_and_populate_a_resizeobserverentry(
    cx: &mut JSContext,
    window: &Window,
    target: &Element,
    observation: &ResizeObservation,
) -> DomRoot<ResizeObserverEntry> {
    let svg_box = svg_non_css_box_rect(target);
    let content_box_css = svg_box.unwrap_or_else(|| {
        let raw = window
            .box_area_query_without_reflow(target.upcast(), BoxAreaType::Content, true)
            .unwrap_or_else(Rect::zero);
        rect_au_to_css_px(&raw)
    });
    let border_box_css = svg_box.unwrap_or_else(|| {
        let raw = window
            .box_area_query_without_reflow(target.upcast(), BoxAreaType::Border, true)
            .unwrap_or_else(Rect::zero);
        rect_au_to_css_px(&raw)
    });

    let is_vertical = is_vertical_writing_mode(window, target);
    let border_logical = logical_size_from_rect(&border_box_css, is_vertical);
    let content_logical = logical_size_from_rect(&content_box_css, is_vertical);
    let device_rect = scale_rect_to_device_px(window, target, &content_box_css);
    let device_logical = logical_size_from_rect(&device_rect, is_vertical);

    // Note: this is safe because an observation is
    // initialized with one reported size (zero).
    // The spec plans to store multiple reported sizes,
    // but for now there can be only one.
    let last_reported_size = match observation.observed_box {
        ResizeObserverBoxOptions::Content_box => content_logical,
        ResizeObserverBoxOptions::Border_box => border_logical,
        ResizeObserverBoxOptions::Device_pixel_content_box => device_logical,
    };

    {
        let mut sizes = observation.last_reported_sizes.safe_borrow_mut(cx.no_gc());
        if sizes.is_empty() {
            sizes.push(last_reported_size);
        } else {
            sizes[0] = last_reported_size;
        }
    }

    // Step 7. If target is not an SVG element or target is an SVG element with an associated CSS layout box do these steps:
    let use_padding = *target.namespace() != ns!(svg) || target.has_css_layout_box();
    let (padding_top, padding_left) = if use_padding {
        // Step 7.1. Set this.contentRect.top to target.padding top.
        // Step 7.2. Set this.contentRect.left to target.padding left.
        let padding = target.upcast::<Node>().padding().unwrap_or_default();
        (padding.top, padding.left)
    } else {
        // Step 8. If target is an SVG element without an associated CSS layout box do these steps:
        // Step 8.1. Set this.contentRect.top and this.contentRect.left to 0.
        (Au::zero(), Au::zero())
    };

    // Step 6. Set this.contentRect to logical this.contentBoxSize given target and observedBox of "content-box".
    let content_rect = DOMRectReadOnly::new(
        cx,
        window.upcast(),
        None,
        padding_left.to_f64_px(),
        padding_top.to_f64_px(),
        content_box_css.width(),
        content_box_css.height(),
    );

    let border_box_size = ResizeObserverSize::new(cx, window, border_logical);
    let content_box_size = ResizeObserverSize::new(cx, window, content_logical);
    let device_pixel_content_box = ResizeObserverSize::new(cx, window, device_logical);

    // Step 1. Let this be a new ResizeObserverEntry.
    // Step 2. Set this.target slot to target.
    ResizeObserverEntry::new(
        cx,
        window,
        target,
        &content_rect,
        &[&*border_box_size],
        &[&*content_box_size],
        &[&*device_pixel_content_box],
    )
}

impl ResizeObserverMethods<crate::DomTypeHolder> for ResizeObserver {
    /// <https://drafts.csswg.org/resize-observer/#dom-resizeobserver-resizeobserver>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        callback: RootedCallback<ResizeObserverCallback>,
    ) -> DomRoot<ResizeObserver> {
        let rooted_observer = ResizeObserver::new(cx, window, proto, callback);
        let document = window.Document();
        document.add_resize_observer(cx, &rooted_observer);
        rooted_observer
    }

    /// <https://drafts.csswg.org/resize-observer/#dom-resizeobserver-observe>
    fn Observe(&self, no_gc: &NoGC, target: &Element, options: &ResizeObserverOptions) {
        // Step 1. If target is in [[observationTargets]] slot, preserve existing
        // lastReportedSizes when observedBox is unchanged; otherwise unobserve and re-add.
        let existing_observed_box = self
            .observation_targets
            .borrow()
            .iter()
            .find(|(_obs, other)| &**other == target)
            .map(|(obs, _other)| obs.observed_box);
        if let Some(observed_box) = existing_observed_box {
            if observed_box == options.box_ {
                return;
            }
            self.Unobserve(no_gc, target);
        }

        // Step 2. Let observedBox be the value of the box dictionary member of options.
        // Step 3. Let resizeObservation be new ResizeObservation(target, observedBox).
        let resize_observation = ResizeObservation::new(options.box_);

        // Step 4. Add the resizeObservation to the [[observationTargets]] slot.
        self.observation_targets
            .safe_borrow_mut(no_gc)
            .push((resize_observation, Dom::from_ref(target)));
        target
            .owner_window()
            .Document()
            .add_rendering_update_reason(
                RenderingUpdateReason::ResizeObserverStartedObservingTarget,
            );
    }

    /// <https://drafts.csswg.org/resize-observer/#dom-resizeobserver-unobserve>
    fn Unobserve(&self, no_gc: &NoGC, target: &Element) {
        self.observation_targets
            .safe_borrow_mut(no_gc)
            .retain_mut(|(_obs, other)| !(&**other == target));
    }

    /// <https://drafts.csswg.org/resize-observer/#dom-resizeobserver-disconnect>
    fn Disconnect(&self, no_gc: &NoGC) {
        self.observation_targets.safe_borrow_mut(no_gc).clear();
    }
}

/// State machine equivalent of active and skipped observations.
#[derive(Copy, Clone, Default, MallocSizeOf, PartialEq)]
enum ObservationState {
    #[default]
    Done,
    /// <https://drafts.csswg.org/resize-observer/#dom-resizeobserver-activetargets-slot>
    Active,
    /// <https://drafts.csswg.org/resize-observer/#dom-resizeobserver-skippedtargets-slot>
    Skipped,
}

/// <https://drafts.csswg.org/resize-observer/#resizeobservation>
///
/// Note: `target` is kept out of here, to avoid having to root the `ResizeObservation`.
/// <https://drafts.csswg.org/resize-observer/#dom-resizeobservation-target>
#[derive(JSTraceable, MallocSizeOf)]
struct ResizeObservation {
    /// <https://drafts.csswg.org/resize-observer/#dom-resizeobservation-observedbox>
    observed_box: ResizeObserverBoxOptions,
    /// <https://drafts.csswg.org/resize-observer/#dom-resizeobservation-lastreportedsizes>
    last_reported_sizes: DomRefCell<Vec<ResizeObserverSizeImpl>>,
    /// State machine mimicking the "active" and "skipped" targets slots of the observer.
    #[no_trace]
    state: Cell<ObservationState>,
}

impl ResizeObservation {
    /// <https://drafts.csswg.org/resize-observer/#dom-resizeobservation-resizeobservation>
    pub(crate) fn new(observed_box: ResizeObserverBoxOptions) -> ResizeObservation {
        ResizeObservation {
            observed_box,
            last_reported_sizes: DomRefCell::new(vec![]),
            state: Default::default(),
        }
    }

    /// <https://drafts.csswg.org/resize-observer/#dom-resizeobservation-isactive>
    fn is_active(&self, target: &Element) -> bool {
        let Some(last_reported_size) = self.last_reported_sizes.borrow().first().copied() else {
            return true;
        };
        let box_size = calculate_box_size(target, &self.observed_box);
        box_size.inline_size() != last_reported_size.inline_size() ||
            box_size.block_size() != last_reported_size.block_size()
    }
}

/// <https://drafts.csswg.org/resize-observer/#calculate-depth-for-node>
fn calculate_depth_for_node(no_gc: &NoGC, target: &Element) -> ResizeObservationDepth {
    let node = target.upcast::<Node>();
    let depth = node
        .inclusive_ancestors_in_flat_tree_unrooted(no_gc)
        .count();
    ResizeObservationDepth(depth)
}

fn rect_au_to_css_px(rect: &Rect<Au, CSSPixel>) -> Rect<f64, CSSPixel> {
    Rect::new(
        rect.origin.map(|coordinate| coordinate.to_f64_px()),
        Size2D::new(rect.size.width.to_f64_px(), rect.size.height.to_f64_px()),
    )
}

fn is_vertical_writing_mode(window: &Window, target: &Element) -> bool {
    let wm = window.resolved_style_query_without_reflow(
        target,
        None,
        PropertyId::NonCustom(LonghandId::WritingMode.into()),
    );
    matches!(
        wm.as_str(),
        "vertical-rl" | "vertical-lr" | "sideways-rl" | "sideways-lr"
    )
}

fn logical_size_from_rect(rect: &Rect<f64, CSSPixel>, is_vertical: bool) -> ResizeObserverSizeImpl {
    if is_vertical {
        ResizeObserverSizeImpl::new(rect.height(), rect.width())
    } else {
        ResizeObserverSizeImpl::new(rect.width(), rect.height())
    }
}

fn scale_rect_to_device_px(
    window: &Window,
    target: &Element,
    rect: &Rect<f64, CSSPixel>,
) -> Rect<f64, CSSPixel> {
    let css_zoom = window.current_css_zoom_query_without_reflow(target.upcast()) as f64;
    let zoom_factor = if css_zoom.is_finite() && css_zoom > 0.0 {
        css_zoom
    } else {
        1.0
    };
    let effective_scale = window.device_pixel_ratio().get() as f64 * zoom_factor;
    let to_device_px = |coord: f64| (coord * effective_scale).round();
    let left = to_device_px(rect.origin.x);
    let top = to_device_px(rect.origin.y);
    let right = to_device_px(rect.origin.x + rect.size.width);
    let bottom = to_device_px(rect.origin.y + rect.size.height);
    Rect::new(
        Point2D::new(left, top),
        Size2D::new((right - left).max(0.0), (bottom - top).max(0.0)),
    )
}

fn parse_svg_non_negative_px_attr(element: &Element, name: &LocalName) -> Option<f64> {
    let raw = element.get_string_attribute(name);
    let raw_str = raw.str();
    let trimmed = raw_str.trim();
    if trimmed.is_empty() {
        return None;
    }
    let numeric = trimmed.strip_suffix("px").unwrap_or(trimmed).trim();
    numeric
        .parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
}

fn resolve_svg_viewport_dim(target: &Element, name: &LocalName) -> Option<f64> {
    if let Some(px) = parse_svg_non_negative_px_attr(target, name) {
        return Some(px);
    }
    let raw = target.get_string_attribute(name);
    let raw_str = raw.str();
    let trimmed = raw_str.trim();
    if let Some(pct_str) = trimmed.strip_suffix('%') {
        if let Some(pct) = pct_str
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0)
        {
            if let Some(parent_el) = target.upcast::<Node>().GetParentElement() {
                if let Some(parent_dim) = parse_svg_non_negative_px_attr(&parent_el, name) {
                    return Some(parent_dim * (pct / 100.0));
                }
            }
        }
    }
    None
}

fn svg_non_css_box_rect(target: &Element) -> Option<Rect<f64, CSSPixel>> {
    if *target.namespace() != ns!(svg) ||
        target.has_css_layout_box() ||
        !target.upcast::<Node>().is_connected()
    {
        return None;
    }

    let local = target.local_name();
    if matches!(
        *local,
        local_name!("foreignObject") | local_name!("image") | local_name!("svg")
    ) {
        let width = resolve_svg_viewport_dim(target, &local_name!("width"));
        let height = resolve_svg_viewport_dim(target, &local_name!("height"));
        match (width, height) {
            (Some(w), Some(h)) => {
                return Some(Rect::new(Point2D::zero(), Size2D::new(w, h)));
            },
            (Some(w), None) if *local == local_name!("svg") => {
                return Some(Rect::new(Point2D::zero(), Size2D::new(w, 0.0)));
            },
            (None, Some(h)) if *local == local_name!("svg") => {
                return Some(Rect::new(Point2D::zero(), Size2D::new(0.0, h)));
            },
            _ => {},
        }
    }

    target
        .downcast::<SVGGraphicsElement>()
        .and_then(|graphics| graphics.bounding_box())
        .map(|(_, _, w, h)| Rect::new(Point2D::zero(), Size2D::new(w.max(0.0), h.max(0.0))))
}

/// <https://drafts.csswg.org/resize-observer/#calculate-box-size>
///
/// The dimensions of the returned value depend on the type of box being observed.
/// For `ResizeObserverBoxOptions::Content_box` and `ResizeObserverBoxOptions::Border_box`,
/// the values will be in `px`. For `ResizeObserverBoxOptions::Device_pixel_content_box` they
/// will be in integral device pixels.
fn calculate_box_size(
    target: &Element,
    observed_box: &ResizeObserverBoxOptions,
) -> ResizeObserverSizeImpl {
    let window = target.owner_window();
    let is_vertical = is_vertical_writing_mode(&window, target);
    let svg_box = svg_non_css_box_rect(target);

    let physical_rect = match observed_box {
        ResizeObserverBoxOptions::Content_box => svg_box.unwrap_or_else(|| {
            let content_box = window
                .box_area_query_without_reflow(target.upcast(), BoxAreaType::Content, true)
                .unwrap_or_else(Rect::zero);
            rect_au_to_css_px(&content_box)
        }),
        ResizeObserverBoxOptions::Border_box => svg_box.unwrap_or_else(|| {
            let border_box = window
                .box_area_query_without_reflow(target.upcast(), BoxAreaType::Border, true)
                .unwrap_or_else(Rect::zero);
            rect_au_to_css_px(&border_box)
        }),
        ResizeObserverBoxOptions::Device_pixel_content_box => {
            let content_box_css = svg_box.unwrap_or_else(|| {
                let content_box = window
                    .box_area_query_without_reflow(target.upcast(), BoxAreaType::Content, true)
                    .unwrap_or_else(Rect::zero);
                rect_au_to_css_px(&content_box)
            });
            scale_rect_to_device_px(&window, target, &content_box_css)
        },
    };

    logical_size_from_rect(&physical_rect, is_vertical)
}

impl script_bindings::callback::OwnerWindow<crate::DomTypeHolder> for ResizeObserver {}
