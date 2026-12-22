/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Defines data structures which are consumed by `Paint`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bitflags::bitflags;
use embedder_traits::ViewportDetails;
use euclid::{Angle, Rect, SideOffsets2D};
use malloc_size_of_derive::MallocSizeOf;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use servo_base::Epoch;
use servo_base::cross_process_instant::CrossProcessInstant;
use servo_base::id::{
    ContainerTimingID, LCPCandidateID, PipelineId as BasePipelineId, ScrollTreeNodeId,
};
use servo_base::print_tree::PrintTree;
use servo_geometry::FastLayoutTransform;
use style::animation::{
    Animation, AnimationSetKey, AnimationState, DocumentAnimationSet, ElementAnimationSet,
    KeyframesIterationState, Transition,
};
use style::properties::animated_properties::AnimationValue;
use style::properties::{
    ComputedValues, LonghandId, OwnedPropertyDeclarationId, PropertyDeclarationId,
};
use style::values::computed::transform::Transform as ComputedTransform;
use style::values::computed::{
    AnimationDirection, AnimationFillMode, Length, TimingFunction, TransformOperation,
};
use style::values::generics::easing::{StepPosition, TimingKeyword};
use style::values::generics::transform::get_normalized_vector_and_angle;
use style::values::specified::Overflow;
use style::values::specified::box_ as stylo_box;
use webrender_api::units::{
    LayoutPixel, LayoutPoint, LayoutRect, LayoutSize, LayoutTransform, LayoutVector2D,
};
use webrender_api::{
    ColorF, ExternalScrollId, PipelineId, PropertyBindingKey, ReferenceFrameKind, ScrollLocation,
    SpatialId, StickyOffsetBounds, TransformStyle,
};

/// A scroll type, describing whether what kind of action originated this scroll request.
/// This is a bitflag as it is also used to track what kinds of [`ScrollType`]s scroll
/// nodes are sensitive to.
#[derive(Clone, Copy, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub struct ScrollType(u8);

bitflags! {
    impl ScrollType: u8 {
        /// This node can be scrolled by mouse wheel or other non-touch input events, or
        /// such an input event originated this scroll.
        const InputEvents = 1 << 0;
        /// This node can be scrolled by script events or script originated this scroll.
        const Script = 1 << 1;
        /// This node can be scrolled by touch direct manipulation, or a touch event
        /// originated this scroll. Distinct from [`Self::InputEvents`] so that `touch-action`
        /// can restrict touch panning without affecting mouse wheel scrolling.
        const Touch = 1 << 2;
    }
}

/// Convert [Overflow] to [ScrollType].
impl From<Overflow> for ScrollType {
    fn from(overflow: Overflow) -> Self {
        match overflow {
            Overflow::Hidden => ScrollType::Script,
            Overflow::Scroll | Overflow::Auto => {
                ScrollType::Script | ScrollType::InputEvents | ScrollType::Touch
            },
            Overflow::Visible | Overflow::Clip => ScrollType::empty(),
        }
    }
}

/// The [ScrollType] of particular node in the vertical and horizontal axes.
#[derive(Clone, Copy, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub struct AxesScrollSensitivity {
    pub x: ScrollType,
    pub y: ScrollType,
}

/// A simplified representation of the CSS `touch-action` property, used by the
/// compositor to decide how a touch gesture may scroll a given node.
///
/// NOTE: Directional variants (`pan-left`/`pan-right`/...) are not supported in Stylo at all.
/// Firefox also fails the parsing.
#[derive(Clone, Copy, Debug, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub enum TouchAction {
    /// `touch-action: auto` (and `manipulation`, `pan-x pan-y`). The compositor
    /// applies the scroll-chaining axis lock: lock to the dominant axis only
    /// when the hit node cannot scroll that axis.
    Auto,
    /// `touch-action: pan-x`. The vertical axis is excluded from input-event
    /// scrolling (chains to ancestor); the gesture locks to its dominant axis.
    PanX,
    /// `touch-action: pan-y`. The horizontal axis is excluded from input-event
    /// scrolling (chains to ancestor); the gesture locks to its dominant axis.
    PanY,
    /// `touch-action: none` (and `pinch-zoom` alone). No single-finger direct
    /// manipulation: do not scroll.
    None,
}

impl From<style::values::specified::TouchAction> for TouchAction {
    fn from(stylo: style::values::specified::TouchAction) -> Self {
        use style::values::specified::TouchAction as T;
        if stylo.contains(T::NONE) {
            return TouchAction::None;
        }
        if stylo.contains(T::AUTO) || stylo.contains(T::MANIPULATION) {
            return TouchAction::Auto;
        }
        match (stylo.contains(T::PAN_X), stylo.contains(T::PAN_Y)) {
            (true, true) => TouchAction::Auto,
            (true, false) => TouchAction::PanX,
            (false, true) => TouchAction::PanY,
            (false, false) => TouchAction::None,
        }
    }
}

/// Strictness of CSS Scroll Snap along one axis.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub enum ScrollSnapStrictness {
    #[default]
    None,
    Mandatory,
    Proximity,
}

impl From<stylo_box::ScrollSnapStrictness> for ScrollSnapStrictness {
    fn from(strictness: stylo_box::ScrollSnapStrictness) -> Self {
        match strictness {
            stylo_box::ScrollSnapStrictness::None => Self::None,
            stylo_box::ScrollSnapStrictness::Mandatory => Self::Mandatory,
            stylo_box::ScrollSnapStrictness::Proximity => Self::Proximity,
        }
    }
}

/// Physical edge alignment for a snap area along a single axis.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub enum ScrollSnapAxisAlignment {
    #[default]
    None,
    /// Aligns the area's min edge (`left` or `top`) with the snapport's min edge.
    Start,
    /// Aligns the area's max edge (`right` or `bottom`) with the snapport's max edge.
    End,
    /// Aligns the area's center with the snapport's center.
    Center,
}

/// Paint-side serializable representation of `scroll-snap-stop`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub enum ScrollSnapStop {
    #[default]
    Normal,
    Always,
}

impl From<stylo_box::ScrollSnapStop> for ScrollSnapStop {
    fn from(stop: stylo_box::ScrollSnapStop) -> Self {
        match stop {
            stylo_box::ScrollSnapStop::Normal => Self::Normal,
            stylo_box::ScrollSnapStop::Always => Self::Always,
        }
    }
}

/// Whether a scroll operation specifies an intended end position only or also an intended direction.
#[derive(Clone, Copy, Debug, Default, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum SnapScrollIntent {
    #[default]
    TargetOnly,
    Directional {
        from: LayoutVector2D,
    },
}

/// A snap area contributed by a descendant box to an ancestor scroll container.
#[derive(Clone, Copy, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub struct ScrollSnapArea {
    /// Border box inflated by `scroll-margin`, in scroll-content coordinates relative to the
    /// container's `clip_rect.origin` at scroll offset `(0, 0)`.
    pub rect: LayoutRect,
    pub align_x: ScrollSnapAxisAlignment,
    pub align_y: ScrollSnapAxisAlignment,
    pub stop: ScrollSnapStop,
}

/// Scroll-snap configuration and collected snap areas for a scroll container node.
#[derive(Clone, Debug, Default, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub struct ScrollSnapContainerInfo {
    pub x_strictness: ScrollSnapStrictness,
    pub y_strictness: ScrollSnapStrictness,
    pub scroll_padding: SideOffsets2D<f32, LayoutPixel>,
    pub snap_areas: Vec<ScrollSnapArea>,
}

impl ScrollSnapContainerInfo {
    pub fn has_snapping(&self) -> bool {
        self.x_strictness != ScrollSnapStrictness::None ||
            self.y_strictness != ScrollSnapStrictness::None
    }

    pub fn has_mandatory(&self) -> bool {
        self.x_strictness == ScrollSnapStrictness::Mandatory ||
            self.y_strictness == ScrollSnapStrictness::Mandatory
    }
}

/// Preview of the offset transition a directional delta scroll would produce.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollDeltaPreview {
    pub external_id: ExternalScrollId,
    pub old_offset: LayoutVector2D,
    pub new_offset: LayoutVector2D,
    pub x_strictness: ScrollSnapStrictness,
    pub y_strictness: ScrollSnapStrictness,
}

const MANDATORY_SNAP_EPSILON: f32 = 0.5;
const MANDATORY_SNAP_IDLE_GAP: Duration = Duration::from_millis(120);
const MANDATORY_SNAP_MIN_RETRIGGER_AGE: Duration = Duration::from_millis(120);
const MANDATORY_SNAP_DISCRETE_DELTA_PX: f32 = 45.0;
const MANDATORY_SNAP_SPIKE_MIN_DELTA_PX: f32 = 8.0;
const MANDATORY_SNAP_SPIKE_SPEED_RATIO: f32 = 2.0;
const MANDATORY_SNAP_STRONG_SPIKE_RATIO: f32 = 3.0;
const MANDATORY_SNAP_PEAK_SPIKE_RATIO: f32 = 1.15;
const MANDATORY_SNAP_LOW_TAIL_SPEED_PX_PER_SEC: f32 = 120.0;

struct MandatorySnapGesture {
    dir_x: i8,
    dir_y: i8,
    snapped_at: Instant,
    last_event_at: Instant,
    trigger_delta_px: f32,
    last_delta_px: f32,
    last_speed_px_per_sec: f32,
    peak_speed_px_per_sec: f32,
    decay_count: u16,
}

/// Per-node mandatory scroll-snap gesture tracker that absorbs decaying
/// trailing deltas from the same wheel or touchpad gesture after snapping.
#[derive(Default)]
pub struct MandatorySnapGestureTracker {
    active: FxHashMap<ExternalScrollId, MandatorySnapGesture>,
}

impl MandatorySnapGestureTracker {
    pub fn should_absorb(
        &mut self,
        scroll_id: ExternalScrollId,
        delta: LayoutVector2D,
        now: Instant,
    ) -> bool {
        let Some(lock) = self.active.get_mut(&scroll_id) else {
            return false;
        };

        let mut delta_mag = 0.0_f32;
        if lock.dir_x != 0 && delta.x.abs() > SNAP_EPSILON {
            if delta.x.signum() as i8 != lock.dir_x {
                self.active.remove(&scroll_id);
                return false;
            }
            delta_mag = delta_mag.max(delta.x.abs());
        }
        if lock.dir_y != 0 && delta.y.abs() > SNAP_EPSILON {
            if delta.y.signum() as i8 != lock.dir_y {
                self.active.remove(&scroll_id);
                return false;
            }
            delta_mag = delta_mag.max(delta.y.abs());
        }
        if delta_mag <= SNAP_EPSILON {
            return false;
        }

        if now.saturating_duration_since(lock.last_event_at) >= MANDATORY_SNAP_IDLE_GAP {
            self.active.remove(&scroll_id);
            return false;
        }

        let dt_secs = now
            .saturating_duration_since(lock.last_event_at)
            .as_secs_f32()
            .max(0.008);
        let speed = delta_mag / dt_secs;
        let elapsed = now.saturating_duration_since(lock.snapped_at);

        if lock.trigger_delta_px >= MANDATORY_SNAP_DISCRETE_DELTA_PX &&
            delta_mag >= MANDATORY_SNAP_DISCRETE_DELTA_PX &&
            delta_mag >= lock.last_delta_px * 0.95
        {
            self.active.remove(&scroll_id);
            return false;
        }

        if lock.decay_count >= 2 &&
            delta_mag >= MANDATORY_SNAP_SPIKE_MIN_DELTA_PX &&
            speed >= lock.last_speed_px_per_sec * MANDATORY_SNAP_SPIKE_SPEED_RATIO &&
            (speed > lock.peak_speed_px_per_sec * MANDATORY_SNAP_PEAK_SPIKE_RATIO ||
                (elapsed >= MANDATORY_SNAP_MIN_RETRIGGER_AGE &&
                    (lock.last_speed_px_per_sec < MANDATORY_SNAP_LOW_TAIL_SPEED_PX_PER_SEC ||
                        speed >= lock.last_speed_px_per_sec * MANDATORY_SNAP_STRONG_SPIKE_RATIO)))
        {
            self.active.remove(&scroll_id);
            return false;
        }

        if speed <= lock.last_speed_px_per_sec * 1.05 {
            lock.decay_count = lock.decay_count.saturating_add(1);
        }
        lock.peak_speed_px_per_sec = lock.peak_speed_px_per_sec.max(speed);
        lock.last_speed_px_per_sec = speed;
        lock.last_delta_px = delta_mag;
        lock.last_event_at = now;
        true
    }

    pub fn record_if_mandatory_snap(
        &mut self,
        preview: &ScrollDeltaPreview,
        delta: LayoutVector2D,
        now: Instant,
    ) {
        let x_snapped = preview.x_strictness == ScrollSnapStrictness::Mandatory &&
            delta.x.abs() > MANDATORY_SNAP_EPSILON &&
            (preview.new_offset.x - (preview.old_offset.x + delta.x)).abs() >
                MANDATORY_SNAP_EPSILON;
        let y_snapped = preview.y_strictness == ScrollSnapStrictness::Mandatory &&
            delta.y.abs() > MANDATORY_SNAP_EPSILON &&
            (preview.new_offset.y - (preview.old_offset.y + delta.y)).abs() >
                MANDATORY_SNAP_EPSILON;

        if !x_snapped && !y_snapped {
            return;
        }

        let dir_x = if x_snapped { delta.x.signum() as i8 } else { 0 };
        let dir_y = if y_snapped { delta.y.signum() as i8 } else { 0 };
        let trigger_delta_px = (if x_snapped { delta.x.abs() } else { 0.0_f32 }).max(
            if y_snapped { delta.y.abs() } else { 0.0_f32 },
        );
        let initial_speed = trigger_delta_px / 0.016;
        self.active.insert(
            preview.external_id,
            MandatorySnapGesture {
                dir_x,
                dir_y,
                snapped_at: now,
                last_event_at: now,
                trigger_delta_px,
                last_delta_px: trigger_delta_px,
                last_speed_px_per_sec: initial_speed,
                peak_speed_px_per_sec: initial_speed,
                decay_count: 0,
            },
        );
    }

    pub fn remove_pipeline(&mut self, pipeline_id: PipelineId) {
        self.active.retain(|sid, _| sid.1 != pipeline_id);
    }
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub enum SpatialTreeNodeInfo {
    ReferenceFrame(ReferenceFrameNodeInfo),
    Scroll(ScrollableNodeInfo),
    Sticky(StickyNodeInfo),
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct StickyNodeInfo {
    pub frame_rect: LayoutRect,
    pub margins: SideOffsets2D<Option<f32>, LayoutPixel>,
    pub vertical_offset_bounds: StickyOffsetBounds,
    pub horizontal_offset_bounds: StickyOffsetBounds,
}

impl StickyNodeInfo {
    /// Calculate the sticky offset for this [`StickyNodeInfo`] given information about
    /// sticky positioning from its ancestors.
    ///
    /// This is originally taken from WebRender `SpatialTree` implementation.
    fn calculate_sticky_offset(
        &self,
        viewport_scroll_offset: &LayoutVector2D,
        viewport_rect: &LayoutRect,
    ) -> LayoutVector2D {
        if self.margins.top.is_none() &&
            self.margins.bottom.is_none() &&
            self.margins.left.is_none() &&
            self.margins.right.is_none()
        {
            return LayoutVector2D::zero();
        }

        // The viewport and margins of the item establishes the maximum amount that it can
        // be offset in order to keep it on screen. Since we care about the relationship
        // between the scrolled content and unscrolled viewport we adjust the viewport's
        // position by the scroll offset in order to work with their relative positions on the
        // page.
        let mut sticky_rect = self.frame_rect.translate(*viewport_scroll_offset);

        let mut sticky_offset = LayoutVector2D::zero();
        if let Some(margin) = self.margins.top {
            let top_viewport_edge = viewport_rect.min.y + margin;
            if sticky_rect.min.y < top_viewport_edge {
                // If the sticky rect is positioned above the top edge of the viewport (plus margin)
                // we move it down so that it is fully inside the viewport.
                sticky_offset.y = top_viewport_edge - sticky_rect.min.y;
            }
        }

        // If we don't have a sticky-top offset (sticky_offset.y == 0) then we check for
        // handling the bottom margin case. Note that the "don't have a sticky-top offset"
        // case includes the case where we *had* a sticky-top offset but we reduced it to
        // zero in the above block.
        if sticky_offset.y <= 0.0 &&
            let Some(margin) = self.margins.bottom
        {
            // If sticky_offset.y is nonzero that means we must have set it
            // in the sticky-top handling code above, so this item must have
            // both top and bottom sticky margins. We adjust the item's rect
            // by the top-sticky offset, and then combine any offset from
            // the bottom-sticky calculation into sticky_offset below.
            sticky_rect.min.y += sticky_offset.y;
            sticky_rect.max.y += sticky_offset.y;

            // Same as the above case, but inverted for bottom-sticky items. Here
            // we adjust items upwards, resulting in a negative sticky_offset.y,
            // or reduce the already-present upward adjustment, resulting in a positive
            // sticky_offset.y.
            let bottom_viewport_edge = viewport_rect.max.y - margin;
            if sticky_rect.max.y > bottom_viewport_edge {
                sticky_offset.y += bottom_viewport_edge - sticky_rect.max.y;
            }
        }

        // Same as above, but for the x-axis.
        if let Some(margin) = self.margins.left {
            let left_viewport_edge = viewport_rect.min.x + margin;
            if sticky_rect.min.x < left_viewport_edge {
                sticky_offset.x = left_viewport_edge - sticky_rect.min.x;
            }
        }

        if sticky_offset.x <= 0.0 &&
            let Some(margin) = self.margins.right
        {
            sticky_rect.min.x += sticky_offset.x;
            sticky_rect.max.x += sticky_offset.x;
            let right_viewport_edge = viewport_rect.max.x - margin;
            if sticky_rect.max.x > right_viewport_edge {
                sticky_offset.x += right_viewport_edge - sticky_rect.max.x;
            }
        }

        // The total "sticky offset" and the extra amount we computed as a result of
        // scrolling, stored in sticky_offset needs to be clamped to the provided bounds.
        let clamp =
            |value: f32, bounds: &StickyOffsetBounds| (value).max(bounds.min).min(bounds.max);
        sticky_offset.y = clamp(sticky_offset.y, &self.vertical_offset_bounds);
        sticky_offset.x = clamp(sticky_offset.x, &self.horizontal_offset_bounds);

        sticky_offset
    }
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct ReferenceFrameNodeInfo {
    pub origin: LayoutPoint,
    /// Origin of this frame relative to the document for bounding box queries.
    pub frame_origin_for_query: LayoutPoint,
    pub transform_style: TransformStyle,
    pub transform: FastLayoutTransform,
    pub kind: ReferenceFrameKind,
    /// Optional WebRender dynamic property binding key when this reference frame
    /// is driven off-main-thread by a compositor `transform` animation/transition.
    #[ignore_malloc_size_of = "webrender_api::PropertyBindingKey"]
    pub transform_property_binding_key: Option<PropertyBindingKey<LayoutTransform>>,
}

/// Data stored for nodes in the [ScrollTree] that actually scroll,
/// as opposed to reference frames and sticky nodes which do not.
#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct ScrollableNodeInfo {
    /// The external scroll id of this node, used to track
    /// it between successive re-layouts.
    pub external_id: ExternalScrollId,

    /// The content rectangle for this scroll node;
    pub content_rect: LayoutRect,

    /// The clip rectange for this scroll node.
    pub clip_rect: LayoutRect,

    /// Whether this `ScrollableNode` is sensitive to input events.
    pub scroll_sensitivity: AxesScrollSensitivity,

    /// The effective `touch-action` value for this node. The sensitivity above
    /// is already restricted accordingly (e.g. `pan-x` strips `InputEvents`
    /// from the y axis), so this field is only consulted to decide the axis
    /// lock policy at pan-start.
    pub touch_action: TouchAction,

    /// The current offset of this scroll node.
    pub offset: LayoutVector2D,

    /// Whether or not the scroll offset of this node has changed and it needs it's
    /// cached transformations invalidated.
    pub offset_changed: Cell<bool>,

    /// CSS Scroll Snap configuration and snap areas for this scroll container, if any.
    pub scroll_snap_info: Option<ScrollSnapContainerInfo>,
}

const SNAP_EPSILON: f32 = 0.01;
const MAX_PROXIMITY_THRESHOLD: f32 = 220.0;
const PROXIMITY_THRESHOLD_RATIO: f32 = 0.4;

#[derive(Clone, Copy)]
struct SnapAxisSpec {
    clip_len: f32,
    pad_start: f32,
    pad_end: f32,
    max_scroll: f32,
    strictness: ScrollSnapStrictness,
}

#[derive(Clone, Copy)]
enum AxisDirection {
    Any,
    Positive { from: f32, stop_cap: Option<f32> },
    Negative { from: f32, stop_cap: Option<f32> },
}

#[derive(Clone, Copy)]
struct AxisCandidate {
    pos: f32,
    area_idx: usize,
}

fn range_visible_in_snapport(area_min: f32, area_max: f32, sp_min: f32, sp_max: f32) -> bool {
    if area_max <= area_min {
        area_min >= sp_min - SNAP_EPSILON && area_min <= sp_max + SNAP_EPSILON
    } else {
        area_max > sp_min + SNAP_EPSILON && area_min < sp_max - SNAP_EPSILON
    }
}

impl SnapAxisSpec {
    fn snapport_len(&self) -> f32 {
        (self.clip_len - self.pad_start - self.pad_end).max(0.0)
    }

    fn snapport_range(&self, offset: f32) -> (f32, f32) {
        let start = offset + self.pad_start;
        let end = (offset + self.clip_len - self.pad_end).max(start);
        (start, end)
    }

    fn proximity_threshold(&self) -> f32 {
        (self.snapport_len() * PROXIMITY_THRESHOLD_RATIO).min(MAX_PROXIMITY_THRESHOLD)
    }

    fn align_offset(
        &self,
        area_min: f32,
        area_max: f32,
        align: ScrollSnapAxisAlignment,
    ) -> Option<f32> {
        let raw = match align {
            ScrollSnapAxisAlignment::None => return None,
            ScrollSnapAxisAlignment::Start => area_min - self.pad_start,
            ScrollSnapAxisAlignment::End => area_max - (self.clip_len - self.pad_end),
            ScrollSnapAxisAlignment::Center => {
                (area_min + area_max) * 0.5 - (self.pad_start + self.clip_len - self.pad_end) * 0.5
            },
        };
        Some(raw.clamp(0.0, self.max_scroll))
    }

    fn covering_range(
        &self,
        area_min: f32,
        area_max: f32,
        align: ScrollSnapAxisAlignment,
    ) -> Option<(f32, f32)> {
        if align == ScrollSnapAxisAlignment::None {
            return None;
        }
        let snapport_len = self.snapport_len();
        if snapport_len <= 0.0 || (area_max - area_min) <= snapport_len + SNAP_EPSILON {
            return None;
        }
        let raw_min = area_min - self.pad_start;
        let raw_max = area_max - (self.clip_len - self.pad_end);
        if raw_max < -SNAP_EPSILON || raw_min > self.max_scroll + SNAP_EPSILON {
            return None;
        }
        let cover_min = raw_min.clamp(0.0, self.max_scroll);
        let cover_max = raw_max.clamp(0.0, self.max_scroll);
        Some((cover_min.min(cover_max), cover_min.max(cover_max)))
    }
}

impl AxisDirection {
    fn allows(&self, pos: f32) -> bool {
        match *self {
            Self::Any => true,
            Self::Positive { from, stop_cap } => {
                pos > from + SNAP_EPSILON && stop_cap.is_none_or(|cap| pos <= cap + SNAP_EPSILON)
            },
            Self::Negative { from, stop_cap } => {
                pos < from - SNAP_EPSILON && stop_cap.is_none_or(|cap| pos >= cap - SNAP_EPSILON)
            },
        }
    }

    fn effective_target(&self, target: f32) -> f32 {
        match *self {
            Self::Any => target,
            Self::Positive { stop_cap, .. } | Self::Negative { stop_cap, .. } => {
                stop_cap.unwrap_or(target)
            },
        }
    }

    fn clip_range(&self, min_v: f32, max_v: f32) -> Option<(f32, f32)> {
        let (lo, hi) = match *self {
            Self::Any => (min_v, max_v),
            Self::Positive { from, stop_cap } => {
                let lo = min_v.max(from + SNAP_EPSILON);
                let hi = stop_cap.map_or(max_v, |cap| max_v.min(cap));
                (lo, hi)
            },
            Self::Negative { from, stop_cap } => {
                let lo = stop_cap.map_or(min_v, |cap| min_v.max(cap));
                let hi = max_v.min(from - SNAP_EPSILON);
                (lo, hi)
            },
        };
        (lo <= hi + SNAP_EPSILON).then(|| (lo.min(hi), lo.max(hi)))
    }
}

impl ScrollableNodeInfo {
    fn axis_bounds(area: &ScrollSnapArea, is_x: bool) -> (f32, f32, ScrollSnapAxisAlignment) {
        if is_x {
            (area.rect.min.x, area.rect.max.x, area.align_x)
        } else {
            (area.rect.min.y, area.rect.max.y, area.align_y)
        }
    }

    fn compute_axis_direction(
        snap_info: &ScrollSnapContainerInfo,
        spec: SnapAxisSpec,
        is_x: bool,
        target: f32,
        intent: SnapScrollIntent,
        eligible_mask: &[bool],
    ) -> AxisDirection {
        let SnapScrollIntent::Directional { from } = intent else {
            return AxisDirection::Any;
        };
        let from_v = (if is_x { from.x } else { from.y }).clamp(0.0, spec.max_scroll);
        let delta = target - from_v;
        if delta.abs() <= SNAP_EPSILON {
            return AxisDirection::Any;
        }
        let positive = delta > 0.0;
        let mut best_stop: Option<f32> = None;

        for (idx, area) in snap_info.snap_areas.iter().enumerate() {
            if !eligible_mask[idx] || area.stop != ScrollSnapStop::Always {
                continue;
            }
            let (area_min, area_max, align) = Self::axis_bounds(area, is_x);
            let Some(pos) = spec.align_offset(area_min, area_max, align) else {
                continue;
            };
            let strictly_between = if positive {
                pos > from_v + SNAP_EPSILON && pos < target - SNAP_EPSILON
            } else {
                pos < from_v - SNAP_EPSILON && pos > target + SNAP_EPSILON
            };
            if strictly_between {
                best_stop = Some(match best_stop {
                    None => pos,
                    Some(prev) => {
                        if positive {
                            prev.min(pos)
                        } else {
                            prev.max(pos)
                        }
                    },
                });
            }
        }

        if positive {
            AxisDirection::Positive {
                from: from_v,
                stop_cap: best_stop,
            }
        } else {
            AxisDirection::Negative {
                from: from_v,
                stop_cap: best_stop,
            }
        }
    }

    fn collect_axis_candidates(
        snap_info: &ScrollSnapContainerInfo,
        spec: SnapAxisSpec,
        is_x: bool,
        effective_target: f32,
        dir: AxisDirection,
        eligible_mask: &[bool],
    ) -> Vec<AxisCandidate> {
        let mut candidates = Vec::new();
        for (idx, area) in snap_info.snap_areas.iter().enumerate() {
            if !eligible_mask[idx] {
                continue;
            }
            let (area_min, area_max, align) = Self::axis_bounds(area, is_x);
            if let Some(pos) = spec.align_offset(area_min, area_max, align) &&
                dir.allows(pos)
            {
                candidates.push(AxisCandidate { pos, area_idx: idx });
            }

            let Some((cover_min, cover_max)) = spec.covering_range(area_min, area_max, align)
            else {
                continue;
            };
            let Some((clipped_min, clipped_max)) = dir.clip_range(cover_min, cover_max) else {
                continue;
            };

            let probe = effective_target.clamp(clipped_min, clipped_max);
            let (sp_min, sp_max) = spec.snapport_range(probe);
            let mut intruded = false;
            for (other_idx, other) in snap_info.snap_areas.iter().enumerate() {
                if other_idx == idx || !eligible_mask[other_idx] {
                    continue;
                }
                let (o_min, o_max, o_align) = Self::axis_bounds(other, is_x);
                if o_align == ScrollSnapAxisAlignment::None {
                    continue;
                }
                if range_visible_in_snapport(o_min, o_max, sp_min, sp_max) {
                    intruded = true;
                    let b1 = (o_max - spec.pad_start).clamp(clipped_min, clipped_max);
                    if dir.allows(b1) {
                        candidates.push(AxisCandidate {
                            pos: b1,
                            area_idx: idx,
                        });
                    }
                    let b2 =
                        (o_min - (spec.clip_len - spec.pad_end)).clamp(clipped_min, clipped_max);
                    if dir.allows(b2) {
                        candidates.push(AxisCandidate {
                            pos: b2,
                            area_idx: idx,
                        });
                    }
                }
            }
            if !intruded && dir.allows(probe) {
                candidates.push(AxisCandidate {
                    pos: probe,
                    area_idx: idx,
                });
            }
        }
        candidates
    }

    fn snap_single_axis(
        snap_info: &ScrollSnapContainerInfo,
        spec: SnapAxisSpec,
        cross_spec: SnapAxisSpec,
        is_x: bool,
        target: f32,
        cross_offset: f32,
        intent: SnapScrollIntent,
    ) -> f32 {
        if spec.strictness == ScrollSnapStrictness::None || spec.max_scroll <= 0.0 {
            return target;
        }
        let (cross_sp_min, cross_sp_max) = cross_spec.snapport_range(cross_offset);
        let mut visible_mask = vec![false; snap_info.snap_areas.len()];
        let mut any_visible = false;
        let mut aligned_mask = vec![false; snap_info.snap_areas.len()];

        for (idx, area) in snap_info.snap_areas.iter().enumerate() {
            let (_, _, align) = Self::axis_bounds(area, is_x);
            if align == ScrollSnapAxisAlignment::None {
                continue;
            }
            aligned_mask[idx] = true;
            let (c_min, c_max, _) = Self::axis_bounds(area, !is_x);
            if range_visible_in_snapport(c_min, c_max, cross_sp_min, cross_sp_max) {
                visible_mask[idx] = true;
                any_visible = true;
            }
        }

        let eligible_mask = if any_visible {
            &visible_mask
        } else {
            &aligned_mask
        };
        if !eligible_mask.iter().any(|&v| v) {
            return target;
        }

        let dir =
            Self::compute_axis_direction(snap_info, spec, is_x, target, intent, eligible_mask);
        let eff_target = dir.effective_target(target);
        let candidates =
            Self::collect_axis_candidates(snap_info, spec, is_x, eff_target, dir, eligible_mask);

        let best = candidates.iter().min_by(|a, b| {
            let da = (a.pos - eff_target).abs();
            let db = (b.pos - eff_target).abs();
            da.total_cmp(&db)
        });

        let chosen = match best {
            Some(c) => c.pos,
            None => match (dir, spec.strictness) {
                (AxisDirection::Any, _) |
                (_, ScrollSnapStrictness::Proximity | ScrollSnapStrictness::None) => return target,
                (
                    AxisDirection::Positive { from, .. } | AxisDirection::Negative { from, .. },
                    ScrollSnapStrictness::Mandatory,
                ) => {
                    // No snap position strictly ahead in the scroll direction: keep `from` if
                    // valid (including covering ranges), else choose closest valid snap point.
                    let all_cands = Self::collect_axis_candidates(
                        snap_info,
                        spec,
                        is_x,
                        from,
                        AxisDirection::Any,
                        eligible_mask,
                    );
                    if all_cands
                        .iter()
                        .any(|c| (c.pos - from).abs() <= SNAP_EPSILON)
                    {
                        return from;
                    }
                    all_cands
                        .iter()
                        .min_by(|a, b| (a.pos - from).abs().total_cmp(&(b.pos - from).abs()))
                        .map_or(target, |c| c.pos)
                },
            },
        };

        if spec.strictness == ScrollSnapStrictness::Proximity &&
            (chosen - eff_target).abs() > spec.proximity_threshold() + SNAP_EPSILON
        {
            target
        } else {
            chosen
        }
    }

    fn compute_snapped_offset_internal(
        &self,
        target_offset: LayoutVector2D,
        intent: SnapScrollIntent,
        mandatory_only: bool,
    ) -> LayoutVector2D {
        let scrollable_size = self.scrollable_size();
        let max_x = scrollable_size.width.max(0.0);
        let max_y = scrollable_size.height.max(0.0);
        let clamped = LayoutVector2D::new(
            target_offset.x.clamp(0.0, max_x),
            target_offset.y.clamp(0.0, max_y),
        );

        let Some(ref snap_info) = self.scroll_snap_info else {
            return clamped;
        };
        if snap_info.snap_areas.is_empty() {
            return clamped;
        }

        let effective_strictness = |s: ScrollSnapStrictness| {
            if mandatory_only && s != ScrollSnapStrictness::Mandatory {
                ScrollSnapStrictness::None
            } else {
                s
            }
        };

        let x_spec = SnapAxisSpec {
            clip_len: self.clip_rect.width(),
            pad_start: snap_info.scroll_padding.left,
            pad_end: snap_info.scroll_padding.right,
            max_scroll: max_x,
            strictness: effective_strictness(snap_info.x_strictness),
        };
        let y_spec = SnapAxisSpec {
            clip_len: self.clip_rect.height(),
            pad_start: snap_info.scroll_padding.top,
            pad_end: snap_info.scroll_padding.bottom,
            max_scroll: max_y,
            strictness: effective_strictness(snap_info.y_strictness),
        };

        let snap_x = x_spec.strictness != ScrollSnapStrictness::None && max_x > 0.0;
        let snap_y = y_spec.strictness != ScrollSnapStrictness::None && max_y > 0.0;

        match (snap_x, snap_y) {
            (false, false) => clamped,
            (true, false) => LayoutVector2D::new(
                Self::snap_single_axis(
                    snap_info, x_spec, y_spec, true, clamped.x, clamped.y, intent,
                ),
                clamped.y,
            ),
            (false, true) => LayoutVector2D::new(
                clamped.x,
                Self::snap_single_axis(
                    snap_info, y_spec, x_spec, false, clamped.y, clamped.x, intent,
                ),
            ),
            (true, true) => {
                let x_aligned: Vec<bool> = snap_info
                    .snap_areas
                    .iter()
                    .map(|a| a.align_x != ScrollSnapAxisAlignment::None)
                    .collect();
                let y_aligned: Vec<bool> = snap_info
                    .snap_areas
                    .iter()
                    .map(|a| a.align_y != ScrollSnapAxisAlignment::None)
                    .collect();

                if !x_aligned.iter().any(|&v| v) {
                    return LayoutVector2D::new(
                        clamped.x,
                        Self::snap_single_axis(
                            snap_info, y_spec, x_spec, false, clamped.y, clamped.x, intent,
                        ),
                    );
                }
                if !y_aligned.iter().any(|&v| v) {
                    return LayoutVector2D::new(
                        Self::snap_single_axis(
                            snap_info, x_spec, y_spec, true, clamped.x, clamped.y, intent,
                        ),
                        clamped.y,
                    );
                }

                let x_dir = Self::compute_axis_direction(
                    snap_info, x_spec, true, clamped.x, intent, &x_aligned,
                );
                let y_dir = Self::compute_axis_direction(
                    snap_info, y_spec, false, clamped.y, intent, &y_aligned,
                );
                let eff_x = x_dir.effective_target(clamped.x);
                let eff_y = y_dir.effective_target(clamped.y);

                let mut x_cands = Self::collect_axis_candidates(
                    snap_info, x_spec, true, eff_x, x_dir, &x_aligned,
                );
                let mut y_cands = Self::collect_axis_candidates(
                    snap_info, y_spec, false, eff_y, y_dir, &y_aligned,
                );

                // Handle empty directional candidates on an axis according to strictness.
                let mut x_fallback_unmoved = false;
                if x_cands.is_empty() {
                    if x_spec.strictness == ScrollSnapStrictness::Mandatory {
                        let fallback_pos = match x_dir {
                            AxisDirection::Positive { from, .. } |
                            AxisDirection::Negative { from, .. } => from,
                            AxisDirection::Any => eff_x,
                        };
                        x_cands = Self::collect_axis_candidates(
                            snap_info,
                            x_spec,
                            true,
                            fallback_pos,
                            AxisDirection::Any,
                            &x_aligned,
                        );
                        x_fallback_unmoved = true;
                    }
                }
                let mut y_fallback_unmoved = false;
                if y_cands.is_empty() {
                    if y_spec.strictness == ScrollSnapStrictness::Mandatory {
                        let fallback_pos = match y_dir {
                            AxisDirection::Positive { from, .. } |
                            AxisDirection::Negative { from, .. } => from,
                            AxisDirection::Any => eff_y,
                        };
                        y_cands = Self::collect_axis_candidates(
                            snap_info,
                            y_spec,
                            false,
                            fallback_pos,
                            AxisDirection::Any,
                            &y_aligned,
                        );
                        y_fallback_unmoved = true;
                    }
                }

                if x_cands.is_empty() && y_cands.is_empty() {
                    return clamped;
                }
                if x_cands.is_empty() {
                    return LayoutVector2D::new(
                        clamped.x,
                        Self::snap_single_axis(
                            snap_info, y_spec, x_spec, false, clamped.y, clamped.x, intent,
                        ),
                    );
                }
                if y_cands.is_empty() {
                    return LayoutVector2D::new(
                        Self::snap_single_axis(
                            snap_info, x_spec, y_spec, true, clamped.x, clamped.y, intent,
                        ),
                        clamped.y,
                    );
                }

                let target_ref_x = if x_fallback_unmoved {
                    match x_dir {
                        AxisDirection::Positive { from, .. } |
                        AxisDirection::Negative { from, .. } => from,
                        AxisDirection::Any => eff_x,
                    }
                } else {
                    eff_x
                };
                let target_ref_y = if y_fallback_unmoved {
                    match y_dir {
                        AxisDirection::Positive { from, .. } |
                        AxisDirection::Negative { from, .. } => from,
                        AxisDirection::Any => eff_y,
                    }
                } else {
                    eff_y
                };

                let mut best_pair: Option<(f32, f32, f32)> = None;
                for xc in &x_cands {
                    let x_area = &snap_info.snap_areas[xc.area_idx];
                    let (sp_x_min, sp_x_max) = x_spec.snapport_range(xc.pos);
                    for yc in &y_cands {
                        let y_area = &snap_info.snap_areas[yc.area_idx];
                        let (sp_y_min, sp_y_max) = y_spec.snapport_range(yc.pos);
                        let x_area_visible_in_y = range_visible_in_snapport(
                            x_area.rect.min.y,
                            x_area.rect.max.y,
                            sp_y_min,
                            sp_y_max,
                        );
                        let y_area_visible_in_x = range_visible_in_snapport(
                            y_area.rect.min.x,
                            y_area.rect.max.x,
                            sp_x_min,
                            sp_x_max,
                        );
                        if !x_area_visible_in_y || !y_area_visible_in_x {
                            continue;
                        }
                        let dx = xc.pos - target_ref_x;
                        let dy = yc.pos - target_ref_y;
                        let dist2 = dx * dx + dy * dy;
                        if best_pair.is_none_or(|(_, _, best_d2)| dist2 < best_d2) {
                            best_pair = Some((xc.pos, yc.pos, dist2));
                        }
                    }
                }

                let (mut snapped_x, mut snapped_y) = match best_pair {
                    Some((x, y, _)) => (x, y),
                    None => (
                        Self::snap_single_axis(
                            snap_info, x_spec, y_spec, true, clamped.x, clamped.y, intent,
                        ),
                        Self::snap_single_axis(
                            snap_info, y_spec, x_spec, false, clamped.y, clamped.x, intent,
                        ),
                    ),
                };

                if x_spec.strictness == ScrollSnapStrictness::Proximity &&
                    (snapped_x - eff_x).abs() > x_spec.proximity_threshold() + SNAP_EPSILON
                {
                    snapped_x = clamped.x;
                }
                if y_spec.strictness == ScrollSnapStrictness::Proximity &&
                    (snapped_y - eff_y).abs() > y_spec.proximity_threshold() + SNAP_EPSILON
                {
                    snapped_y = clamped.y;
                }

                LayoutVector2D::new(snapped_x, snapped_y)
            },
        }
    }

    /// Compute the CSS Scroll Snap target offset for `target_offset` according to `intent`.
    pub fn compute_snapped_offset(
        &self,
        target_offset: LayoutVector2D,
        intent: SnapScrollIntent,
    ) -> LayoutVector2D {
        self.compute_snapped_offset_internal(target_offset, intent, false)
    }
}

impl ScrollableNodeInfo {
    fn scroll_to_offset(
        &mut self,
        new_offset: LayoutVector2D,
        context: ScrollType,
    ) -> Option<LayoutVector2D> {
        if !self.scroll_sensitivity.x.contains(context) &&
            !self.scroll_sensitivity.y.contains(context)
        {
            return None;
        }

        let scrollable_size = self.scrollable_size();
        let original_layer_scroll_offset = self.offset;

        if scrollable_size.width > 0. && self.scroll_sensitivity.x.contains(context) {
            self.offset.x = new_offset.x.clamp(0.0, scrollable_size.width);
        }

        if scrollable_size.height > 0. && self.scroll_sensitivity.y.contains(context) {
            self.offset.y = new_offset.y.clamp(0.0, scrollable_size.height);
        }

        if self.offset != original_layer_scroll_offset {
            self.offset_changed.set(true);
            Some(self.offset)
        } else {
            None
        }
    }

    fn compute_webrender_target(
        &self,
        scroll_location: ScrollLocation,
        context: ScrollType,
    ) -> Option<LayoutVector2D> {
        if !self.scroll_sensitivity.x.contains(context) &&
            !self.scroll_sensitivity.y.contains(context)
        {
            return None;
        }

        let scrollable_size = self.scrollable_size();
        let x_allowed = scrollable_size.width > 0. && self.scroll_sensitivity.x.contains(context);
        let y_allowed = scrollable_size.height > 0. && self.scroll_sensitivity.y.contains(context);

        let (raw_target, intent) = match scroll_location {
            ScrollLocation::Delta(delta) => (
                LayoutVector2D::new(
                    if x_allowed {
                        self.offset.x + delta.x
                    } else {
                        self.offset.x
                    },
                    if y_allowed {
                        self.offset.y + delta.y
                    } else {
                        self.offset.y
                    },
                ),
                SnapScrollIntent::Directional { from: self.offset },
            ),
            ScrollLocation::Start => (
                LayoutVector2D::new(self.offset.x, if y_allowed { 0.0 } else { self.offset.y }),
                SnapScrollIntent::TargetOnly,
            ),
            ScrollLocation::End => (
                LayoutVector2D::new(
                    self.offset.x,
                    if y_allowed {
                        scrollable_size.height
                    } else {
                        self.offset.y
                    },
                ),
                SnapScrollIntent::TargetOnly,
            ),
        };

        let snapped = self.compute_snapped_offset(raw_target, intent);
        let mut final_target = self.offset;
        if x_allowed {
            final_target.x = snapped.x.clamp(0.0, scrollable_size.width);
        }
        if y_allowed {
            final_target.y = snapped.y.clamp(0.0, scrollable_size.height);
        }
        if final_target != self.offset {
            Some(final_target)
        } else {
            None
        }
    }

    fn preview_delta_scroll(
        &self,
        delta: LayoutVector2D,
        context: ScrollType,
    ) -> Option<ScrollDeltaPreview> {
        let new_offset = self.compute_webrender_target(ScrollLocation::Delta(delta), context)?;
        let (x_strictness, y_strictness) = self.scroll_snap_info.as_ref().map_or(
            (ScrollSnapStrictness::None, ScrollSnapStrictness::None),
            |info| (info.x_strictness, info.y_strictness),
        );
        Some(ScrollDeltaPreview {
            external_id: self.external_id,
            old_offset: self.offset,
            new_offset,
            x_strictness,
            y_strictness,
        })
    }

    fn scroll_to_webrender_location(
        &mut self,
        scroll_location: ScrollLocation,
        context: ScrollType,
    ) -> Option<LayoutVector2D> {
        let final_target = self.compute_webrender_target(scroll_location, context)?;
        self.scroll_to_offset(final_target, context)
    }
}

impl ScrollableNodeInfo {
    fn scrollable_size(&self) -> LayoutSize {
        self.content_rect.size() - self.clip_rect.size()
    }
}

/// A cached of transforms of a particular [`ScrollTree`] node in both directions:
/// mapping from node-relative points to root-relative points and vice-versa.
///
/// Potential ideas for improvement:
///  - Test optimizing simple translations to avoid having to do full matrix
///    multiplication when transforms are not involved.
#[derive(Clone, Copy, Debug, Default, Deserialize, MallocSizeOf, Serialize)]
pub struct ScrollTreeNodeTransformationCache {
    node_to_root_transform: FastLayoutTransform,
    root_to_node_transform: Option<FastLayoutTransform>,
    nearest_scrolling_ancestor_offset: LayoutVector2D,
    nearest_scrolling_ancestor_viewport: LayoutRect,
    cumulative_sticky_offsets: LayoutVector2D,
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
/// A node in a tree of scroll nodes. This may either be a scrollable
/// node which responds to scroll events or a non-scrollable one.
pub struct ScrollTreeNode {
    /// The index of the parent of this node in the tree. If this is
    /// None then this is the root node.
    pub parent: Option<ScrollTreeNodeId>,

    /// The children of this [`ScrollTreeNode`].
    pub children: Vec<ScrollTreeNodeId>,

    /// The WebRender id, which is filled in when this tree is serialiezd
    /// into a WebRender display list.
    pub webrender_id: Option<SpatialId>,

    /// Specific information about this node, depending on whether it is a scroll node
    /// or a reference frame.
    pub info: SpatialTreeNodeInfo,

    /// Cached transformation information that's used to do things like hit testing
    /// and viewport bounding box calculation.
    transformation_cache: Cell<Option<ScrollTreeNodeTransformationCache>>,
}

impl ScrollTreeNode {
    /// Get the WebRender [`SpatialId`] for the given [`ScrollNodeId`]. This will
    /// panic if [`ScrollTree::build_display_list`] has not been called yet.
    pub fn webrender_id(&self) -> SpatialId {
        self.webrender_id
            .expect("Should have called ScrollTree::build_display_list before querying SpatialId")
    }

    /// Get the external id of this node.
    pub fn external_id(&self) -> Option<ExternalScrollId> {
        match self.info {
            SpatialTreeNodeInfo::Scroll(ref info) => Some(info.external_id),
            _ => None,
        }
    }

    /// Get the offset id of this node if it applies.
    pub fn offset(&self) -> Option<LayoutVector2D> {
        match self.info {
            SpatialTreeNodeInfo::Scroll(ref info) => Some(info.offset),
            _ => None,
        }
    }

    /// Scroll this node given a WebRender ScrollLocation. Returns a tuple that can
    /// be used to scroll an individual WebRender scroll frame if the operation
    /// actually changed an offset.
    fn scroll(
        &mut self,
        scroll_location: ScrollLocation,
        context: ScrollType,
    ) -> Option<(ExternalScrollId, LayoutVector2D)> {
        let SpatialTreeNodeInfo::Scroll(ref mut info) = self.info else {
            return None;
        };

        info.scroll_to_webrender_location(scroll_location, context)
            .map(|location| (info.external_id, location))
    }

    pub fn debug_print(&self, print_tree: &mut PrintTree, node_index: usize) {
        match &self.info {
            SpatialTreeNodeInfo::ReferenceFrame(info) => {
                print_tree.new_level(format!(
                    "Reference Frame({node_index}): webrender_id={:?}\
                        \norigin: {:?}\
                        \ntransform_style: {:?}\
                        \ntransform: {:?}\
                        \nkind: {:?}",
                    self.webrender_id, info.origin, info.transform_style, info.transform, info.kind,
                ));
            },
            SpatialTreeNodeInfo::Scroll(info) => {
                print_tree.new_level(format!(
                    "Scroll Frame({node_index}): webrender_id={:?}\
                        \nexternal_id: {:?}\
                        \ncontent_rect: {:?}\
                        \nclip_rect: {:?}\
                        \nscroll_sensitivity: {:?}\
                        \noffset: {:?}",
                    self.webrender_id,
                    info.external_id,
                    info.content_rect,
                    info.clip_rect,
                    info.scroll_sensitivity,
                    info.offset,
                ));
            },
            SpatialTreeNodeInfo::Sticky(info) => {
                print_tree.new_level(format!(
                    "Sticky Frame({node_index}): webrender_id={:?}\
                        \nframe_rect: {:?}\
                        \nmargins: {:?}\
                        \nhorizontal_offset_bounds: {:?}\
                        \nvertical_offset_bounds: {:?}",
                    self.webrender_id,
                    info.frame_rect,
                    info.margins,
                    info.horizontal_offset_bounds,
                    info.vertical_offset_bounds,
                ));
            },
        };
    }

    fn invalidate_cached_transforms(&self, scroll_tree: &ScrollTree, ancestors_invalid: bool) {
        let node_invalid = match &self.info {
            SpatialTreeNodeInfo::Scroll(info) => info.offset_changed.take(),
            _ => false,
        };

        let invalid = node_invalid || ancestors_invalid;
        if invalid {
            self.transformation_cache.set(None);
        }

        for child_id in &self.children {
            if let Some(child_node) = scroll_tree.get_node_checked(*child_id) {
                child_node.invalidate_cached_transforms(scroll_tree, invalid);
            }
        }
    }
}

/// A tree of spatial nodes, which mirrors the spatial nodes in the WebRender
/// display list, except these are used for scrolling in `Paint` so that
/// new offsets can be sent to WebRender.
#[derive(Clone, Debug, Default, Deserialize, MallocSizeOf, Serialize)]
pub struct ScrollTree {
    /// A list of `Paint`-side scroll nodes that describe the tree
    /// of WebRender spatial nodes, used by `Paint` to scroll the
    /// contents of the display list.
    pub nodes: Vec<ScrollTreeNode>,
}

impl ScrollTree {
    /// Add a scroll node to this ScrollTree returning the id of the new node.
    pub fn add_scroll_tree_node(
        &mut self,
        parent: Option<ScrollTreeNodeId>,
        info: SpatialTreeNodeInfo,
    ) -> ScrollTreeNodeId {
        self.nodes.push(ScrollTreeNode {
            parent,
            children: Vec::new(),
            webrender_id: None,
            info,
            transformation_cache: Cell::default(),
        });

        let new_node_id = ScrollTreeNodeId {
            index: self.nodes.len() - 1,
        };

        if let Some(parent_id) = parent {
            self.get_node_mut(parent_id).children.push(new_node_id);
        }

        new_node_id
    }

    /// Once WebRender display list construction is complete for this [`ScrollTree`], update
    /// the mapping of nodes to WebRender [`SpatialId`]s.
    pub fn update_mapping(&mut self, mapping: Vec<SpatialId>) {
        for (spatial_id, node) in mapping.into_iter().zip(self.nodes.iter_mut()) {
            node.webrender_id = Some(spatial_id);
        }
    }

    /// Get a mutable reference to the node with the given index.
    pub fn get_node_mut(&mut self, id: ScrollTreeNodeId) -> &mut ScrollTreeNode {
        &mut self.nodes[id.index]
    }

    /// Get a checked mutable reference to the node with the given index.
    pub fn get_node_mut_checked(&mut self, id: ScrollTreeNodeId) -> Option<&mut ScrollTreeNode> {
        self.nodes.get_mut(id.index)
    }

    /// Get an immutable reference to the node with the given index.
    pub fn get_node(&self, id: ScrollTreeNodeId) -> &ScrollTreeNode {
        &self.nodes[id.index]
    }

    /// Get a checked immutable reference to the node with the given index.
    pub fn get_node_checked(&self, id: ScrollTreeNodeId) -> Option<&ScrollTreeNode> {
        self.nodes.get(id.index)
    }

    /// Get the WebRender [`SpatialId`] for the given [`ScrollNodeId`]. This will
    /// panic if [`ScrollTree::build_display_list`] has not been called yet.
    pub fn webrender_id(&self, id: ScrollTreeNodeId) -> SpatialId {
        self.get_node(id).webrender_id()
    }

    pub fn scroll_node_or_ancestor_inner(
        &mut self,
        scroll_node_id: ScrollTreeNodeId,
        scroll_location: ScrollLocation,
        context: ScrollType,
    ) -> Option<(ExternalScrollId, LayoutVector2D)> {
        let parent = {
            let node = self.get_node_mut_checked(scroll_node_id)?;
            let result = node.scroll(scroll_location, context);
            if result.is_some() {
                return result;
            }
            node.parent
        };

        parent
            .and_then(|parent| self.scroll_node_or_ancestor_inner(parent, scroll_location, context))
    }

    fn node_with_external_scroll_node_id(
        &self,
        external_id: ExternalScrollId,
    ) -> Option<ScrollTreeNodeId> {
        self.nodes
            .iter()
            .enumerate()
            .find_map(|(index, node)| match &node.info {
                SpatialTreeNodeInfo::Scroll(info) if info.external_id == external_id => {
                    Some(ScrollTreeNodeId { index })
                },
                _ => None,
            })
    }

    /// Look up the [`TouchAction`] and the structurally scrollable axes
    /// for the scroll node with the given [`ExternalScrollId`].
    /// Used by the compositor at pan-start to decide the axis-lock policy.
    pub fn touch_action_and_scrollable_axes_for(
        &self,
        external_id: ExternalScrollId,
    ) -> Option<(TouchAction, bool, bool)> {
        let node_id = self.node_with_external_scroll_node_id(external_id)?;
        let SpatialTreeNodeInfo::Scroll(info) = &self.get_node(node_id).info else {
            return None;
        };
        let scrollable_size = info.scrollable_size();
        Some((
            info.touch_action,
            scrollable_size.width > 0.,
            scrollable_size.height > 0.,
        ))
    }

    fn preview_scroll_delta_inner(
        &self,
        scroll_node_id: ScrollTreeNodeId,
        delta: LayoutVector2D,
        context: ScrollType,
    ) -> Option<ScrollDeltaPreview> {
        let node = self.get_node_checked(scroll_node_id)?;
        if let SpatialTreeNodeInfo::Scroll(ref info) = node.info &&
            let Some(preview) = info.preview_delta_scroll(delta, context)
        {
            return Some(preview);
        }
        node.parent
            .and_then(|parent| self.preview_scroll_delta_inner(parent, delta, context))
    }

    /// Preview which scroll node would scroll and what scroll offset (including snap)
    /// would result from `delta` on `external_id` or its nearest scrollable ancestor,
    /// without mutating the tree.
    pub fn preview_scroll_delta_node_or_ancestor(
        &self,
        external_id: ExternalScrollId,
        delta: LayoutVector2D,
        context: ScrollType,
    ) -> Option<ScrollDeltaPreview> {
        let scroll_node_id = self.node_with_external_scroll_node_id(external_id)?;
        self.preview_scroll_delta_inner(scroll_node_id, delta, context)
    }

    /// Scroll the scroll node with the given [`ExternalScrollId`] on this scroll tree. If
    /// the node cannot be scrolled, because it's already scrolled to the maximum scroll
    /// extent, try to scroll an ancestor of this node. Returns the node scrolled and the
    /// new offset if a scroll was performed, otherwise returns None.
    pub fn scroll_node_or_ancestor(
        &mut self,
        external_id: ExternalScrollId,
        scroll_location: ScrollLocation,
        context: ScrollType,
    ) -> Option<(ExternalScrollId, LayoutVector2D)> {
        let scroll_node_id = self.node_with_external_scroll_node_id(external_id)?;
        let result = self.scroll_node_or_ancestor_inner(scroll_node_id, scroll_location, context);
        if result.is_some() {
            self.invalidate_cached_transforms();
        }
        result
    }

    /// Given an [`ExternalScrollId`] and an offset, update the scroll offset of the scroll node
    /// with the given id.
    pub fn set_scroll_offset_for_node_with_external_scroll_id(
        &mut self,
        external_scroll_id: ExternalScrollId,
        offset: LayoutVector2D,
        context: ScrollType,
    ) -> Option<LayoutVector2D> {
        let result = self.nodes.iter_mut().find_map(|node| match node.info {
            SpatialTreeNodeInfo::Scroll(ref mut scroll_info)
                if scroll_info.external_id == external_scroll_id =>
            {
                scroll_info.scroll_to_offset(offset, context)
            },
            _ => None,
        });

        if result.is_some() {
            self.invalidate_cached_transforms();
        }

        result
    }

    /// Given a set of all scroll offsets coming from the Servo renderer, update all of the offsets
    /// for nodes that actually exist in this tree.
    ///
    /// Returns a map of all scroll offsets which were actually set.
    pub fn set_all_scroll_offsets(
        &mut self,
        offsets: &FxHashMap<ExternalScrollId, LayoutVector2D>,
    ) -> FxHashMap<ExternalScrollId, LayoutVector2D> {
        let mut result = FxHashMap::default();
        for node in self.nodes.iter_mut() {
            if let SpatialTreeNodeInfo::Scroll(ref mut scroll_info) = node.info &&
                let Some(offset) = offsets.get(&scroll_info.external_id) &&
                let Some(result_offset) =
                    scroll_info.scroll_to_offset(*offset, ScrollType::Script)
            {
                result.insert(scroll_info.external_id, result_offset);
            }
        }

        if !result.is_empty() {
            self.invalidate_cached_transforms();
        }

        result
    }

    /// Set the offsets of all scrolling nodes in this tree to 0.
    pub fn reset_all_scroll_offsets(&mut self) {
        for node in self.nodes.iter_mut() {
            if let SpatialTreeNodeInfo::Scroll(ref mut scroll_info) = node.info {
                scroll_info.scroll_to_offset(LayoutVector2D::zero(), ScrollType::Script);
            }
        }

        self.invalidate_cached_transforms();
    }

    /// Collect all of the scroll offsets of the scrolling nodes of this tree into a
    /// [`HashMap`] which can be applied to another tree.
    pub fn scroll_offsets(&self) -> FxHashMap<ExternalScrollId, LayoutVector2D> {
        HashMap::from_iter(self.nodes.iter().filter_map(|node| match node.info {
            SpatialTreeNodeInfo::Scroll(ref scroll_info) => {
                Some((scroll_info.external_id, scroll_info.offset))
            },
            _ => None,
        }))
    }

    /// Get the scroll offset for the given [`ExternalScrollId`] or `None` if that node cannot
    /// be found in the tree.
    pub fn scroll_offset(&self, id: ExternalScrollId) -> Option<LayoutVector2D> {
        self.nodes.iter().find_map(|node| match node.info {
            SpatialTreeNodeInfo::Scroll(ref info) if info.external_id == id => Some(info.offset),
            _ => None,
        })
    }

    /// Attach or update [`ScrollSnapContainerInfo`] on a [`ScrollTreeNodeId`].
    pub fn set_scroll_snap_info(
        &mut self,
        node_id: ScrollTreeNodeId,
        info: ScrollSnapContainerInfo,
    ) {
        if let SpatialTreeNodeInfo::Scroll(ref mut scroll_info) = self.get_node_mut(node_id).info {
            scroll_info.scroll_snap_info = Some(info);
        }
    }

    /// Register a [`ScrollSnapArea`] on the [`ScrollTreeNodeId`] scroll container.
    pub fn add_snap_area(&mut self, node_id: ScrollTreeNodeId, area: ScrollSnapArea) {
        if let SpatialTreeNodeInfo::Scroll(ref mut scroll_info) = self.get_node_mut(node_id).info &&
            let Some(ref mut snap_info) = scroll_info.scroll_snap_info
        {
            snap_info.snap_areas.push(area);
        }
    }

    /// Return the resolved `scroll-padding` for `external_id`, or zeros if none.
    pub fn scroll_padding_for_node(
        &self,
        external_id: ExternalScrollId,
    ) -> SideOffsets2D<f32, LayoutPixel> {
        self.nodes
            .iter()
            .find_map(|node| match node.info {
                SpatialTreeNodeInfo::Scroll(ref info) if info.external_id == external_id => info
                    .scroll_snap_info
                    .as_ref()
                    .map(|snap| snap.scroll_padding),
                _ => None,
            })
            .unwrap_or_default()
    }

    /// Compute the CSS Scroll Snap target offset for `external_id` given `target_offset` and `intent`.
    pub fn compute_snapped_offset_for_node(
        &self,
        external_id: ExternalScrollId,
        target_offset: LayoutVector2D,
        intent: SnapScrollIntent,
    ) -> LayoutVector2D {
        self.nodes
            .iter()
            .find_map(|node| match node.info {
                SpatialTreeNodeInfo::Scroll(ref info) if info.external_id == external_id => {
                    Some(info.compute_snapped_offset(target_offset, intent))
                },
                _ => None,
            })
            .unwrap_or(target_offset)
    }

    /// Snap all scroll nodes that have `mandatory` strictness on at least one axis.
    /// Returns `(ExternalScrollId, new_offset)` for each node whose offset changed.
    pub fn snap_mandatory_nodes(&mut self) -> Vec<(ExternalScrollId, LayoutVector2D)> {
        let mut updated = Vec::new();
        for node in self.nodes.iter_mut() {
            let SpatialTreeNodeInfo::Scroll(ref mut scroll_info) = node.info else {
                continue;
            };
            let Some(ref snap_info) = scroll_info.scroll_snap_info else {
                continue;
            };
            if !snap_info.has_mandatory() || snap_info.snap_areas.is_empty() {
                continue;
            }
            let snapped = scroll_info.compute_snapped_offset_internal(
                scroll_info.offset,
                SnapScrollIntent::TargetOnly,
                true,
            );
            if let Some(new_offset) = scroll_info.scroll_to_offset(snapped, ScrollType::Script) {
                updated.push((scroll_info.external_id, new_offset));
            }
        }
        if !updated.is_empty() {
            self.invalidate_cached_transforms();
        }
        updated
    }

    /// Find a transformation that can convert a point in the node coordinate system to a
    /// point in the root coordinate system.
    pub fn cumulative_node_to_root_transform(
        &self,
        node_id: ScrollTreeNodeId,
    ) -> FastLayoutTransform {
        self.cumulative_node_transform(node_id)
            .node_to_root_transform
    }

    /// Find a transformation that can convert a point in the root coordinate system to a
    /// point in the coordinate system of the given node. This may be `None` if the cumulative
    /// transform is uninvertible.
    pub fn cumulative_root_to_node_transform(
        &self,
        node_id: ScrollTreeNodeId,
    ) -> Option<FastLayoutTransform> {
        self.cumulative_node_transform(node_id)
            .root_to_node_transform
    }

    /// Find the untransformed offset in the initial containing block of the nearest
    /// inclusive ancestor reference frame for the given spatial tree node.
    pub fn reference_frame_offset(&self, node_id: ScrollTreeNodeId) -> LayoutPoint {
        let mut maybe_node_id = Some(node_id);
        while let Some(node_id) = maybe_node_id {
            let Some(node) = self.get_node_checked(node_id) else {
                log::debug!(
                    "ScrollTree::reference_frame_offset: stale ScrollTreeNodeId {:?} (len={})",
                    node_id,
                    self.nodes.len()
                );
                break;
            };
            if let SpatialTreeNodeInfo::ReferenceFrame(reference_frame) = &node.info {
                return reference_frame.frame_origin_for_query;
            }
            maybe_node_id = node.parent;
        }
        Default::default()
    }

    /// Find the cumulative offsets of sticky positioned boxes from the given node up to
    /// the root.
    pub fn cumulative_sticky_offsets(&self, node_id: ScrollTreeNodeId) -> LayoutVector2D {
        self.cumulative_node_transform(node_id)
            .cumulative_sticky_offsets
    }

    #[servo_tracing::instrument(name = "ScrollTree::cumulative_node_transform", skip_all)]
    fn cumulative_node_transform(
        &self,
        node_id: ScrollTreeNodeId,
    ) -> ScrollTreeNodeTransformationCache {
        let Some(node) = self.get_node_checked(node_id) else {
            log::debug!(
                "ScrollTree::cumulative_node_transform: stale ScrollTreeNodeId {:?} (len={})",
                node_id,
                self.nodes.len()
            );
            return ScrollTreeNodeTransformationCache {
                root_to_node_transform: Some(FastLayoutTransform::identity()),
                ..Default::default()
            };
        };
        if let Some(cached_transforms) = node.transformation_cache.get() {
            return cached_transforms;
        }

        let transforms = self.cumulative_node_transform_inner(node);
        node.transformation_cache.set(Some(transforms));
        transforms
    }

    /// This is a replication of WebRender's code for determining the transform to use for
    /// a reference frame which takes into account perspective frames that scroll relative
    /// to different scroll frames.
    fn reference_frame_transform(
        &self,
        node: &ScrollTreeNode,
        info: &ReferenceFrameNodeInfo,
        cumulative_sticky_offset: LayoutVector2D,
    ) -> FastLayoutTransform {
        let ReferenceFrameKind::Perspective {
            scrolling_relative_to: Some(scrolling_relative_to),
        } = &info.kind
        else {
            return info.transform;
        };

        let mut scroll_offset = LayoutVector2D::zero();
        let mut current_node = node;
        let mut ending_cumulative_sticky_offset = LayoutVector2D::zero();

        while let Some(parent_id) = current_node.parent {
            let parent_node = self.get_node(parent_id);
            if let SpatialTreeNodeInfo::Scroll(parent_info) = &parent_node.info {
                if parent_info.external_id == *scrolling_relative_to {
                    ending_cumulative_sticky_offset = self.cumulative_sticky_offsets(parent_id);
                    break;
                }
                scroll_offset += parent_info.offset;
            }
            current_node = parent_node;
        }

        scroll_offset -= cumulative_sticky_offset - ending_cumulative_sticky_offset;
        info.transform
            .pre_translate(-scroll_offset)
            .then_translate(scroll_offset)
    }

    /// Traverse a scroll node to its root to calculate the transform.
    #[servo_tracing::instrument(name = "ScrollTree::cumulative_node_transform_inner", skip_all)]
    fn cumulative_node_transform_inner(
        &self,
        node: &ScrollTreeNode,
    ) -> ScrollTreeNodeTransformationCache {
        let parent_transforms = node
            .parent
            .map(|parent_id| self.cumulative_node_transform(parent_id))
            .unwrap_or_default();

        let node_to_root_transform = |node_to_parent_transform: FastLayoutTransform| {
            node_to_parent_transform.then(&parent_transforms.node_to_root_transform)
        };
        let root_to_node_transform = |parent_to_node_transform: FastLayoutTransform| {
            parent_transforms
                .root_to_node_transform
                .map_or(parent_to_node_transform, |parent_transform| {
                    parent_transform.then(&parent_to_node_transform)
                })
        };

        match &node.info {
            SpatialTreeNodeInfo::ReferenceFrame(info) => {
                // To apply a transformation we need to make sure the rectangle's
                // coordinate space is the same as reference frame's coordinate space.
                let offset = info.frame_origin_for_query.to_vector();
                let transform = self.reference_frame_transform(
                    node,
                    info,
                    parent_transforms.cumulative_sticky_offsets,
                );
                let node_to_parent_transform =
                    transform.pre_translate(-offset).then_translate(offset);
                let parent_to_node_transform = transform.inverse().map(|inverse_transform| {
                    FastLayoutTransform::Offset(-info.origin.to_vector()).then(&inverse_transform)
                });
                ScrollTreeNodeTransformationCache {
                    node_to_root_transform: node_to_root_transform(node_to_parent_transform),
                    root_to_node_transform: parent_to_node_transform.map(root_to_node_transform),
                    nearest_scrolling_ancestor_viewport: parent_transforms
                        .nearest_scrolling_ancestor_viewport
                        .translate(-info.origin.to_vector()),
                    nearest_scrolling_ancestor_offset: parent_transforms
                        .nearest_scrolling_ancestor_offset,
                    cumulative_sticky_offsets: parent_transforms.cumulative_sticky_offsets,
                }
            },
            SpatialTreeNodeInfo::Scroll(info) => {
                let node_to_parent_transform = FastLayoutTransform::Offset(-info.offset);
                let parent_to_node_transform = node_to_parent_transform.inverse();
                ScrollTreeNodeTransformationCache {
                    node_to_root_transform: node_to_root_transform(node_to_parent_transform),
                    root_to_node_transform: parent_to_node_transform.map(root_to_node_transform),
                    nearest_scrolling_ancestor_viewport: info.clip_rect,
                    nearest_scrolling_ancestor_offset: -info.offset,
                    cumulative_sticky_offsets: parent_transforms.cumulative_sticky_offsets,
                }
            },

            SpatialTreeNodeInfo::Sticky(info) => {
                let offset = info.calculate_sticky_offset(
                    &parent_transforms.nearest_scrolling_ancestor_offset,
                    &parent_transforms.nearest_scrolling_ancestor_viewport,
                );
                let node_to_parent_transform = FastLayoutTransform::Offset(offset);
                let parent_to_node_transform = node_to_parent_transform.inverse();
                ScrollTreeNodeTransformationCache {
                    node_to_root_transform: node_to_root_transform(node_to_parent_transform),
                    root_to_node_transform: parent_to_node_transform.map(root_to_node_transform),
                    nearest_scrolling_ancestor_viewport: parent_transforms
                        .nearest_scrolling_ancestor_viewport,
                    nearest_scrolling_ancestor_offset: parent_transforms
                        .nearest_scrolling_ancestor_offset +
                        offset,
                    cumulative_sticky_offsets: parent_transforms.cumulative_sticky_offsets + offset,
                }
            },
        }
    }

    #[servo_tracing::instrument(name = "ScrollTree::invalidate_cached_transforms", skip_all)]
    fn invalidate_cached_transforms(&self) {
        let Some(root_node) = self.nodes.first() else {
            return;
        };
        root_node.invalidate_cached_transforms(self, false /* ancestors_invalid */);
    }

    fn external_scroll_id_for_scroll_tree_node(
        &self,
        id: ScrollTreeNodeId,
    ) -> Option<ExternalScrollId> {
        let mut maybe_node = Some(self.get_node(id));

        while let Some(node) = maybe_node {
            if let Some(external_scroll_id) = node.external_id() {
                return Some(external_scroll_id);
            }
            maybe_node = node.parent.map(|id| self.get_node(id));
        }

        None
    }
}

/// In order to pretty print the [ScrollTree] structure, we are converting
/// the node list inside the tree to be a adjacency list. The adjacency list
/// then is used for the [ScrollTree::debug_print_traversal] of the tree.
///
/// This preprocessing helps decouples print logic a lot from its construction.
type AdjacencyListForPrint = Vec<Vec<ScrollTreeNodeId>>;

/// Implementation of [ScrollTree] that is related to debugging.
// FIXME: probably we could have a universal trait for this. Especially for
//        structures that utilizes PrintTree.
impl ScrollTree {
    fn nodes_in_adjacency_list(&self) -> AdjacencyListForPrint {
        let mut adjacency_list: AdjacencyListForPrint = vec![Default::default(); self.nodes.len()];

        for (node_index, node) in self.nodes.iter().enumerate() {
            let current_id = ScrollTreeNodeId { index: node_index };
            if let Some(parent_id) = node.parent {
                adjacency_list[parent_id.index].push(current_id);
            }
        }

        adjacency_list
    }

    fn debug_print_traversal(
        &self,
        print_tree: &mut PrintTree,
        current_id: ScrollTreeNodeId,
        adjacency_list: &[Vec<ScrollTreeNodeId>],
    ) {
        for node_id in &adjacency_list[current_id.index] {
            self.nodes[node_id.index].debug_print(print_tree, node_id.index);
            self.debug_print_traversal(print_tree, *node_id, adjacency_list);
        }
        print_tree.end_level();
    }

    /// Print the [ScrollTree]. Particularly, we are printing the node in
    /// preorder traversal. The order of the nodes will depends of the
    /// index of a node in the [ScrollTree] which corresponds to the
    /// declarations of the nodes.
    // TODO(stevennovaryo): add information about which fragment that
    //                      defines this node.
    pub fn debug_print(&self) {
        let mut print_tree = PrintTree::new("Scroll Tree");

        let adj_list = self.nodes_in_adjacency_list();
        let root_id = ScrollTreeNodeId { index: 0 };

        self.nodes[root_id.index].debug_print(&mut print_tree, root_id.index);
        self.debug_print_traversal(&mut print_tree, root_id, &adj_list);
        print_tree.end_level();
    }
}

/// A bitflags set that represents the paint timing report for a display list.
///
/// <https://www.w3.org/TR/paint-timing/#set-of-previously-reported-paints>
/// Note: Analogous to the document's "set of previously reported paints". It
/// is produced by layout's `mark paint timing` as the report for the current
/// display list. In the specification this is an ordered set of paint-type
/// strings (`"first-paint"`,`"first-contentful-paint"`).
#[derive(Clone, Copy, Debug, Default, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub struct PaintTimingReport(u8);

bitflags! {
    impl PaintTimingReport: u8 {
        /// Report first paint (the spec's `"first-paint"`).
        const FirstPaint = 1 << 0;
        /// Report first contentful paint (the spec's `"first-contentful-paint"`).
        const FirstContentfulPaint = 1 << 1;
    }
}

/// <https://www.w3.org/TR/paint-timing/#paint-timing-info>
#[derive(Clone, Copy, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub struct PaintTimingInfo {
    /// <https://w3c.github.io/paint-timing/#paint-timing-info-rendering-update-end-time>
    pub rendering_update_end_time: CrossProcessInstant,
    /// <https://w3c.github.io/paint-timing/#paint-timing-info-implementation-defined-presentation-time>
    pub implementation_defined_presentation_time: Option<CrossProcessInstant>,
}

impl PaintTimingInfo {
    pub fn now() -> Self {
        Self {
            rendering_update_end_time: CrossProcessInstant::now(),
            implementation_defined_presentation_time: None,
        }
    }

    /// Return a copy of this [`PaintTimingInfo`] with its implementation-defined
    /// presentation time set to `presentation_time`.
    pub fn with_presentation_time(self, presentation_time: CrossProcessInstant) -> Self {
        Self {
            implementation_defined_presentation_time: Some(presentation_time),
            ..self
        }
    }

    /// <https://www.w3.org/TR/paint-timing/#dom-painttimingmixin-painttime>
    pub fn paint_time(&self) -> CrossProcessInstant {
        // The `paintTime` attribute's getter step is to return this's paint
        // timing info's rendering update end time.
        self.rendering_update_end_time
    }

    /// <https://www.w3.org/TR/paint-timing/#dom-painttimingmixin-presentationtime>
    pub fn presentation_time(&self) -> Option<CrossProcessInstant> {
        // The `presentationTime` attribute's getter step, if it exists, is to
        // return this's paint timing info's implementation-defined
        // presentation time.
        self.implementation_defined_presentation_time
    }

    /// <https://www.w3.org/TR/paint-timing/#default-paint-timestamp>
    pub fn default_paint_timestamp(&self) -> CrossProcessInstant {
        // Return paintTimingInfo's implementation-defined presentation time if
        // it is non-null, otherwise paintTimingInfo's rendering update end time.
        self.implementation_defined_presentation_time
            .unwrap_or(self.rendering_update_end_time)
    }
}

/// A data structure which stores `Paint`-side information about
/// display lists sent to `Paint`.
#[derive(Clone, Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct PaintDisplayListInfo {
    /// The WebRender [PipelineId] of this display list.
    pub pipeline_id: PipelineId,

    /// The [`ViewportDetails`] that describe the viewport in the script/layout thread at
    /// the time this display list was created.
    pub viewport_details: ViewportDetails,

    /// The size of this display list's content.
    pub content_size: LayoutSize,

    /// The epoch of the display list.
    pub epoch: Epoch,

    /// A ScrollTree used by `Paint` to scroll the contents of the
    /// display list.
    pub scroll_tree: ScrollTree,

    /// The `ScrollTreeNodeId` of the root reference frame of this info's scroll
    /// tree.
    pub root_reference_frame_id: ScrollTreeNodeId,

    /// The `ScrollTreeNodeId` of the topmost scrolling frame of this info's scroll
    /// tree.
    pub root_scroll_node_id: ScrollTreeNodeId,

    /// Whether the first layout or a subsequent (incremental) layout triggered this
    /// display list creation.
    pub first_reflow: bool,

    /// The paint-timing report for this display list.
    pub paint_timing_report: PaintTimingReport,

    /// The [`PaintTimingInfo`] for this display list.
    pub paint_timing_info: PaintTimingInfo,

    /// New largest-contentful-paint candidate in this display list, if any.
    /// The pair is the candidate's id and its reported area.
    pub lcp_candidate: Option<(LCPCandidateID, usize)>,

    /// The Container Timing updates produced by this display list, if any. Only the IDs
    /// travel here: the records themselves go straight from layout to script, and paint's
    /// sole job is to hand these IDs back once the frame has actually been composited.
    /// <https://wicg.github.io/container-timing/>
    pub container_timing_candidates: Vec<ContainerTimingID>,

    /// If this display list contains a blinking caret, this value will be filled with its animation
    /// key and original color value so that the painter can animate the caret.
    pub caret_property_binding: Option<(PropertyBindingKey<ColorF>, ColorF)>,

    /// Off-main-thread compositor-driven `opacity` animations/transitions bound via
    /// [`PropertyBindingKey<f32>`] in this display list.
    pub compositor_opacity_animations: Vec<CompositorOpacityAnimation>,

    /// Off-main-thread compositor-driven `transform` animations/transitions bound via
    /// [`PropertyBindingKey<LayoutTransform>`] in this display list.
    pub compositor_transform_animations: Vec<CompositorTransformAnimation>,
}

impl PaintDisplayListInfo {
    /// Create a new PaintDisplayListInfo with the root reference frame
    /// and scroll frame already added to the scroll tree.
    pub fn new(
        viewport_details: ViewportDetails,
        content_size: LayoutSize,
        pipeline_id: PipelineId,
        epoch: Epoch,
        viewport_scroll_sensitivity: AxesScrollSensitivity,
        first_reflow: bool,
    ) -> Self {
        let mut scroll_tree = ScrollTree::default();
        let root_reference_frame_id = scroll_tree.add_scroll_tree_node(
            None,
            SpatialTreeNodeInfo::ReferenceFrame(ReferenceFrameNodeInfo {
                origin: Default::default(),
                frame_origin_for_query: Default::default(),
                transform_style: TransformStyle::Flat,
                transform: FastLayoutTransform::identity(),
                kind: ReferenceFrameKind::default(),
                transform_property_binding_key: None,
            }),
        );
        let root_scroll_node_id = scroll_tree.add_scroll_tree_node(
            Some(root_reference_frame_id),
            SpatialTreeNodeInfo::Scroll(ScrollableNodeInfo {
                external_id: ExternalScrollId(0, pipeline_id),
                content_rect: LayoutRect::from_origin_and_size(LayoutPoint::zero(), content_size),
                clip_rect: LayoutRect::from_origin_and_size(
                    LayoutPoint::zero(),
                    viewport_details.layout_size(),
                ),
                scroll_sensitivity: viewport_scroll_sensitivity,
                touch_action: TouchAction::Auto,
                offset: LayoutVector2D::zero(),
                offset_changed: Cell::new(false),
                scroll_snap_info: None,
            }),
        );

        PaintDisplayListInfo {
            pipeline_id,
            viewport_details,
            content_size,
            epoch,
            scroll_tree,
            root_reference_frame_id,
            root_scroll_node_id,
            first_reflow,
            lcp_candidate: None,
            container_timing_candidates: Vec::new(),
            paint_timing_report: PaintTimingReport::default(),
            paint_timing_info: PaintTimingInfo::now(),
            caret_property_binding: Default::default(),
            compositor_opacity_animations: Vec::new(),
            compositor_transform_animations: Vec::new(),
        }
    }

    /// Find the [`ExternalScrollId`] of the scroll node identified by the given
    /// [`ScrollTreeNodeId`]. This will walk up the tree to find the first inclusive
    /// ancestor scroll node.
    pub fn external_scroll_id_for_scroll_tree_node(
        &self,
        id: ScrollTreeNodeId,
    ) -> ExternalScrollId {
        self.scroll_tree
            .external_scroll_id_for_scroll_tree_node(id)
            .unwrap_or(ExternalScrollId(0, self.pipeline_id))
    }
}

/// Allocate a globally unique [`PropertyBindingKey`] for compositor-driven animations
/// whose high 32-bit namespace never collides with pinch-zoom (`0`) or caret keys.
pub fn next_compositor_property_binding_key<T>() -> PropertyBindingKey<T> {
    static NEXT_COMPOSITOR_PROPERTY_KEY: AtomicU64 = AtomicU64::new(0x4000_0000_0000_0001);
    let raw = NEXT_COMPOSITOR_PROPERTY_KEY.fetch_add(1, Ordering::Relaxed);
    PropertyBindingKey::new(raw)
}

#[derive(Clone, Copy, Debug, Deserialize, MallocSizeOf, PartialEq, Eq, Serialize)]
pub enum CompositorAnimationDirection {
    Normal,
    Reverse,
    Alternate,
    AlternateReverse,
}

impl From<AnimationDirection> for CompositorAnimationDirection {
    fn from(dir: AnimationDirection) -> Self {
        match dir {
            AnimationDirection::Normal => Self::Normal,
            AnimationDirection::Reverse => Self::Reverse,
            AnimationDirection::Alternate => Self::Alternate,
            AnimationDirection::AlternateReverse => Self::AlternateReverse,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, MallocSizeOf, PartialEq, Eq, Serialize)]
pub enum CompositorFillMode {
    None,
    Forwards,
    Backwards,
    Both,
}

impl From<AnimationFillMode> for CompositorFillMode {
    fn from(fill: AnimationFillMode) -> Self {
        match fill {
            AnimationFillMode::None => Self::None,
            AnimationFillMode::Forwards => Self::Forwards,
            AnimationFillMode::Backwards => Self::Backwards,
            AnimationFillMode::Both => Self::Both,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, MallocSizeOf, PartialEq, Eq, Serialize)]
pub enum CompositorStepPosition {
    JumpStart,
    JumpEnd,
    JumpNone,
    JumpBoth,
    Start,
    End,
}

impl From<StepPosition> for CompositorStepPosition {
    fn from(pos: StepPosition) -> Self {
        match pos {
            StepPosition::JumpStart => Self::JumpStart,
            StepPosition::JumpEnd => Self::JumpEnd,
            StepPosition::JumpNone => Self::JumpNone,
            StepPosition::JumpBoth => Self::JumpBoth,
            StepPosition::Start => Self::Start,
            StepPosition::End => Self::End,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub struct CompositorLinearStop {
    pub x: f32,
    pub y: f32,
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum CompositorTimingFunction {
    Linear,
    CubicBezier {
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
    },
    Steps {
        steps: i32,
        position: CompositorStepPosition,
    },
    LinearStops(Vec<CompositorLinearStop>),
}

impl From<&TimingFunction> for CompositorTimingFunction {
    fn from(tf: &TimingFunction) -> Self {
        match tf {
            TimingFunction::Keyword(keyword) => match keyword {
                TimingKeyword::Linear => Self::Linear,
                TimingKeyword::Ease => Self::CubicBezier {
                    x1: 0.25,
                    y1: 0.1,
                    x2: 0.25,
                    y2: 1.0,
                },
                TimingKeyword::EaseIn => Self::CubicBezier {
                    x1: 0.42,
                    y1: 0.0,
                    x2: 1.0,
                    y2: 1.0,
                },
                TimingKeyword::EaseOut => Self::CubicBezier {
                    x1: 0.0,
                    y1: 0.0,
                    x2: 0.58,
                    y2: 1.0,
                },
                TimingKeyword::EaseInOut => Self::CubicBezier {
                    x1: 0.42,
                    y1: 0.0,
                    x2: 0.58,
                    y2: 1.0,
                },
            },
            TimingFunction::CubicBezier { x1, y1, x2, y2 } => Self::CubicBezier {
                x1: *x1,
                y1: *y1,
                x2: *x2,
                y2: *y2,
            },
            TimingFunction::Steps(steps, pos) => Self::Steps {
                steps: *steps,
                position: (*pos).into(),
            },
            TimingFunction::LinearFunction(linear) => Self::LinearStops(
                linear
                    .iter()
                    .map(|entry| CompositorLinearStop {
                        x: entry.x,
                        y: entry.y,
                    })
                    .collect(),
            ),
        }
    }
}

impl CompositorTimingFunction {
    /// Evaluate the CSS easing function at `progress` for an interval lasting `duration_secs`,
    /// matching Stylo's cubic-bezier, step, and piecewise-linear evaluation semantics.
    pub fn evaluate(&self, progress: f64, duration_secs: f64) -> f64 {
        let epsilon = if duration_secs > 0.0 {
            1.0 / (200.0 * duration_secs)
        } else {
            1e-6
        };
        let out = match self {
            Self::Linear => progress,
            Self::CubicBezier { x1, y1, x2, y2 } => {
                eval_cubic_bezier(progress, epsilon, *x1, *y1, *x2, *y2)
            },
            Self::Steps { steps, position } => eval_steps(*steps, *position, progress),
            Self::LinearStops(stops) => eval_linear_stops(stops, progress as f32) as f64,
        };
        out.clamp(f64::MIN, f64::MAX)
    }

    pub fn is_steps(&self) -> bool {
        matches!(self, Self::Steps { .. })
    }
}

fn eval_cubic_bezier(progress: f64, epsilon: f64, x1: f32, y1: f32, x2: f32, y2: f32) -> f64 {
    if x1 == y1 && x2 == y2 {
        return progress;
    }
    if progress == 0.0 {
        return 0.0;
    }
    if progress == 1.0 {
        return 1.0;
    }
    if progress < 0.0 {
        if x1 > 0.0 {
            return progress * y1 as f64 / x1 as f64;
        }
        if y1 == 0.0 && x2 > 0.0 {
            return progress * y2 as f64 / x2 as f64;
        }
        return 0.0;
    }
    if progress > 1.0 {
        if x2 < 1.0 {
            return 1.0 + (progress - 1.0) * (y2 as f64 - 1.0) / (x2 as f64 - 1.0);
        }
        if y2 == 1.0 && x1 < 1.0 {
            return 1.0 + (progress - 1.0) * (y1 as f64 - 1.0) / (x1 as f64 - 1.0);
        }
        return 1.0;
    }

    let cx = 3.0 * x1 as f64;
    let bx = 3.0 * (x2 as f64 - x1 as f64) - cx;
    let ax = 1.0 - cx - bx;

    let cy = 3.0 * y1 as f64;
    let by = 3.0 * (y2 as f64 - y1 as f64) - cy;
    let ay = 1.0 - cy - by;

    let sample_x = |t: f64| ((ax * t + bx) * t + cx) * t;
    let sample_y = |t: f64| ((ay * t + by) * t + cy) * t;
    let sample_dx = |t: f64| (3.0 * ax * t + 2.0 * bx) * t + cx;

    let mut t = progress;
    for _ in 0..8 {
        let x2 = sample_x(t);
        if (x2 - progress).abs() < epsilon {
            return sample_y(t);
        }
        let dx = sample_dx(t);
        if dx.abs() < 1e-6 {
            break;
        }
        t -= (x2 - progress) / dx;
    }

    let (mut lo, mut hi, mut t) = (0.0, 1.0, progress.clamp(0.0, 1.0));
    while lo < hi {
        let x2 = sample_x(t);
        if (x2 - progress).abs() < epsilon {
            return sample_y(t);
        }
        if progress > x2 {
            lo = t;
        } else {
            hi = t;
        }
        t = (hi - lo) / 2.0 + lo;
    }
    sample_y(t)
}

fn eval_steps(steps: i32, pos: CompositorStepPosition, progress: f64) -> f64 {
    let mut current_step = (progress * (steps as f64)).floor() as i32;
    if matches!(
        pos,
        CompositorStepPosition::Start
            | CompositorStepPosition::JumpStart
            | CompositorStepPosition::JumpBoth
    ) {
        current_step = current_step.saturating_add(1);
    }
    if progress >= 0.0 && current_step < 0 {
        current_step = 0;
    }
    let jumps = match pos {
        CompositorStepPosition::JumpBoth => steps.saturating_add(1),
        CompositorStepPosition::JumpNone => steps.saturating_sub(1),
        _ => steps,
    }
    .max(1);
    if progress <= 1.0 && current_step > jumps {
        current_step = jumps;
    }
    (current_step as f64) / (jumps as f64)
}

fn eval_linear_stops(stops: &[CompositorLinearStop], x: f32) -> f32 {
    if !x.is_finite() {
        return if x > 0.0 { 1.0 } else { 0.0 };
    }
    if stops.is_empty() {
        return x;
    }
    if stops.len() == 1 {
        return stops[0].y;
    }
    let interpolate = |x: f32, prev: CompositorLinearStop, next: CompositorLinearStop, asymptote: CompositorLinearStop| -> f32 {
        if (x - next.x).abs() < 1e-6 {
            return next.y;
        }
        if (x - prev.x).abs() < 1e-6 || (prev.x - next.x).abs() < 1e-6 {
            return if (x - prev.x).abs() < 1e-6 { prev.y } else { next.y };
        }
        let slope = (next.y - prev.y) / (next.x - prev.x);
        slope * (x - asymptote.x) + asymptote.y
    };
    if x < stops[0].x {
        return interpolate(x, stops[0], stops[1], stops[0]);
    }
    let last = stops[stops.len() - 1];
    if x >= last.x {
        let second_last = stops[stops.len() - 2];
        return interpolate(x, second_last, last, last);
    }
    for window in stops.windows(2).rev() {
        let point_a = window[0];
        let point_b = window[1];
        if x < point_a.x {
            continue;
        }
        return interpolate(x, point_a, point_b, point_a);
    }
    last.y
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub struct CompositorAnimationTiming {
    pub duration_secs: f64,
    /// `timeline_now_at_build - started_at`, where negative values mean still in positive delay.
    pub elapsed_from_start_secs: f64,
    pub current_iteration: f64,
    pub max_iterations: Option<f64>,
    pub direction: CompositorAnimationDirection,
    pub initial_reversed: bool,
    pub fill_mode: CompositorFillMode,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CompositorTimeSample {
    BeforeDelay,
    Active {
        local_progress: f64,
        reversed: bool,
        finished: bool,
    },
    AfterEnd,
}

impl CompositorAnimationTiming {
    pub fn sample_at(&self, delta_secs_since_build: f64) -> CompositorTimeSample {
        if self.duration_secs <= 0.0 || !self.duration_secs.is_finite() {
            return CompositorTimeSample::AfterEnd;
        }

        let elapsed = self.elapsed_from_start_secs + delta_secs_since_build;
        if elapsed < 0.0 {
            if matches!(
                self.fill_mode,
                CompositorFillMode::Backwards | CompositorFillMode::Both
            ) {
                return CompositorTimeSample::Active {
                    local_progress: 0.0,
                    reversed: self.initial_reversed,
                    finished: false,
                };
            }
            return CompositorTimeSample::BeforeDelay;
        }

        let raw_iters = elapsed / self.duration_secs;
        let total_iters = self.current_iteration + raw_iters;
        let is_alternating = matches!(
            self.direction,
            CompositorAnimationDirection::Alternate | CompositorAnimationDirection::AlternateReverse
        );

        if let Some(max) = self.max_iterations
            && total_iters >= max
        {
            let last_iter = (max.ceil() - 1.0).max(0.0);
            let step_count = (last_iter - self.current_iteration).max(0.0).floor() as u64;
            let reversed = self.initial_reversed ^ (is_alternating && step_count % 2 == 1);
            let local_progress = (max - last_iter).clamp(0.0, 1.0);
            if matches!(
                self.fill_mode,
                CompositorFillMode::Forwards | CompositorFillMode::Both
            ) {
                return CompositorTimeSample::Active {
                    local_progress,
                    reversed,
                    finished: true,
                };
            }
            return CompositorTimeSample::AfterEnd;
        }

        let steps_since_start = raw_iters.max(0.0).floor() as u64;
        let local_progress = (raw_iters - (steps_since_start as f64)).clamp(0.0, 1.0);
        let reversed = self.initial_reversed ^ (is_alternating && steps_since_start % 2 == 1);
        CompositorTimeSample::Active {
            local_progress,
            reversed,
            finished: false,
        }
    }
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum CompositorOpacityCurve {
    Analytic {
        from: f32,
        to: f32,
        timing_function: CompositorTimingFunction,
    },
    Sampled {
        forward: Vec<f32>,
        reverse: Option<Vec<f32>>,
    },
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub struct CompositorOpacityAnimation {
    #[ignore_malloc_size_of = "webrender_api::PropertyBindingKey"]
    pub key: PropertyBindingKey<f32>,
    pub initial_value: f32,
    pub before_delay_value: f32,
    pub after_end_value: f32,
    pub timing: CompositorAnimationTiming,
    pub curve: CompositorOpacityCurve,
}

impl CompositorOpacityAnimation {
    pub fn evaluate(&self, delta_secs_since_build: f64) -> (f32, bool) {
        match self.timing.sample_at(delta_secs_since_build) {
            CompositorTimeSample::BeforeDelay => (self.before_delay_value.clamp(0.0, 1.0), false),
            CompositorTimeSample::AfterEnd => (self.after_end_value.clamp(0.0, 1.0), true),
            CompositorTimeSample::Active {
                local_progress,
                reversed,
                finished,
            } => {
                let value = match &self.curve {
                    CompositorOpacityCurve::Analytic {
                        from,
                        to,
                        timing_function,
                    } => {
                        let eased = timing_function.evaluate(local_progress, self.timing.duration_secs);
                        let (a, b) = if reversed { (*to, *from) } else { (*from, *to) };
                        a + (b - a) * (eased as f32)
                    },
                    CompositorOpacityCurve::Sampled { forward, reverse } => {
                        let samples = if reversed {
                            reverse.as_deref().unwrap_or(forward.as_slice())
                        } else {
                            forward.as_slice()
                        };
                        let p = if reversed && reverse.is_none() {
                            1.0 - local_progress
                        } else {
                            local_progress
                        };
                        sample_f32_slice(samples, p)
                    },
                };
                (value.clamp(0.0, 1.0), finished)
            },
        }
    }
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum CompositorTransformOp {
    Translate3D([f32; 3]),
    Scale3D([f32; 3]),
    RotateAxis { axis: [f32; 3], angle_rad: f32 },
    Skew([f32; 2]),
    Matrix3D(LayoutTransform),
}

impl CompositorTransformOp {
    fn interpolate(&self, other: &Self, eased: f64) -> Option<LayoutTransform> {
        let t = eased as f32;
        let lerp = |a: f32, b: f32| a + (b - a) * t;
        match (self, other) {
            (Self::Translate3D(a), Self::Translate3D(b)) => Some(LayoutTransform::translation(
                lerp(a[0], b[0]),
                lerp(a[1], b[1]),
                lerp(a[2], b[2]),
            )),
            (Self::Scale3D(a), Self::Scale3D(b)) => Some(LayoutTransform::scale(
                lerp(a[0], b[0]),
                lerp(a[1], b[1]),
                lerp(a[2], b[2]),
            )),
            (
                Self::RotateAxis {
                    axis: axis_a,
                    angle_rad: angle_a,
                },
                Self::RotateAxis {
                    axis: axis_b,
                    angle_rad: angle_b,
                },
            ) => {
                if (axis_a[0] - axis_b[0]).abs() < 1e-4
                    && (axis_a[1] - axis_b[1]).abs() < 1e-4
                    && (axis_a[2] - axis_b[2]).abs() < 1e-4
                {
                    let angle = lerp(*angle_a, *angle_b);
                    Some(LayoutTransform::rotation(
                        axis_a[0],
                        axis_a[1],
                        axis_a[2],
                        Angle::radians(angle),
                    ))
                } else {
                    None
                }
            },
            (Self::Skew(a), Self::Skew(b)) => Some(LayoutTransform::skew(
                Angle::radians(lerp(a[0], b[0])),
                Angle::radians(lerp(a[1], b[1])),
            )),
            _ => None,
        }
    }

    fn to_layout_transform(&self) -> LayoutTransform {
        match *self {
            Self::Translate3D(v) => LayoutTransform::translation(v[0], v[1], v[2]),
            Self::Scale3D(s) => LayoutTransform::scale(s[0], s[1], s[2]),
            Self::RotateAxis { axis, angle_rad } => {
                LayoutTransform::rotation(axis[0], axis[1], axis[2], Angle::radians(angle_rad))
            },
            Self::Skew(a) => LayoutTransform::skew(Angle::radians(a[0]), Angle::radians(a[1])),
            Self::Matrix3D(m) => m,
        }
    }
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub enum CompositorTransformCurve {
    AnalyticOps {
        from: Vec<CompositorTransformOp>,
        to: Vec<CompositorTransformOp>,
        timing_function: CompositorTimingFunction,
    },
    SampledMatrices {
        forward: Vec<LayoutTransform>,
        reverse: Option<Vec<LayoutTransform>>,
    },
}

fn layout_transform_change_basis(transform: &LayoutTransform, origin: [f32; 3]) -> LayoutTransform {
    let pre_translation = LayoutTransform::translation(origin[0], origin[1], origin[2]);
    let post_translation = LayoutTransform::translation(-origin[0], -origin[1], -origin[2]);
    post_translation.then(transform).then(&pre_translation)
}

#[derive(Clone, Debug, Deserialize, MallocSizeOf, PartialEq, Serialize)]
pub struct CompositorTransformAnimation {
    #[ignore_malloc_size_of = "webrender_api::PropertyBindingKey"]
    pub key: PropertyBindingKey<LayoutTransform>,
    pub initial_value: LayoutTransform,
    pub before_delay_value: LayoutTransform,
    pub after_end_value: LayoutTransform,
    pub static_post_transform: LayoutTransform,
    pub transform_origin: [f32; 3],
    pub timing: CompositorAnimationTiming,
    pub curve: CompositorTransformCurve,
}

impl CompositorTransformAnimation {
    pub fn evaluate(&self, delta_secs_since_build: f64) -> (LayoutTransform, bool) {
        let finish = |raw_list_matrix: LayoutTransform| -> LayoutTransform {
            layout_transform_change_basis(
                &raw_list_matrix.then(&self.static_post_transform),
                self.transform_origin,
            )
        };

        match self.timing.sample_at(delta_secs_since_build) {
            CompositorTimeSample::BeforeDelay => (self.before_delay_value, false),
            CompositorTimeSample::AfterEnd => (self.after_end_value, true),
            CompositorTimeSample::Active {
                local_progress,
                reversed,
                finished,
            } => {
                let raw_matrix = match &self.curve {
                    CompositorTransformCurve::AnalyticOps {
                        from,
                        to,
                        timing_function,
                    } => {
                        let eased = timing_function.evaluate(local_progress, self.timing.duration_secs);
                        let (a_ops, b_ops) = if reversed { (to, from) } else { (from, to) };
                        let mut acc = LayoutTransform::identity();
                        for (a, b) in a_ops.iter().zip(b_ops.iter()) {
                            let op_mat = a
                                .interpolate(b, eased)
                                .unwrap_or_else(|| a.to_layout_transform());
                            acc = op_mat.then(&acc);
                        }
                        acc
                    },
                    CompositorTransformCurve::SampledMatrices { forward, reverse } => {
                        let samples = if reversed {
                            reverse.as_deref().unwrap_or(forward.as_slice())
                        } else {
                            forward.as_slice()
                        };
                        let p = if reversed && reverse.is_none() {
                            1.0 - local_progress
                        } else {
                            local_progress
                        };
                        sample_matrix_slice(samples, p)
                    },
                };
                let matrix = finish(raw_matrix);
                if matrix.is_invertible() {
                    (matrix, finished)
                } else {
                    (self.initial_value, finished)
                }
            },
        }
    }
}

fn sample_f32_slice(samples: &[f32], progress: f64) -> f32 {
    if samples.is_empty() {
        return 1.0;
    }
    if samples.len() == 1 {
        return samples[0];
    }
    let clamped = progress.clamp(0.0, 1.0);
    let scaled = clamped * ((samples.len() - 1) as f64);
    let idx = scaled.floor() as usize;
    if idx + 1 >= samples.len() {
        return samples[samples.len() - 1];
    }
    let frac = (scaled - (idx as f64)) as f32;
    samples[idx] + (samples[idx + 1] - samples[idx]) * frac
}

fn sample_matrix_slice(samples: &[LayoutTransform], progress: f64) -> LayoutTransform {
    if samples.is_empty() {
        return LayoutTransform::identity();
    }
    if samples.len() == 1 {
        return samples[0];
    }
    let clamped = progress.clamp(0.0, 1.0);
    let scaled = clamped * ((samples.len() - 1) as f64);
    let idx = scaled.floor() as usize;
    if idx + 1 >= samples.len() {
        return samples[samples.len() - 1];
    }
    let frac = (scaled - (idx as f64)) as f32;
    let a = samples[idx];
    let b = samples[idx + 1];
    let lerp = |x: f32, y: f32| x + (y - x) * frac;
    LayoutTransform::new(
        lerp(a.m11, b.m11),
        lerp(a.m12, b.m12),
        lerp(a.m13, b.m13),
        lerp(a.m14, b.m14),
        lerp(a.m21, b.m21),
        lerp(a.m22, b.m22),
        lerp(a.m23, b.m23),
        lerp(a.m24, b.m24),
        lerp(a.m31, b.m31),
        lerp(a.m32, b.m32),
        lerp(a.m33, b.m33),
        lerp(a.m34, b.m34),
        lerp(a.m41, b.m41),
        lerp(a.m42, b.m42),
        lerp(a.m43, b.m43),
        lerp(a.m44, b.m44),
    )
}

#[derive(Clone)]
struct PublishedAnimationState {
    sets_id: usize,
    pipeline_id: Option<PipelineId>,
    sets: DocumentAnimationSet,
    timeline_now_secs: f64,
    has_timeline: bool,
}

#[derive(Default)]
struct CompositorBridgeState {
    published: Vec<PublishedAnimationState>,
    verified_nodes_by_pipeline: FxHashMap<PipelineId, FxHashSet<AnimationSetKey>>,
}

thread_local! {
    static COMPOSITOR_BRIDGE: RefCell<CompositorBridgeState> = RefCell::new(CompositorBridgeState::default());
}

/// Publish the current document's [`DocumentAnimationSet`] and timeline timestamp on the
/// current thread so layout's display list builder can inspect compositor-eligible animations
/// without modifying non-owned layout plumbing.
pub fn publish_script_animation_state(
    sets_id: usize,
    pipeline_id: Option<BasePipelineId>,
    sets: DocumentAnimationSet,
    timeline_now_secs: f64,
    has_timeline: bool,
) {
    let wr_pid = pipeline_id.map(Into::into);
    COMPOSITOR_BRIDGE.with(|bridge| {
        let mut bridge = bridge.borrow_mut();
        if let Some(entry) = bridge.published.iter_mut().find(|e| e.sets_id == sets_id) {
            if wr_pid.is_some() {
                entry.pipeline_id = wr_pid;
            }
            entry.sets = sets;
            if has_timeline {
                entry.timeline_now_secs = timeline_now_secs;
                entry.has_timeline = true;
            }
        } else {
            bridge.published.push(PublishedAnimationState {
                sets_id,
                pipeline_id: wr_pid,
                sets,
                timeline_now_secs,
                has_timeline,
            });
        }
    });
}

/// Remove script-side published state and verified compositor bindings for a document/pipeline
/// when cleared.
pub fn clear_script_animation_state(sets_id: usize, pipeline_id: Option<BasePipelineId>) {
    let wr_pid = pipeline_id.map(Into::into);
    COMPOSITOR_BRIDGE.with(|bridge| {
        let mut bridge = bridge.borrow_mut();
        bridge.published.retain(|e| e.sets_id != sets_id);
        if let Some(pid) = wr_pid {
            bridge.verified_nodes_by_pipeline.remove(&pid);
        }
    });
}

/// Look up the [`DocumentAnimationSet`] and timeline timestamp published for `pipeline_id`,
/// falling back to any active published set on this thread that contains a given key.
pub fn snapshot_script_animations_for_pipeline(
    pipeline_id: PipelineId,
) -> Option<(DocumentAnimationSet, f64, bool)> {
    COMPOSITOR_BRIDGE.with(|bridge| {
        let bridge = bridge.borrow();
        if let Some(entry) = bridge
            .published
            .iter()
            .find(|e| e.pipeline_id == Some(pipeline_id))
        {
            return Some((
                entry.sets.clone(),
                entry.timeline_now_secs,
                entry.has_timeline,
            ));
        }
        bridge
            .published
            .iter()
            .rfind(|e| e.pipeline_id.is_none())
            .map(|e| (e.sets.clone(), e.timeline_now_secs, e.has_timeline))
    })
}

/// Record the exact set of [`AnimationSetKey`]s for which `DisplayListBuilder::build` emitted
/// 100% compositor-bound `opacity` / `transform` animations in `pipeline_id`.
pub fn report_compositor_active_nodes(pipeline_id: PipelineId, keys: &[AnimationSetKey]) {
    COMPOSITOR_BRIDGE.with(|bridge| {
        let mut bridge = bridge.borrow_mut();
        if keys.is_empty() {
            bridge.verified_nodes_by_pipeline.remove(&pipeline_id);
        } else {
            bridge
                .verified_nodes_by_pipeline
                .insert(pipeline_id, keys.iter().cloned().collect());
        }
    });
}

/// Returns true if `key` was verified by layout as having all its active animations/transitions
/// emitted as compositor-driven WebRender property bindings in the current display list.
pub fn is_node_compositor_active(pipeline_id: Option<BasePipelineId>, key: &AnimationSetKey) -> bool {
    let Some(pid) = pipeline_id.map(Into::into) else {
        return false;
    };
    COMPOSITOR_BRIDGE.with(|bridge| {
        bridge
            .borrow()
            .verified_nodes_by_pipeline
            .get(&pid)
            .is_some_and(|keys| keys.contains(key))
    })
}

#[derive(Clone, Debug)]
pub struct ExtractedNodeCompositorAnimations {
    pub opacity: Option<CompositorOpacityAnimation>,
    pub transform: Option<CompositorTransformAnimation>,
    pub covers_all_ticking: bool,
}

#[derive(Clone, Copy)]
enum ActivePropertySource<'a> {
    Animation(&'a Animation),
    Transition(&'a Transition),
}

fn transform_op_to_compositor(
    op: &TransformOperation,
    width_len: Length,
    height_len: Length,
) -> Option<CompositorTransformOp> {
    match op {
        TransformOperation::Translate(x, y) => Some(CompositorTransformOp::Translate3D([
            x.resolve(width_len).px(),
            y.resolve(height_len).px(),
            0.0,
        ])),
        TransformOperation::TranslateX(x) => Some(CompositorTransformOp::Translate3D([
            x.resolve(width_len).px(),
            0.0,
            0.0,
        ])),
        TransformOperation::TranslateY(y) => Some(CompositorTransformOp::Translate3D([
            0.0,
            y.resolve(height_len).px(),
            0.0,
        ])),
        TransformOperation::TranslateZ(z) => Some(CompositorTransformOp::Translate3D([
            0.0,
            0.0,
            z.px(),
        ])),
        TransformOperation::Translate3D(x, y, z) => Some(CompositorTransformOp::Translate3D([
            x.resolve(width_len).px(),
            y.resolve(height_len).px(),
            z.px(),
        ])),
        TransformOperation::Scale(sx, sy) => {
            Some(CompositorTransformOp::Scale3D([*sx, *sy, 1.0]))
        },
        TransformOperation::ScaleX(sx) => Some(CompositorTransformOp::Scale3D([*sx, 1.0, 1.0])),
        TransformOperation::ScaleY(sy) => Some(CompositorTransformOp::Scale3D([1.0, *sy, 1.0])),
        TransformOperation::ScaleZ(sz) => Some(CompositorTransformOp::Scale3D([1.0, 1.0, *sz])),
        TransformOperation::Scale3D(sx, sy, sz) => {
            Some(CompositorTransformOp::Scale3D([*sx, *sy, *sz]))
        },
        TransformOperation::Rotate(a) | TransformOperation::RotateZ(a) => {
            Some(CompositorTransformOp::RotateAxis {
                axis: [0.0, 0.0, 1.0],
                angle_rad: a.radians(),
            })
        },
        TransformOperation::RotateX(a) => Some(CompositorTransformOp::RotateAxis {
            axis: [1.0, 0.0, 0.0],
            angle_rad: a.radians(),
        }),
        TransformOperation::RotateY(a) => Some(CompositorTransformOp::RotateAxis {
            axis: [0.0, 1.0, 0.0],
            angle_rad: a.radians(),
        }),
        TransformOperation::Rotate3D(x, y, z, a) => {
            let (nx, ny, nz, na) = get_normalized_vector_and_angle(*x, *y, *z, *a);
            Some(CompositorTransformOp::RotateAxis {
                axis: [nx, ny, nz],
                angle_rad: na.radians(),
            })
        },
        TransformOperation::Skew(ax, ay) => Some(CompositorTransformOp::Skew([
            ax.radians(),
            ay.radians(),
        ])),
        TransformOperation::SkewX(ax) => Some(CompositorTransformOp::Skew([ax.radians(), 0.0])),
        TransformOperation::SkewY(ay) => Some(CompositorTransformOp::Skew([0.0, ay.radians()])),
        _ => None,
    }
}

fn transform_list_to_analytic_pair(
    from: &ComputedTransform,
    to: &ComputedTransform,
    width_len: Length,
    height_len: Length,
) -> Option<(Vec<CompositorTransformOp>, Vec<CompositorTransformOp>)> {
    if from.0.len() != to.0.len() || from.0.is_empty() {
        return None;
    }
    let mut from_ops = Vec::with_capacity(from.0.len());
    let mut to_ops = Vec::with_capacity(to.0.len());
    for (f, t) in from.0.iter().zip(to.0.iter()) {
        let cf = transform_op_to_compositor(f, width_len, height_len)?;
        let ct = transform_op_to_compositor(t, width_len, height_len)?;
        match (&cf, &ct) {
            (CompositorTransformOp::Translate3D(_), CompositorTransformOp::Translate3D(_))
            | (CompositorTransformOp::Scale3D(_), CompositorTransformOp::Scale3D(_))
            | (CompositorTransformOp::Skew(_), CompositorTransformOp::Skew(_)) => {},
            (
                CompositorTransformOp::RotateAxis { axis: a1, .. },
                CompositorTransformOp::RotateAxis { axis: a2, .. },
            ) if (a1[0] - a2[0]).abs() < 1e-4
                && (a1[1] - a2[1]).abs() < 1e-4
                && (a1[2] - a2[2]).abs() < 1e-4 => {},
            _ => return None,
        }
        from_ops.push(cf);
        to_ops.push(ct);
    }
    Some((from_ops, to_ops))
}

fn computed_transform_to_layout_transform(
    transform: &ComputedTransform,
    length_rect: &Rect<Length, euclid::UnknownUnit>,
) -> Option<LayoutTransform> {
    let (m, _) = transform.to_transform_3d_matrix(Some(length_rect)).ok()?;
    let lt = LayoutTransform::from_untyped(&m);
    lt.is_invertible().then_some(lt)
}

fn matrices_approx_eq(a: &LayoutTransform, b: &LayoutTransform) -> bool {
    let arr_a = a.to_array();
    let arr_b = b.to_array();
    arr_a
        .iter()
        .zip(arr_b.iter())
        .enumerate()
        .all(|(idx, (x, y))| {
            let tol = if idx >= 12 { 0.05 } else { 1e-3 };
            (x - y).abs() <= tol
        })
}

fn find_animation_timing_function(
    style: &ComputedValues,
    anim_name: &str,
) -> Option<CompositorTimingFunction> {
    let ui = style.get_ui();
    let mut found = None;
    for (idx, name) in ui.animation_name_iter().enumerate() {
        if name
            .as_atom()
            .is_some_and(|a| <_ as AsRef<str>>::as_ref(a) == anim_name)
        {
            if found.is_some() {
                return None;
            }
            found = Some(CompositorTimingFunction::from(&ui.animation_timing_function_mod(idx)));
        }
    }
    found
}

fn find_transition_timing_function(
    style: &ComputedValues,
    longhand: LonghandId,
) -> Option<CompositorTimingFunction> {
    let ui = style.get_ui();
    let mut found = None;
    for prop in style.transition_properties() {
        let physical = prop.property.as_borrowed().to_physical(style.writing_mode);
        if matches!(physical, PropertyDeclarationId::Longhand(id) if id == longhand) {
            found = Some(CompositorTimingFunction::from(
                &ui.transition_timing_function_mod(prop.index),
            ));
        }
    }
    found
}

fn build_normalized_probe_set(anim: &Animation, reversed: bool) -> (ElementAnimationSet, f64) {
    let mut probe = anim.clone();
    probe.state = AnimationState::Running;
    probe.fill_mode = AnimationFillMode::Both;
    probe.direction = if reversed {
        AnimationDirection::Reverse
    } else {
        AnimationDirection::Normal
    };
    probe.current_direction = probe.direction;
    probe.iteration_state = KeyframesIterationState::Finite(0.0, 1.0);
    probe.started_at = 0.0;
    probe.delay = 0.0;
    let duration = probe.duration;
    let probe_set = ElementAnimationSet {
        animations: vec![probe],
        transitions: Vec::new(),
        dirty: false,
    };
    (probe_set, duration)
}

fn extract_opacity_track(
    source: ActivePropertySource<'_>,
    style: &ComputedValues,
    timeline_now: f64,
    before_delay_opacity: f32,
) -> Option<CompositorOpacityAnimation> {
    let key = next_compositor_property_binding_key::<f32>();
    match source {
        ActivePropertySource::Transition(tr) => {
            let duration = tr.property_animation.duration;
            if duration <= 0.0 || !duration.is_finite() {
                return None;
            }
            let tf = find_transition_timing_function(style, LonghandId::Opacity)?;
            if (tf.evaluate(0.0, duration)).abs() > 1e-5
                || (tf.evaluate(1.0, duration) - 1.0).abs() > 1e-5
            {
                return None;
            }
            let AnimationValue::Opacity(from) = tr.calculate_value(tr.start_time) else {
                return None;
            };
            let AnimationValue::Opacity(to) = tr.calculate_value(tr.start_time + duration) else {
                return None;
            };
            for &p in &[0.1, 0.25, 0.5, 0.75, 0.9] {
                let t = tr.start_time + duration * p;
                let AnimationValue::Opacity(actual) = tr.calculate_value(t) else {
                    return None;
                };
                let predicted = from + (to - from) * (tf.evaluate(p, duration) as f32);
                if (actual - predicted).abs() > 1e-3 {
                    return None;
                }
            }
            let timing = CompositorAnimationTiming {
                duration_secs: duration,
                elapsed_from_start_secs: timeline_now - tr.start_time,
                current_iteration: 0.0,
                max_iterations: Some(1.0),
                direction: CompositorAnimationDirection::Normal,
                initial_reversed: false,
                fill_mode: CompositorFillMode::Forwards,
            };
            let anim = CompositorOpacityAnimation {
                key,
                initial_value: style.get_effects().opacity.clamp(0.0, 1.0),
                before_delay_value: from.clamp(0.0, 1.0),
                after_end_value: to.clamp(0.0, 1.0),
                timing,
                curve: CompositorOpacityCurve::Analytic {
                    from,
                    to,
                    timing_function: tf,
                },
            };
            let (eval_initial, _) = anim.evaluate(0.0);
            Some(CompositorOpacityAnimation {
                initial_value: eval_initial,
                ..anim
            })
        },
        ActivePropertySource::Animation(anim) => {
            if anim.is_scroll_driven() || anim.duration <= 0.0 || !anim.duration.is_finite() {
                return None;
            }
            let (probe_fwd, duration) = build_normalized_probe_set(anim, false);
            let opacity_id = OwnedPropertyDeclarationId::Longhand(LonghandId::Opacity);
            let start_map = probe_fwd.get_value_map_for_active_animations(0.0)?;
            let end_map = probe_fwd.get_value_map_for_active_animations(duration)?;
            let AnimationValue::Opacity(from) = start_map.get(&opacity_id)? else {
                return None;
            };
            let AnimationValue::Opacity(to) = end_map.get(&opacity_id)? else {
                return None;
            };

            let tf = find_animation_timing_function(style, anim.name.as_ref());
            let analytic = tf.as_ref().and_then(|tf| {
                let mut ok = true;
                for &p in &[0.1, 0.25, 0.5, 0.75, 0.9] {
                    let map = probe_fwd.get_value_map_for_active_animations(duration * p)?;
                    let AnimationValue::Opacity(actual) = map.get(&opacity_id)? else {
                        return None;
                    };
                    let predicted = *from + (*to - *from) * (tf.evaluate(p, duration) as f32);
                    if (actual - predicted).abs() > 1e-3 {
                        ok = false;
                        break;
                    }
                }
                ok.then_some(CompositorOpacityCurve::Analytic {
                    from: *from,
                    to: *to,
                    timing_function: tf.clone(),
                })
            });

            let curve = match analytic {
                Some(curve) => curve,
                None => {
                    if tf.as_ref().is_some_and(CompositorTimingFunction::is_steps) {
                        return None;
                    }
                    const SAMPLES: usize = 128;
                    let mut forward = Vec::with_capacity(SAMPLES + 1);
                    for i in 0..=SAMPLES {
                        let t = duration * (i as f64 / SAMPLES as f64);
                        let map = probe_fwd.get_value_map_for_active_animations(t)?;
                        let AnimationValue::Opacity(v) = map.get(&opacity_id)? else {
                            return None;
                        };
                        forward.push(v.clamp(0.0, 1.0));
                    }
                    let reverse = if anim.direction != AnimationDirection::Normal {
                        let (probe_rev, _) = build_normalized_probe_set(anim, true);
                        let mut rev = Vec::with_capacity(SAMPLES + 1);
                        for i in 0..=SAMPLES {
                            let t = duration * (i as f64 / SAMPLES as f64);
                            let map = probe_rev.get_value_map_for_active_animations(t)?;
                            let AnimationValue::Opacity(v) = map.get(&opacity_id)? else {
                                return None;
                            };
                            rev.push(v.clamp(0.0, 1.0));
                        }
                        Some(rev)
                    } else {
                        None
                    };
                    CompositorOpacityCurve::Sampled { forward, reverse }
                },
            };

            let (current_iteration, max_iterations) = match anim.iteration_state {
                KeyframesIterationState::Finite(cur, max) => (cur, Some(max)),
                KeyframesIterationState::Infinite(cur) => (cur, None),
            };
            let timing = CompositorAnimationTiming {
                duration_secs: anim.duration,
                elapsed_from_start_secs: timeline_now - anim.started_at,
                current_iteration,
                max_iterations,
                direction: anim.direction.into(),
                initial_reversed: anim.current_direction == AnimationDirection::Reverse,
                fill_mode: anim.fill_mode.into(),
            };
            let result = CompositorOpacityAnimation {
                key,
                initial_value: before_delay_opacity.clamp(0.0, 1.0),
                before_delay_value: before_delay_opacity.clamp(0.0, 1.0),
                after_end_value: before_delay_opacity.clamp(0.0, 1.0),
                timing,
                curve,
            };
            let (eval_initial, _) = result.evaluate(0.0);
            Some(CompositorOpacityAnimation {
                initial_value: eval_initial,
                ..result
            })
        },
    }
}

#[expect(clippy::too_many_arguments)]
fn extract_transform_track(
    source: ActivePropertySource<'_>,
    style: &ComputedValues,
    timeline_now: f64,
    before_delay_transform: LayoutTransform,
    static_post_transform: LayoutTransform,
    transform_origin: [f32; 3],
    length_rect: &Rect<Length, euclid::UnknownUnit>,
) -> Option<CompositorTransformAnimation> {
    let key = next_compositor_property_binding_key::<LayoutTransform>();
    let width_len = length_rect.size.width;
    let height_len = length_rect.size.height;
    let wrap_matrix = |raw: LayoutTransform| -> Option<LayoutTransform> {
        let m = layout_transform_change_basis(&raw.then(&static_post_transform), transform_origin);
        m.is_invertible().then_some(m)
    };

    match source {
        ActivePropertySource::Transition(tr) => {
            let duration = tr.property_animation.duration;
            if duration <= 0.0 || !duration.is_finite() {
                return None;
            }
            let tf = find_transition_timing_function(style, LonghandId::Transform)?;
            if (tf.evaluate(0.0, duration)).abs() > 1e-5
                || (tf.evaluate(1.0, duration) - 1.0).abs() > 1e-5
            {
                return None;
            }
            let AnimationValue::Transform(from_t) = tr.calculate_value(tr.start_time) else {
                return None;
            };
            let AnimationValue::Transform(to_t) = tr.calculate_value(tr.start_time + duration)
            else {
                return None;
            };
            let to_full = wrap_matrix(computed_transform_to_layout_transform(&to_t, length_rect)?)?;
            let from_full =
                wrap_matrix(computed_transform_to_layout_transform(&from_t, length_rect)?)?;

            let analytic = transform_list_to_analytic_pair(&from_t, &to_t, width_len, height_len)
                .and_then(|(from_ops, to_ops)| {
                    for &p in &[0.1, 0.25, 0.5, 0.75, 0.9] {
                        let t = tr.start_time + duration * p;
                        let AnimationValue::Transform(actual_t) = tr.calculate_value(t) else {
                            return None;
                        };
                        let actual_m =
                            computed_transform_to_layout_transform(&actual_t, length_rect)?;
                        let eased = tf.evaluate(p, duration);
                        let mut pred = LayoutTransform::identity();
                        for (a, b) in from_ops.iter().zip(to_ops.iter()) {
                            let op_mat = a.interpolate(b, eased)?;
                            pred = op_mat.then(&pred);
                        }
                        if !matrices_approx_eq(&actual_m, &pred) {
                            return None;
                        }
                    }
                    Some(CompositorTransformCurve::AnalyticOps {
                        from: from_ops,
                        to: to_ops,
                        timing_function: tf.clone(),
                    })
                });

            let curve = match analytic {
                Some(curve) => curve,
                None => {
                    if tf.is_steps() {
                        return None;
                    }
                    const SAMPLES: usize = 128;
                    let mut forward = Vec::with_capacity(SAMPLES + 1);
                    for i in 0..=SAMPLES {
                        let t = tr.start_time + duration * (i as f64 / SAMPLES as f64);
                        let AnimationValue::Transform(val) = tr.calculate_value(t) else {
                            return None;
                        };
                        let m = computed_transform_to_layout_transform(&val, length_rect)?;
                        let _ = wrap_matrix(m)?;
                        forward.push(m);
                    }
                    CompositorTransformCurve::SampledMatrices {
                        forward,
                        reverse: None,
                    }
                },
            };

            let anim = CompositorTransformAnimation {
                key,
                initial_value: before_delay_transform,
                before_delay_value: from_full,
                after_end_value: to_full,
                static_post_transform,
                transform_origin,
                timing: CompositorAnimationTiming {
                    duration_secs: duration,
                    elapsed_from_start_secs: timeline_now - tr.start_time,
                    current_iteration: 0.0,
                    max_iterations: Some(1.0),
                    direction: CompositorAnimationDirection::Normal,
                    initial_reversed: false,
                    fill_mode: CompositorFillMode::Forwards,
                },
                curve,
            };
            let (eval_initial, _) = anim.evaluate(0.0);
            Some(CompositorTransformAnimation {
                initial_value: eval_initial,
                ..anim
            })
        },
        ActivePropertySource::Animation(anim) => {
            if anim.is_scroll_driven() || anim.duration <= 0.0 || !anim.duration.is_finite() {
                return None;
            }
            let (probe_fwd, duration) = build_normalized_probe_set(anim, false);
            let transform_id = OwnedPropertyDeclarationId::Longhand(LonghandId::Transform);
            let start_map = probe_fwd.get_value_map_for_active_animations(0.0)?;
            let end_map = probe_fwd.get_value_map_for_active_animations(duration)?;
            let AnimationValue::Transform(from_t) = start_map.get(&transform_id)? else {
                return None;
            };
            let AnimationValue::Transform(to_t) = end_map.get(&transform_id)? else {
                return None;
            };
            let _ = wrap_matrix(computed_transform_to_layout_transform(from_t, length_rect)?)?;
            let _ = wrap_matrix(computed_transform_to_layout_transform(to_t, length_rect)?)?;

            let tf = find_animation_timing_function(style, anim.name.as_ref());
            let analytic = tf.as_ref().and_then(|tf| {
                let (from_ops, to_ops) =
                    transform_list_to_analytic_pair(from_t, to_t, width_len, height_len)?;
                for &p in &[0.1, 0.25, 0.5, 0.75, 0.9] {
                    let map = probe_fwd.get_value_map_for_active_animations(duration * p)?;
                    let AnimationValue::Transform(actual_t) = map.get(&transform_id)? else {
                        return None;
                    };
                    let actual_m = computed_transform_to_layout_transform(actual_t, length_rect)?;
                    let eased = tf.evaluate(p, duration);
                    let mut pred = LayoutTransform::identity();
                    for (a, b) in from_ops.iter().zip(to_ops.iter()) {
                        let op_mat = a.interpolate(b, eased)?;
                        pred = op_mat.then(&pred);
                    }
                    if !matrices_approx_eq(&actual_m, &pred) {
                        return None;
                    }
                }
                Some(CompositorTransformCurve::AnalyticOps {
                    from: from_ops,
                    to: to_ops,
                    timing_function: tf.clone(),
                })
            });

            let curve = match analytic {
                Some(curve) => curve,
                None => {
                    if tf.as_ref().is_some_and(CompositorTimingFunction::is_steps) {
                        return None;
                    }
                    const SAMPLES: usize = 128;
                    let mut forward = Vec::with_capacity(SAMPLES + 1);
                    for i in 0..=SAMPLES {
                        let t = duration * (i as f64 / SAMPLES as f64);
                        let map = probe_fwd.get_value_map_for_active_animations(t)?;
                        let AnimationValue::Transform(val) = map.get(&transform_id)? else {
                            return None;
                        };
                        let m = computed_transform_to_layout_transform(val, length_rect)?;
                        let _ = wrap_matrix(m)?;
                        forward.push(m);
                    }
                    let reverse = if anim.direction != AnimationDirection::Normal {
                        let (probe_rev, _) = build_normalized_probe_set(anim, true);
                        let mut rev = Vec::with_capacity(SAMPLES + 1);
                        for i in 0..=SAMPLES {
                            let t = duration * (i as f64 / SAMPLES as f64);
                            let map = probe_rev.get_value_map_for_active_animations(t)?;
                            let AnimationValue::Transform(val) = map.get(&transform_id)? else {
                                return None;
                            };
                            let m = computed_transform_to_layout_transform(val, length_rect)?;
                            let _ = wrap_matrix(m)?;
                            rev.push(m);
                        }
                        Some(rev)
                    } else {
                        None
                    };
                    CompositorTransformCurve::SampledMatrices { forward, reverse }
                },
            };

            let (current_iteration, max_iterations) = match anim.iteration_state {
                KeyframesIterationState::Finite(cur, max) => (cur, Some(max)),
                KeyframesIterationState::Infinite(cur) => (cur, None),
            };
            let timing = CompositorAnimationTiming {
                duration_secs: anim.duration,
                elapsed_from_start_secs: timeline_now - anim.started_at,
                current_iteration,
                max_iterations,
                direction: anim.direction.into(),
                initial_reversed: anim.current_direction == AnimationDirection::Reverse,
                fill_mode: anim.fill_mode.into(),
            };
            let result = CompositorTransformAnimation {
                key,
                initial_value: before_delay_transform,
                before_delay_value: before_delay_transform,
                after_end_value: before_delay_transform,
                static_post_transform,
                transform_origin,
                timing,
                curve,
            };
            let (eval_initial, _) = result.evaluate(0.0);
            if !eval_initial.is_invertible() {
                return None;
            }
            Some(CompositorTransformAnimation {
                initial_value: eval_initial,
                ..result
            })
        },
    }
}

/// Inspect `element_set` and extract compositor-eligible `opacity` and/or `transform` tracks.
///
/// Only succeeds cleanly when every ticking animation/transition on the element targets
/// `LonghandId::Opacity` and/or `LonghandId::Transform`, without conflicting multiple sources
/// for the same property, and all extracted keyframe/transition curves resolve cleanly.
#[expect(clippy::too_many_arguments)]
pub fn extract_compositor_animations_for_node(
    element_set: &ElementAnimationSet,
    style: &ComputedValues,
    timeline_now_hint: f64,
    has_timeline_hint: bool,
    has_effective_transform: bool,
    is_transformable: bool,
    before_delay_transform: Option<LayoutTransform>,
    static_post_transform: LayoutTransform,
    transform_origin: [f32; 3],
    border_size_css_px: Option<(f32, f32)>,
) -> Option<ExtractedNodeCompositorAnimations> {
    let mut timeline_now = timeline_now_hint;
    if !has_timeline_hint {
        if let Some(new_anim) = element_set.animations.iter().find(|a| a.is_new) {
            timeline_now = new_anim.started_at - new_anim.delay;
        } else if let Some(new_tr) = element_set.transitions.iter().find(|t| t.is_new) {
            timeline_now = new_tr.start_time - new_tr.delay;
        } else {
            return None;
        }
    }

    let mut opacity_sources: Vec<ActivePropertySource<'_>> = Vec::new();
    let mut transform_sources: Vec<ActivePropertySource<'_>> = Vec::new();

    for anim in &element_set.animations {
        if !matches!(anim.state, AnimationState::Pending | AnimationState::Running) {
            continue;
        }
        if anim.number_of_animating_properties == 0 || anim.duration <= 0.0 || !anim.duration.is_finite() {
            return None;
        }
        let (probe, _) = build_normalized_probe_set(anim, false);
        let Some(map) = probe.get_value_map_for_active_animations(0.0) else {
            return None;
        };
        if map.len() != anim.number_of_animating_properties {
            return None;
        }
        for id in map.keys() {
            match id {
                OwnedPropertyDeclarationId::Longhand(LonghandId::Opacity) => {
                    opacity_sources.push(ActivePropertySource::Animation(anim));
                },
                OwnedPropertyDeclarationId::Longhand(LonghandId::Transform) => {
                    transform_sources.push(ActivePropertySource::Animation(anim));
                },
                _ => return None,
            }
        }
    }

    for tr in &element_set.transitions {
        if !matches!(tr.state, AnimationState::Pending | AnimationState::Running) {
            continue;
        }
        if tr.property_animation.duration <= 0.0 || !tr.property_animation.duration.is_finite() {
            return None;
        }
        match tr.property_animation.property_id() {
            PropertyDeclarationId::Longhand(LonghandId::Opacity) => {
                opacity_sources.push(ActivePropertySource::Transition(tr));
            },
            PropertyDeclarationId::Longhand(LonghandId::Transform) => {
                transform_sources.push(ActivePropertySource::Transition(tr));
            },
            _ => return None,
        }
    }

    if opacity_sources.is_empty() && transform_sources.is_empty() {
        return None;
    }

    // Multiple active animations/transitions competing on the same property are left to main thread.
    if opacity_sources.len() > 1 || transform_sources.len() > 1 {
        return None;
    }

    let opacity_track = if let Some(&source) = opacity_sources.first() {
        Some(extract_opacity_track(
            source,
            style,
            timeline_now,
            style.get_effects().opacity,
        )?)
    } else {
        None
    };

    let transform_track = if let Some(&source) = transform_sources.first() {
        if !is_transformable || !has_effective_transform {
            return None;
        }
        let (w_px, h_px) = border_size_css_px?;
        let length_rect = Rect::from_size(euclid::Size2D::new(
            Length::new(w_px.max(0.0)),
            Length::new(h_px.max(0.0)),
        ));
        let base_tf = before_delay_transform?;
        Some(extract_transform_track(
            source,
            style,
            timeline_now,
            base_tf,
            static_post_transform,
            transform_origin,
            &length_rect,
        )?)
    } else {
        None
    };

    Some(ExtractedNodeCompositorAnimations {
        opacity: opacity_track,
        transform: transform_track,
        covers_all_ticking: true,
    })
}

#[cfg(test)]
mod mandatory_snap_tests {
    use std::time::{Duration, Instant};

    use webrender_api::units::LayoutVector2D;
    use webrender_api::{ExternalScrollId, PipelineId as WebRenderPipelineId};

    use super::*;

    fn sample_scroll_id() -> ExternalScrollId {
        ExternalScrollId(42, WebRenderPipelineId(0, 1))
    }

    fn simulate_wheel_burst(total_px: f32, frames: usize) -> Vec<(Duration, f32)> {
        let mut remaining = total_px;
        let mut out = Vec::with_capacity(frames);
        let mut t_ms = 0u64;
        for i in 0..frames {
            let dt = if i == 0 { 0.008 } else { 0.016 };
            let factor = 1.0 - (-dt / 0.080_f32).exp();
            let step = remaining * factor;
            remaining -= step;
            out.push((Duration::from_millis(t_ms), step));
            t_ms += 16;
        }
        out
    }

    fn make_snap_preview(
        scroll_id: ExternalScrollId,
        old_y: f32,
        new_y: f32,
    ) -> ScrollDeltaPreview {
        ScrollDeltaPreview {
            external_id: scroll_id,
            old_offset: LayoutVector2D::new(0.0, old_y),
            new_offset: LayoutVector2D::new(0.0, new_y),
            x_strictness: ScrollSnapStrictness::None,
            y_strictness: ScrollSnapStrictness::Mandatory,
        }
    }

    #[test]
    fn smooth_wheel_notch_snaps_once_and_absorbs_tail() {
        let mut tracker = MandatorySnapGestureTracker::default();
        let sid = sample_scroll_id();
        let t0 = Instant::now();
        let burst = simulate_wheel_burst(120.0, 25);

        let mut snaps = 0;
        let mut offset = 0.0_f32;
        for (dt, dy) in burst {
            let now = t0 + dt;
            let delta = LayoutVector2D::new(0.0, dy);
            if !tracker.should_absorb(sid, delta, now) {
                let preview = make_snap_preview(sid, offset, offset + 400.0);
                tracker.record_if_mandatory_snap(&preview, delta, now);
                offset += 400.0;
                snaps += 1;
            }
        }
        assert_eq!(snaps, 1);
        assert_eq!(offset, 400.0);
    }

    #[test]
    fn high_sensitivity_wheel_notch_snaps_once() {
        let mut tracker = MandatorySnapGestureTracker::default();
        let sid = sample_scroll_id();
        let t0 = Instant::now();
        let burst = simulate_wheel_burst(240.0, 25);

        let mut snaps = 0;
        for (dt, dy) in burst {
            let now = t0 + dt;
            let delta = LayoutVector2D::new(0.0, dy);
            if !tracker.should_absorb(sid, delta, now) {
                let preview = make_snap_preview(sid, 0.0, 400.0);
                tracker.record_if_mandatory_snap(&preview, delta, now);
                snaps += 1;
            }
        }
        assert_eq!(snaps, 1);
    }

    #[test]
    fn deliberate_second_wheel_notch_unlocks_for_slide_2() {
        for retrigger_ms in [112u64, 224u64] {
            let mut tracker = MandatorySnapGestureTracker::default();
            let sid = sample_scroll_id();
            let t0 = Instant::now();
            let mut remaining = 120.0_f32;
            let mut snaps = 0;
            let mut added_second = false;

            for i in 0..30 {
                let t_ms = (i as u64) * 16;
                if t_ms == retrigger_ms && !added_second {
                    remaining += 120.0;
                    added_second = true;
                }
                let dt = if i == 0 { 0.008 } else { 0.016 };
                let step = remaining * (1.0 - (-dt / 0.080_f32).exp());
                remaining -= step;
                let now = t0 + Duration::from_millis(t_ms);
                let delta = LayoutVector2D::new(0.0, step);
                if !tracker.should_absorb(sid, delta, now) {
                    let preview = make_snap_preview(
                        sid,
                        snaps as f32 * 400.0,
                        (snaps + 1) as f32 * 400.0,
                    );
                    tracker.record_if_mandatory_snap(&preview, delta, now);
                    snaps += 1;
                }
            }
            assert_eq!(
                snaps, 2,
                "expected 2 snaps for retrigger at {retrigger_ms}ms"
            );
        }
    }

    #[test]
    fn immediate_direction_reversal_unlocks() {
        let mut tracker = MandatorySnapGestureTracker::default();
        let sid = sample_scroll_id();
        let t0 = Instant::now();
        let trigger = LayoutVector2D::new(0.0, 11.4);
        assert!(!tracker.should_absorb(sid, trigger, t0));
        tracker.record_if_mandatory_snap(&make_snap_preview(sid, 0.0, 400.0), trigger, t0);

        let same_dir = LayoutVector2D::new(0.0, 16.0);
        assert!(tracker.should_absorb(sid, same_dir, t0 + Duration::from_millis(16)));

        let reverse = LayoutVector2D::new(0.0, -11.4);
        assert!(!tracker.should_absorb(sid, reverse, t0 + Duration::from_millis(32)));
    }

    #[test]
    fn touchpad_swipe_and_kinetic_coast_absorbs_entire_gesture() {
        let mut tracker = MandatorySnapGestureTracker::default();
        let sid = sample_scroll_id();
        let t0 = Instant::now();
        let swipe = [4.0_f32, 9.0, 14.0, 16.0, 13.0, 9.0, 5.0];

        let mut snaps = 0;
        let mut ms = 0u64;
        for &dy in &swipe {
            let now = t0 + Duration::from_millis(ms);
            let delta = LayoutVector2D::new(0.0, dy);
            if !tracker.should_absorb(sid, delta, now) {
                tracker.record_if_mandatory_snap(&make_snap_preview(sid, 0.0, 400.0), delta, now);
                snaps += 1;
            }
            ms += 16;
        }

        let mut v = 600.0_f32;
        for _ in 0..50 {
            let dy = (v * 0.016).max(0.3);
            let now = t0 + Duration::from_millis(ms);
            assert!(
                tracker.should_absorb(sid, LayoutVector2D::new(0.0, dy), now),
                "coast delta {dy} at {ms}ms should be absorbed"
            );
            v *= (-0.016_f32 / 0.24_f32).exp();
            ms += 16;
        }
        assert_eq!(snaps, 1);
    }

    #[test]
    fn touchpad_slowdown_before_lift_stays_absorbed_during_mild_coast() {
        let mut tracker = MandatorySnapGestureTracker::default();
        let sid = sample_scroll_id();
        let t0 = Instant::now();
        let swipe = [4.0_f32, 8.0, 12.0, 14.0, 11.0, 8.0, 5.0, 3.0];

        let mut snaps = 0;
        for (i, &dy) in swipe.iter().enumerate() {
            let now = t0 + Duration::from_millis((i as u64) * 25);
            let delta = LayoutVector2D::new(0.0, dy);
            if !tracker.should_absorb(sid, delta, now) {
                tracker.record_if_mandatory_snap(&make_snap_preview(sid, 0.0, 400.0), delta, now);
                snaps += 1;
            }
        }
        assert_eq!(snaps, 1);
        let coast_now = t0 + Duration::from_millis(200);
        assert!(tracker.should_absorb(sid, LayoutVector2D::new(0.0, 8.0), coast_now));
    }

    #[test]
    fn uninterpolated_discrete_wheel_pair_unlocks_immediately() {
        let mut tracker = MandatorySnapGestureTracker::default();
        let sid = sample_scroll_id();
        let t0 = Instant::now();
        let d = LayoutVector2D::new(0.0, 76.0);
        assert!(!tracker.should_absorb(sid, d, t0));
        tracker.record_if_mandatory_snap(&make_snap_preview(sid, 0.0, 400.0), d, t0);

        assert!(!tracker.should_absorb(sid, d, t0 + Duration::from_millis(40)));
    }

    #[test]
    fn idle_gap_unlocks_next_gesture() {
        let mut tracker = MandatorySnapGestureTracker::default();
        let sid = sample_scroll_id();
        let t0 = Instant::now();
        let d = LayoutVector2D::new(0.0, 11.4);
        assert!(!tracker.should_absorb(sid, d, t0));
        tracker.record_if_mandatory_snap(&make_snap_preview(sid, 0.0, 400.0), d, t0);

        assert!(!tracker.should_absorb(sid, d, t0 + Duration::from_millis(120)));
    }

    #[test]
    fn covering_snap_area_does_not_lock() {
        let mut tracker = MandatorySnapGestureTracker::default();
        let sid = sample_scroll_id();
        let t0 = Instant::now();
        let d = LayoutVector2D::new(0.0, 15.0);
        let free_preview = make_snap_preview(sid, 100.0, 115.0);
        tracker.record_if_mandatory_snap(&free_preview, d, t0);

        assert!(!tracker.should_absorb(
            sid,
            LayoutVector2D::new(0.0, 15.0),
            t0 + Duration::from_millis(16),
        ));
    }
}

#[cfg(test)]
mod compositor_animation_tests {
    use super::*;

    #[test]
    fn timing_function_evaluates_cubic_steps_and_linear_stops() {
        let linear = CompositorTimingFunction::Linear;
        assert!((linear.evaluate(0.25, 1.0) - 0.25).abs() < 1e-6);

        let ease = CompositorTimingFunction::CubicBezier {
            x1: 0.25,
            y1: 0.1,
            x2: 0.25,
            y2: 1.0,
        };
        let ease_mid = ease.evaluate(0.5, 1.0);
        assert!(ease_mid > 0.75 && ease_mid < 0.85, "ease(0.5)={ease_mid}");

        let step_end = CompositorTimingFunction::Steps {
            steps: 4,
            position: CompositorStepPosition::JumpEnd,
        };
        assert!((step_end.evaluate(0.0, 1.0) - 0.0).abs() < 1e-6);
        assert!((step_end.evaluate(0.49, 1.0) - 0.25).abs() < 1e-6);
        assert!((step_end.evaluate(0.51, 1.0) - 0.5).abs() < 1e-6);

        let step_start = CompositorTimingFunction::Steps {
            steps: 4,
            position: CompositorStepPosition::JumpStart,
        };
        assert!((step_start.evaluate(0.0, 1.0) - 0.25).abs() < 1e-6);

        let stops = CompositorTimingFunction::LinearStops(vec![
            CompositorLinearStop { x: 0.0, y: 0.0 },
            CompositorLinearStop { x: 0.5, y: 0.2 },
            CompositorLinearStop { x: 1.0, y: 1.0 },
        ]);
        assert!((stops.evaluate(0.25, 1.0) - 0.1).abs() < 1e-5);
        assert!((stops.evaluate(0.75, 1.0) - 0.6).abs() < 1e-5);
    }

    #[test]
    fn opacity_animation_handles_delay_alternate_and_forwards_fill() {
        let anim = CompositorOpacityAnimation {
            key: next_compositor_property_binding_key(),
            initial_value: 0.2,
            before_delay_value: 0.2,
            after_end_value: 0.2,
            timing: CompositorAnimationTiming {
                duration_secs: 1.0,
                elapsed_from_start_secs: -0.5,
                current_iteration: 0.0,
                max_iterations: Some(2.0),
                direction: CompositorAnimationDirection::Alternate,
                initial_reversed: false,
                fill_mode: CompositorFillMode::Both,
            },
            curve: CompositorOpacityCurve::Analytic {
                from: 0.0,
                to: 1.0,
                timing_function: CompositorTimingFunction::Linear,
            },
        };

        // In delay with `both` fill mode -> clamped to keyframe 0% (0.0).
        let (v0, done0) = anim.evaluate(0.0);
        assert!(!done0 && (v0 - 0.0).abs() < 1e-5);

        // First iteration at 0.25s after start (0.75s delta from -0.5s).
        let (v1, done1) = anim.evaluate(0.75);
        assert!(!done1 && (v1 - 0.25).abs() < 1e-5);

        // Second iteration (reversed) at 1.25s after start (1.75s delta).
        let (v2, done2) = anim.evaluate(1.75);
        assert!(!done2 && (v2 - 0.75).abs() < 1e-5);

        // Finished with `both` fill -> holds end of reversed iteration (0.0).
        let (v_end, done_end) = anim.evaluate(3.0);
        assert!(done_end && (v_end - 0.0).abs() < 1e-5);
    }

    #[test]
    fn transform_animation_preserves_360_degree_rotation_and_translation() {
        let spin = CompositorTransformAnimation {
            key: next_compositor_property_binding_key(),
            initial_value: LayoutTransform::identity(),
            before_delay_value: LayoutTransform::identity(),
            after_end_value: LayoutTransform::identity(),
            static_post_transform: LayoutTransform::identity(),
            transform_origin: [40.0, 40.0, 0.0],
            timing: CompositorAnimationTiming {
                duration_secs: 1.0,
                elapsed_from_start_secs: 0.0,
                current_iteration: 0.0,
                max_iterations: Some(1.0),
                direction: CompositorAnimationDirection::Normal,
                initial_reversed: false,
                fill_mode: CompositorFillMode::Forwards,
            },
            curve: CompositorTransformCurve::AnalyticOps {
                from: vec![CompositorTransformOp::RotateAxis {
                    axis: [0.0, 0.0, 1.0],
                    angle_rad: 0.0,
                }],
                to: vec![CompositorTransformOp::RotateAxis {
                    axis: [0.0, 0.0, 1.0],
                    angle_rad: std::f32::consts::TAU,
                }],
                timing_function: CompositorTimingFunction::Linear,
            },
        };
        let (mid, done) = spin.evaluate(0.5);
        assert!(!done);
        // At 180deg around (40,40), m11 ≈ -1.0, m22 ≈ -1.0.
        assert!((mid.m11 + 1.0).abs() < 1e-4, "m11={}", mid.m11);
        assert!((mid.m22 + 1.0).abs() < 1e-4, "m22={}", mid.m22);

        let slide = CompositorTransformAnimation {
            curve: CompositorTransformCurve::AnalyticOps {
                from: vec![CompositorTransformOp::Translate3D([0.0, 0.0, 0.0])],
                to: vec![CompositorTransformOp::Translate3D([280.0, 0.0, 0.0])],
                timing_function: CompositorTimingFunction::Linear,
            },
            ..spin
        };
        let (mid_slide, _) = slide.evaluate(0.5);
        assert!((mid_slide.m41 - 140.0).abs() < 1e-3, "m41={}", mid_slide.m41);
    }
}
