/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use app_units::Au;
use euclid::{Rect, SideOffsets2D, Vector2D};
use js::context::{JSContext, NoGC};
use layout_api::{
    AxesOverflow, BoxAreaType, FragmentType, QueryMsg, ScrollContainerQueryFlags,
    combine_id_with_fragment_type,
};
use paint_api::display_list::SnapScrollIntent;
use script_bindings::codegen::GenericBindings::WindowBinding::ScrollBehavior;
use script_bindings::inheritance::Castable;
use script_bindings::root::DomRoot;
use style::computed_values::position::T as Position;
use style::values::computed::Overflow;
use style_traits::CSSPixel;
use webrender_api::ExternalScrollId;
use webrender_api::units::{LayoutPixel, LayoutSize, LayoutVector2D};

use crate::dom::bindings::codegen::Bindings::ElementBinding::ScrollLogicalPosition;
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::{Node, NodeTraits};
use crate::dom::types::{Document, Element, HTMLElement};

pub(crate) struct ScrollingBox {
    target: ScrollingBoxSource,
    overflow: AxesOverflow,
    cached_content_size: Cell<Option<LayoutSize>>,
    cached_size: Cell<Option<LayoutSize>>,
}

/// Represents a scrolling box that can be either an element or the viewport
/// <https://drafts.csswg.org/cssom-view/#scrolling-box>
pub(crate) enum ScrollingBoxSource {
    Element(DomRoot<Element>),
    Viewport(DomRoot<Document>),
}

#[derive(Copy, Clone)]
pub(crate) enum ScrollingBoxAxis {
    X,
    Y,
}

#[derive(Copy, Clone)]
pub(crate) enum ScrollRequirement {
    Always,
    IfNotVisible,
}

impl ScrollRequirement {
    fn compute_need_scroll(
        &self,
        element_start: f32,
        element_end: f32,
        container_size: f32,
    ) -> bool {
        match self {
            ScrollRequirement::Always => true,
            ScrollRequirement::IfNotVisible => {
                let scrollport_start = 0.;
                let scrollport_end = container_size;

                element_end <= scrollport_start || element_start >= scrollport_end
            },
        }
    }
}

#[derive(Copy, Clone)]
pub(crate) struct ScrollAxisState {
    pub(crate) position: ScrollLogicalPosition,
    pub(crate) requirement: ScrollRequirement,
}

impl ScrollAxisState {
    pub fn new_always_scroll_position(position: ScrollLogicalPosition) -> Self {
        ScrollAxisState {
            position,
            requirement: ScrollRequirement::Always,
        }
    }
}

impl ScrollingBox {
    pub(crate) fn new(target: ScrollingBoxSource, overflow: AxesOverflow) -> Self {
        Self {
            target,
            overflow,
            cached_content_size: Default::default(),
            cached_size: Default::default(),
        }
    }

    pub(crate) fn target(&self) -> &ScrollingBoxSource {
        &self.target
    }

    pub(crate) fn is_viewport(&self) -> bool {
        matches!(self.target, ScrollingBoxSource::Viewport(..))
    }

    pub(crate) fn scroll_position(&self) -> LayoutVector2D {
        match &self.target {
            ScrollingBoxSource::Element(element) => element
                .owner_window()
                .scroll_offset_query(element.upcast::<Node>()),
            ScrollingBoxSource::Viewport(document) => document.window().scroll_offset(),
        }
    }

    pub(crate) fn is_smooth_scrolling(&self) -> bool {
        match &self.target {
            ScrollingBoxSource::Element(element) => {
                let window = element.owner_window();
                let scroll_id = ExternalScrollId(
                    combine_id_with_fragment_type(
                        element.upcast::<Node>().to_opaque().id(),
                        FragmentType::FragmentBody,
                    ),
                    window.pipeline_id().into(),
                );
                window.Document().is_smooth_scroll_active(scroll_id)
            },
            ScrollingBoxSource::Viewport(document) => {
                let scroll_id = document.window().pipeline_id().root_scroll_id();
                document.is_smooth_scroll_active(scroll_id)
            },
        }
    }

    pub(crate) fn content_size(&self) -> LayoutSize {
        if let Some(content_size) = self.cached_content_size.get() {
            return content_size;
        }

        let (document, node_to_query) = match &self.target {
            ScrollingBoxSource::Element(element) => {
                (element.owner_document(), Some(element.upcast()))
            },
            ScrollingBoxSource::Viewport(document) => (document.clone(), None),
        };

        let content_size = document
            .window()
            .scrolling_area_query(node_to_query)
            .size
            .to_f32()
            .cast_unit();
        self.cached_content_size.set(Some(content_size));
        content_size
    }

    pub(crate) fn size(&self, no_gc: &NoGC) -> LayoutSize {
        if let Some(size) = self.cached_size.get() {
            return size;
        }

        let size = match &self.target {
            ScrollingBoxSource::Element(element) => {
                element.client_rect(no_gc).size.to_f32().cast_unit()
            },
            ScrollingBoxSource::Viewport(document) => {
                document.window().viewport_details().size.cast_unit()
            },
        };
        self.cached_size.set(Some(size));
        size
    }

    pub(crate) fn parent(&self) -> Option<ScrollingBox> {
        match &self.target {
            ScrollingBoxSource::Element(element) => {
                element.scrolling_box(ScrollContainerQueryFlags::empty())
            },
            ScrollingBoxSource::Viewport(_) => None,
        }
    }

    pub(crate) fn node(&self) -> &Node {
        match &self.target {
            ScrollingBoxSource::Element(element) => element.upcast(),
            ScrollingBoxSource::Viewport(document) => document.upcast(),
        }
    }

    pub(crate) fn scroll_to(
        &self,
        cx: &mut JSContext,
        position: LayoutVector2D,
        behavior: ScrollBehavior,
    ) {
        self.scroll_to_with_intent(cx, position, behavior, SnapScrollIntent::TargetOnly);
    }

    pub(crate) fn scroll_to_with_intent(
        &self,
        cx: &mut JSContext,
        position: LayoutVector2D,
        behavior: ScrollBehavior,
        intent: SnapScrollIntent,
    ) {
        match &self.target {
            ScrollingBoxSource::Element(element) => {
                element.owner_window().scroll_an_element_with_intent(
                    cx, element, position.x, position.y, behavior, intent,
                );
            },
            ScrollingBoxSource::Viewport(document) => {
                document
                    .window()
                    .scroll_with_intent(cx, position.x, position.y, behavior, intent);
            },
        }
    }

    pub(crate) fn snap_padding(&self, cx: &mut JSContext) -> SideOffsets2D<f32, LayoutPixel> {
        match &self.target {
            ScrollingBoxSource::Element(element) => {
                let window = element.owner_window();
                window.layout_reflow(cx, QueryMsg::ScrollingAreaOrOffsetQuery);
                window
                    .layout()
                    .query_scroll_padding(Some(element.upcast::<Node>().to_trusted_node_address()))
            },
            ScrollingBoxSource::Viewport(document) => {
                let window = document.window();
                window.layout_reflow(cx, QueryMsg::ScrollingAreaOrOffsetQuery);
                window.layout().query_scroll_padding(None)
            },
        }
    }

    pub(crate) fn can_keyboard_scroll_in_axis(&self, no_gc: &NoGC, axis: ScrollingBoxAxis) -> bool {
        let overflow = match axis {
            ScrollingBoxAxis::X => self.overflow.x,
            ScrollingBoxAxis::Y => self.overflow.y,
        };
        if overflow == Overflow::Hidden {
            return false;
        }
        match axis {
            ScrollingBoxAxis::X => self.content_size().width > self.size(no_gc).width,
            ScrollingBoxAxis::Y => self.content_size().height > self.size(no_gc).height,
        }
    }

    fn target_stuck_axes(&self, cx: &mut JSContext, target: &Element) -> (bool, bool) {
        let stop_node = match &self.target {
            ScrollingBoxSource::Element(scrolling_element) => {
                Some(scrolling_element.upcast::<Node>())
            },
            ScrollingBoxSource::Viewport(_) => None,
        };
        let (mut stuck_x, mut stuck_y) = (false, false);
        for ancestor_node in target
            .upcast::<Node>()
            .inclusive_ancestors(ShadowIncluding::Yes)
        {
            if stop_node.is_some_and(|stop| std::ptr::eq(&*ancestor_node, stop)) {
                break;
            }
            let Some(ancestor_elem) = ancestor_node.downcast::<Element>() else {
                continue;
            };
            if !ancestor_elem
                .style()
                .is_some_and(|style| style.get_box().position == Position::Sticky)
            {
                continue;
            }
            let window = ancestor_elem.owner_window();
            let Some(unstuck_rect) =
                window.box_area_query(cx, ancestor_elem.upcast(), BoxAreaType::Border, true)
            else {
                continue;
            };
            let (offset_parent, offset_rect) = window.offset_parent_query(ancestor_elem.upcast());
            let parent_origin = if let Some(op) = offset_parent {
                let is_static_body =
                    op.downcast::<HTMLElement>().is_some_and(|h| h.is_body_element()) &&
                        op.style()
                            .is_some_and(|s| s.get_box().position == Position::Static);
                if is_static_body {
                    let root = op.root_element();
                    window
                        .box_area_query(cx, root.upcast(), BoxAreaType::Border, true)
                        .unwrap_or_default()
                        .origin
                } else {
                    window
                        .box_area_query(cx, op.upcast(), BoxAreaType::Padding, true)
                        .unwrap_or_default()
                        .origin
                }
            } else {
                Default::default()
            };
            let diff_x = (offset_rect.origin.x - (unstuck_rect.origin.x - parent_origin.x))
                .to_f32_px()
                .abs();
            let diff_y = (offset_rect.origin.y - (unstuck_rect.origin.y - parent_origin.y))
                .to_f32_px()
                .abs();
            if diff_x > 0.5 {
                stuck_x = true;
            }
            if diff_y > 0.5 {
                stuck_y = true;
            }
            if stuck_x && stuck_y {
                break;
            }
        }
        (stuck_x, stuck_y)
    }

    /// <https://drafts.csswg.org/cssom-view/#determine-the-scroll-into-view-position>
    pub(crate) fn determine_scroll_into_view_position(
        &self,
        cx: &mut JSContext,
        target: Option<&Element>,
        block: ScrollAxisState,
        inline: ScrollAxisState,
        target_rect: Rect<Au, CSSPixel>,
    ) -> LayoutVector2D {
        let to_pixel = |value: Au| value.to_f32_px();

        // Step 1 should be handled by the caller, and provided as |target_rect|.
        // > Let target bounding border box be the box represented by the return value
        // > of invoking Element’s getBoundingClientRect(), if target is an Element,
        // > or Range’s getBoundingClientRect(), if target is a Range.
        let target_top_left = target_rect.origin.map(to_pixel);
        let target_bottom_right = target_rect.max().map(to_pixel);

        // The rest of the steps diverge from the specification here, but essentially try
        // to follow it using our own geometry types.
        //
        // TODO: This makes the code below wrong for the purposes of writing modes.
        let (adjusted_element_top_left, adjusted_element_bottom_right) = match self.target() {
            ScrollingBoxSource::Viewport(_) => (target_top_left, target_bottom_right),
            ScrollingBoxSource::Element(scrolling_element) => {
                let scrolling_padding_rect_top_left = scrolling_element
                    .upcast::<Node>()
                    .padding_box(cx)
                    .unwrap_or_default()
                    .origin
                    .map(to_pixel);
                (
                    target_top_left - scrolling_padding_rect_top_left.to_vector(),
                    target_bottom_right - scrolling_padding_rect_top_left.to_vector(),
                )
            },
        };

        let size = self.size(cx.no_gc());
        let current_scroll_position = self.scroll_position();
        let mut scroll_padding = self.snap_padding(cx);
        if let Some(target) = target {
            let (stuck_x, stuck_y) = self.target_stuck_axes(cx, target);
            if stuck_x {
                scroll_padding.left = 0.0;
                scroll_padding.right = 0.0;
            }
            if stuck_y {
                scroll_padding.top = 0.0;
                scroll_padding.bottom = 0.0;
            }
        }
        let effective_width = (size.width - scroll_padding.left - scroll_padding.right).max(0.0);
        let effective_height = (size.height - scroll_padding.top - scroll_padding.bottom).max(0.0);
        Vector2D::new(
            Self::calculate_scroll_position_one_axis(
                inline,
                adjusted_element_top_left.x - scroll_padding.left,
                adjusted_element_bottom_right.x - scroll_padding.left,
                effective_width,
                current_scroll_position.x,
            ),
            Self::calculate_scroll_position_one_axis(
                block,
                adjusted_element_top_left.y - scroll_padding.top,
                adjusted_element_bottom_right.y - scroll_padding.top,
                effective_height,
                current_scroll_position.y,
            ),
        )
    }

    /// Step 10 from <https://drafts.csswg.org/cssom-view/#determine-the-scroll-into-view-position>:
    // TODO: we are not considering the coordinate system of the element while deciding the scroll position.
    fn calculate_scroll_position_one_axis(
        state: ScrollAxisState,
        element_start: f32,
        element_end: f32,
        container_size: f32,
        current_scroll_offset: f32,
    ) -> f32 {
        if !state
            .requirement
            .compute_need_scroll(element_start, element_end, container_size)
        {
            return current_scroll_offset;
        }

        let element_size = element_end - element_start;

        current_scroll_offset +
            match state.position {
                // Step 1 & 5: If inline is "start", then align element start edge with scrolling box start edge.
                ScrollLogicalPosition::Start => element_start,
                // Step 2 & 6: If inline is "end", then align element end edge with
                // scrolling box end edge.
                ScrollLogicalPosition::End => element_end - container_size,
                // Step 3 & 7: If inline is "center", then align the center of target bounding
                // border box with the center of scrolling box in scrolling box’s inline base direction.
                ScrollLogicalPosition::Center => {
                    element_start + (element_size - container_size) / 2.0
                },
                // Step 4 & 8: If inline is "nearest",
                ScrollLogicalPosition::Nearest => {
                    let scrollport_start = 0.;
                    let scrollport_end = container_size;

                    // Step 4.2 & 8.2: If element start edge is outside scrolling box start edge and element
                    // size is less than scrolling box size or If element end edge is outside
                    // scrolling box end edge and element size is greater than scrolling box size:
                    // Align element start edge with scrolling box start edge.
                    if (element_start < scrollport_start && element_size <= container_size) ||
                        (element_end > scrollport_end && element_size >= container_size)
                    {
                        element_start
                    }
                    // Step 4.3 & 8.3: If element end edge is outside scrolling box start edge and element
                    // size is greater than scrolling box size or If element start edge is outside
                    // scrolling box end edge and element size is less than scrolling box size:
                    // Align element end edge with scrolling box end edge.
                    else if (element_end > scrollport_end && element_size < container_size) ||
                        (element_start < scrollport_start && element_size > container_size)
                    {
                        element_end - container_size
                    }
                    // Step 4.1 & 8.1: If element start edge and element end edge are both outside scrolling
                    // box start edge and scrolling box end edge or an invalid situation: Do nothing.
                    else {
                        0.
                    }
                },
            }
    }
}
