/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! CSS Scroll-Driven Animations (`scroll()`, `view()`, `scroll-timeline-*`,
//! `view-timeline-*`, `animation-range-*`, `timeline-scope`) progress evaluation.

use std::sync::Arc;

use app_units::Au;
use euclid::SideOffsets2D;
use paint_api::display_list::{ScrollTree, ScrollableNodeInfo, SpatialTreeNodeInfo};
use rustc_hash::FxHashMap;
use servo_base::id::PipelineId;
use style::Atom;
use style::animation::{AnimationSetKey, DocumentAnimationSet, ScrollDrivenAnimationData};
use style::dom::OpaqueNode;
use style::logical_geometry::WritingMode;
use style::values::computed::{
    AnimationRangeEnd, AnimationRangeStart, LengthPercentage, ScrollAxis, ViewTimelineInset,
};
use style::values::generics::animation::GenericAnimationTimeline;
use style::values::generics::length::GenericLengthPercentageOrAuto;
use style::values::specified::ScopedName;
use style::values::specified::animation::{Scroller, TimelineRangeName};
use webrender_api::ExternalScrollId;
use webrender_api::units::{LayoutPixel, LayoutSize, LayoutVector2D};

use crate::fragment_tree::{BoxFragment, Fragment, FragmentFlags, FragmentTree};
use crate::geom::{PhysicalRect, PhysicalVec};
use crate::style_ext::ComputedValuesExt;

/// Minimum scrollable overflow (in CSS px) required for a scroll/view timeline
/// to be active. Sub-half-pixel differences (`< 0.5px`) come from `Au`/`f32`
/// rounding when a scroll container's content equals its padding box and round
/// to 0 scrollable pixels in CSSOM/Blink.
const MIN_SCROLL_RANGE_PX: f32 = 0.5;

#[derive(Clone, Copy, Debug)]
struct ScrollerInfo {
    offset: LayoutVector2D,
    max_scroll: LayoutSize,
    viewport_size: LayoutSize,
    writing_mode: WritingMode,
    scroll_padding: SideOffsets2D<f32, LayoutPixel>,
}

impl ScrollerInfo {
    fn from_scrollable_node(
        info: &ScrollableNodeInfo,
        writing_mode: WritingMode,
        scroll_padding: SideOffsets2D<f32, LayoutPixel>,
    ) -> Self {
        let max_x = (info.content_rect.width() - info.clip_rect.width()).max(0.0);
        let max_y = (info.content_rect.height() - info.clip_rect.height()).max(0.0);
        Self {
            offset: info.offset,
            max_scroll: LayoutSize::new(max_x, max_y),
            viewport_size: info.clip_rect.size(),
            writing_mode,
            scroll_padding,
        }
    }

    fn axis_metrics(&self, axis: ScrollAxis) -> (f32, f32, f32, f32, f32) {
        let is_vertical = axis_is_vertical(axis, self.writing_mode);
        if is_vertical {
            (
                self.offset.y,
                self.max_scroll.height,
                self.viewport_size.height,
                self.scroll_padding.top,
                self.scroll_padding.bottom,
            )
        } else {
            (
                self.offset.x,
                self.max_scroll.width,
                self.viewport_size.width,
                self.scroll_padding.left,
                self.scroll_padding.right,
            )
        }
    }
}

#[derive(Clone, Debug)]
enum NamedTimelineDef {
    Scroll {
        scroller_node: OpaqueNode,
        axis: ScrollAxis,
    },
    View {
        subject_key: AnimationSetKey,
        axis: ScrollAxis,
        inset: ViewTimelineInset,
    },
}

#[derive(Clone, Debug)]
enum HoistedTimeline {
    Single(NamedTimelineDef),
    Ambiguous,
}

#[derive(Clone, Debug)]
struct ElementTimelineInfo {
    parent_node: Option<OpaqueNode>,
    nearest_scroller: Option<OpaqueNode>,
    border_rect_in_scroller: PhysicalRect<Au>,
    declared_scroll_timelines: Vec<(Atom, ScrollAxis)>,
    declared_view_timelines: Vec<(Atom, ScrollAxis, ViewTimelineInset)>,
    timeline_scope: ScopedName,
}

struct TimelineScene {
    pipeline_id: webrender_api::PipelineId,
    root_scroller: ScrollerInfo,
    scrollers: FxHashMap<OpaqueNode, ScrollerInfo>,
    elements: FxHashMap<AnimationSetKey, ElementTimelineInfo>,
    hoisted: FxHashMap<(OpaqueNode, Atom), HoistedTimeline>,
}

fn axis_is_vertical(axis: ScrollAxis, wm: WritingMode) -> bool {
    match axis {
        ScrollAxis::X => false,
        ScrollAxis::Y => true,
        ScrollAxis::Block => wm.is_horizontal(),
        ScrollAxis::Inline => !wm.is_horizontal(),
    }
}

fn scope_matches_name(scope: &ScopedName, name: &Atom) -> bool {
    if scope.value.is_none() {
        return false;
    }
    if scope.value.is_all() {
        return true;
    }
    scope.value.as_slice().iter().any(|ident| ident.0 == *name)
}

fn find_scroll_node_by_external_id<'a>(
    scroll_tree: &'a ScrollTree,
    external_id: ExternalScrollId,
) -> Option<&'a ScrollableNodeInfo> {
    scroll_tree.nodes.iter().find_map(|node| match node.info {
        SpatialTreeNodeInfo::Scroll(ref info) if info.external_id == external_id => Some(info),
        _ => None,
    })
}

impl TimelineScene {
    fn build(
        fragment_tree: &FragmentTree,
        scroll_tree: &ScrollTree,
        pipeline_id: PipelineId,
    ) -> Self {
        let wr_pipeline_id: webrender_api::PipelineId = pipeline_id.into();
        let root_external_id = ExternalScrollId(0, wr_pipeline_id);
        let root_padding = scroll_tree.scroll_padding_for_node(root_external_id);
        let root_scroller = find_scroll_node_by_external_id(scroll_tree, root_external_id)
            .map(|info| {
                ScrollerInfo::from_scrollable_node(
                    info,
                    WritingMode::horizontal_tb(),
                    root_padding,
                )
            })
            .unwrap_or_else(|| {
                let icb = fragment_tree.initial_containing_block.size;
                ScrollerInfo {
                    offset: LayoutVector2D::zero(),
                    max_scroll: LayoutSize::zero(),
                    viewport_size: LayoutSize::new(icb.width.to_f32_px(), icb.height.to_f32_px()),
                    writing_mode: WritingMode::horizontal_tb(),
                    scroll_padding: root_padding,
                }
            });

        let mut scene = Self {
            pipeline_id: wr_pipeline_id,
            root_scroller,
            scrollers: FxHashMap::default(),
            elements: FxHashMap::default(),
            hoisted: FxHashMap::default(),
        };

        for fragment in &fragment_tree.root_fragments {
            scene.visit_fragment(
                fragment,
                scroll_tree,
                None,
                None,
                PhysicalVec::zero(),
            );
        }

        scene.build_hoisted_timelines();
        scene
    }

    fn visit_fragment(
        &mut self,
        fragment: &Fragment,
        scroll_tree: &ScrollTree,
        parent_node: Option<OpaqueNode>,
        current_scroller: Option<OpaqueNode>,
        origin_in_scroller: PhysicalVec<Au>,
    ) {
        match fragment {
            Fragment::Box(box_fragment) | Fragment::Float(box_fragment) => {
                self.visit_box_fragment(
                    box_fragment,
                    scroll_tree,
                    parent_node,
                    current_scroller,
                    origin_in_scroller,
                );
            },
            Fragment::LayoutRoot(layout_root) => {
                let box_fragment = layout_root.inner_box_fragment();
                self.visit_box_fragment(
                    &box_fragment,
                    scroll_tree,
                    parent_node,
                    current_scroller,
                    origin_in_scroller,
                );
            },
            Fragment::Positioning(positioning) => {
                let child_origin = origin_in_scroller + positioning.base.rect().origin.to_vector();
                for child in &positioning.children {
                    self.visit_fragment(
                        child,
                        scroll_tree,
                        parent_node,
                        current_scroller,
                        child_origin,
                    );
                }
            },
            Fragment::AbsoluteOrFixedPositionedPlaceholder(_) |
            Fragment::Text(_) |
            Fragment::Image(_) |
            Fragment::IFrame(_) => {},
        }
    }

    fn visit_box_fragment(
        &mut self,
        box_fragment: &Arc<BoxFragment>,
        scroll_tree: &ScrollTree,
        parent_node: Option<OpaqueNode>,
        current_scroller: Option<OpaqueNode>,
        origin_in_scroller: PhysicalVec<Au>,
    ) {
        let box_with_style = box_fragment.with_style();
        let style = box_with_style.style();
        let flags = box_fragment.base.flags;
        let is_root = flags.contains(FragmentFlags::IS_ROOT_ELEMENT);
        let border_rect_in_scroller = box_fragment.border_rect().translate(origin_in_scroller);

        if is_root {
            self.root_scroller.writing_mode = style.writing_mode;
        }

        let mut next_parent_node = parent_node;
        let mut next_scroller = current_scroller;
        let mut child_origin =
            origin_in_scroller + box_fragment.content_rect().origin.to_vector();

        if let Some(tag) = box_fragment.base.tag &&
            tag.pseudo_element_chain.secondary.is_none()
        {
            let key = AnimationSetKey::new(tag.node, tag.pseudo_element_chain.primary);
            let is_primary_element = tag.pseudo_element_chain.is_empty();

            if is_primary_element {
                next_parent_node = Some(tag.node);

                if is_root {
                    self.scrollers.insert(tag.node, self.root_scroller);
                } else if style.establishes_scroll_container(flags) {
                    let scroller_info = box_fragment
                        .generated_scroll_tree_node_id()
                        .and_then(|node_id| scroll_tree.nodes.get(node_id.index))
                        .and_then(|node| match node.info {
                            SpatialTreeNodeInfo::Scroll(ref info) => Some(info),
                            _ => None,
                        })
                        .or_else(|| {
                            let ext_id = ExternalScrollId(
                                tag.to_display_list_fragment_id(),
                                self.pipeline_id,
                            );
                            find_scroll_node_by_external_id(scroll_tree, ext_id)
                        })
                        .map(|info| {
                            let padding = scroll_tree.scroll_padding_for_node(info.external_id);
                            ScrollerInfo::from_scrollable_node(info, style.writing_mode, padding)
                        })
                        .unwrap_or_else(|| {
                            let padding_rect = box_fragment.padding_rect();
                            let overflow = box_with_style.scrollable_overflow();
                            let max_x = (overflow.size.width.to_f32_px() -
                                padding_rect.size.width.to_f32_px())
                            .max(0.0);
                            let max_y = (overflow.size.height.to_f32_px() -
                                padding_rect.size.height.to_f32_px())
                            .max(0.0);
                            ScrollerInfo {
                                offset: LayoutVector2D::zero(),
                                max_scroll: LayoutSize::new(max_x, max_y),
                                viewport_size: LayoutSize::new(
                                    padding_rect.size.width.to_f32_px(),
                                    padding_rect.size.height.to_f32_px(),
                                ),
                                writing_mode: style.writing_mode,
                                scroll_padding: SideOffsets2D::zero(),
                            }
                        });
                    self.scrollers.insert(tag.node, scroller_info);
                    next_scroller = Some(tag.node);
                    child_origin =
                        PhysicalVec::new(box_fragment.padding.left, box_fragment.padding.top);
                }
            }

            let ui = style.get_ui();
            let mut declared_scroll_timelines = Vec::new();
            for (idx, name) in ui.scroll_timeline_name_iter().enumerate() {
                if !name.value.is_none() {
                    declared_scroll_timelines
                        .push((name.value.as_atom().clone(), ui.scroll_timeline_axis_mod(idx)));
                }
            }
            let mut declared_view_timelines = Vec::new();
            for (idx, name) in ui.view_timeline_name_iter().enumerate() {
                if !name.value.is_none() {
                    declared_view_timelines.push((
                        name.value.as_atom().clone(),
                        ui.view_timeline_axis_mod(idx),
                        ui.view_timeline_inset_mod(idx),
                    ));
                }
            }

            self.elements
                .entry(key)
                .or_insert_with(|| ElementTimelineInfo {
                    parent_node,
                    nearest_scroller: current_scroller,
                    border_rect_in_scroller,
                    declared_scroll_timelines,
                    declared_view_timelines,
                    timeline_scope: ui.timeline_scope.clone(),
                });
        }

        drop(box_with_style);
        for child in &box_fragment.children {
            self.visit_fragment(
                child,
                scroll_tree,
                next_parent_node,
                next_scroller,
                child_origin,
            );
        }
    }

    fn build_hoisted_timelines(&mut self) {
        let declarations: Vec<(AnimationSetKey, Option<OpaqueNode>, Atom, NamedTimelineDef)> = self
            .elements
            .iter()
            .flat_map(|(key, info)| {
                let mut entries = Vec::new();
                for (name, axis) in &info.declared_scroll_timelines {
                    entries.push((
                        key.clone(),
                        info.parent_node,
                        name.clone(),
                        NamedTimelineDef::Scroll {
                            scroller_node: key.node,
                            axis: *axis,
                        },
                    ));
                }
                for (name, axis, inset) in &info.declared_view_timelines {
                    entries.push((
                        key.clone(),
                        info.parent_node,
                        name.clone(),
                        NamedTimelineDef::View {
                            subject_key: key.clone(),
                            axis: *axis,
                            inset: inset.clone(),
                        },
                    ));
                }
                entries
            })
            .collect();

        for (_decl_key, mut ancestor, name, def) in declarations {
            while let Some(anc_node) = ancestor {
                let anc_key = AnimationSetKey::new_for_non_pseudo(anc_node);
                let Some(anc_info) = self.elements.get(&anc_key) else {
                    break;
                };
                if scope_matches_name(&anc_info.timeline_scope, &name) {
                    let hoist_key = (anc_node, name.clone());
                    self.hoisted
                        .entry(hoist_key)
                        .and_modify(|existing| *existing = HoistedTimeline::Ambiguous)
                        .or_insert(HoistedTimeline::Single(def.clone()));
                    break;
                }
                ancestor = anc_info.parent_node;
            }
        }
    }

    fn lookup_named_timeline(
        &self,
        target_key: &AnimationSetKey,
        name: &Atom,
    ) -> Option<NamedTimelineDef> {
        // First check target itself (including pseudo-element if present).
        if let Some(info) = self.elements.get(target_key) {
            if let Some(def) = Self::local_named_timeline(target_key, info, name) {
                return Some(def);
            }
            if target_key.pseudo_element.is_none() &&
                scope_matches_name(&info.timeline_scope, name)
            {
                return match self.hoisted.get(&(target_key.node, name.clone())) {
                    Some(HoistedTimeline::Single(def)) => Some(def.clone()),
                    _ => None,
                };
            }
        }

        let mut cursor = if target_key.pseudo_element.is_some() {
            Some(target_key.node)
        } else {
            self.elements
                .get(target_key)
                .and_then(|info| info.parent_node)
        };

        while let Some(node) = cursor {
            let key = AnimationSetKey::new_for_non_pseudo(node);
            let Some(info) = self.elements.get(&key) else {
                break;
            };
            if let Some(def) = Self::local_named_timeline(&key, info, name) {
                return Some(def);
            }
            if scope_matches_name(&info.timeline_scope, name) {
                return match self.hoisted.get(&(node, name.clone())) {
                    Some(HoistedTimeline::Single(def)) => Some(def.clone()),
                    _ => None,
                };
            }
            cursor = info.parent_node;
        }
        None
    }

    fn local_named_timeline(
        key: &AnimationSetKey,
        info: &ElementTimelineInfo,
        name: &Atom,
    ) -> Option<NamedTimelineDef> {
        // Per CSS Scroll-Driven Animations §4.2, if both view-timeline and scroll-timeline
        // declare the same name on the same element, view-timeline takes precedence.
        if let Some((_, axis, inset)) = info
            .declared_view_timelines
            .iter()
            .rev()
            .find(|(n, _, _)| n == name)
        {
            return Some(NamedTimelineDef::View {
                subject_key: key.clone(),
                axis: *axis,
                inset: inset.clone(),
            });
        }
        if let Some((_, axis)) = info
            .declared_scroll_timelines
            .iter()
            .rev()
            .find(|(n, _)| n == name)
        {
            return Some(NamedTimelineDef::Scroll {
                scroller_node: key.node,
                axis: *axis,
            });
        }
        None
    }

    fn scroller_for_node(&self, scroller_node: Option<OpaqueNode>) -> ScrollerInfo {
        scroller_node
            .and_then(|node| self.scrollers.get(&node).copied())
            .unwrap_or(self.root_scroller)
    }

    fn evaluate_scroll_progress(
        &self,
        scroller: ScrollerInfo,
        axis: ScrollAxis,
        range_start: &AnimationRangeStart,
        range_end: &AnimationRangeEnd,
    ) -> Option<f64> {
        let (scroll_pos, max_scroll, _, _, _) = scroller.axis_metrics(axis);
        if max_scroll < MIN_SCROLL_RANGE_PX || !max_scroll.is_finite() {
            return None;
        }
        let range_start_pos = resolve_scroll_range_point(range_start.0.name, &range_start.0.lp, max_scroll, true)?;
        let range_end_pos = resolve_scroll_range_point(range_end.0.name, &range_end.0.lp, max_scroll, false)?;
        let span = range_end_pos - range_start_pos;
        if span <= 0.0 || !span.is_finite() {
            return None;
        }
        Some(((scroll_pos - range_start_pos) / span) as f64)
    }

    fn evaluate_view_progress(
        &self,
        subject_key: &AnimationSetKey,
        axis: ScrollAxis,
        inset: &ViewTimelineInset,
        range_start: &AnimationRangeStart,
        range_end: &AnimationRangeEnd,
    ) -> Option<f64> {
        let subject_info = self
            .elements
            .get(subject_key)
            .or_else(|| self.elements.get(&AnimationSetKey::new_for_non_pseudo(subject_key.node)))?;
        let scroller = self.scroller_for_node(subject_info.nearest_scroller);
        let (scroll_pos, max_scroll, view_size_raw, pad_start, pad_end) =
            scroller.axis_metrics(axis);
        if max_scroll < MIN_SCROLL_RANGE_PX || view_size_raw <= 0.0 || !view_size_raw.is_finite() {
            return None;
        }

        let is_vertical = axis_is_vertical(axis, scroller.writing_mode);
        let (subject_start, subject_end) = if is_vertical {
            let y = subject_info.border_rect_in_scroller.origin.y.to_f32_px();
            let h = subject_info.border_rect_in_scroller.size.height.to_f32_px();
            (y, y + h)
        } else {
            let x = subject_info.border_rect_in_scroller.origin.x.to_f32_px();
            let w = subject_info.border_rect_in_scroller.size.width.to_f32_px();
            (x, x + w)
        };

        let view_size_au = Au::from_f32_px(view_size_raw);
        let inset_start = match inset.start {
            GenericLengthPercentageOrAuto::Auto => pad_start,
            GenericLengthPercentageOrAuto::LengthPercentage(ref lp) => {
                lp.to_used_value(view_size_au).to_f32_px()
            },
        };
        let inset_end = match inset.end {
            GenericLengthPercentageOrAuto::Auto => pad_end,
            GenericLengthPercentageOrAuto::LengthPercentage(ref lp) => {
                lp.to_used_value(view_size_au).to_f32_px()
            },
        };

        // Per CSS Scroll-Driven Animations §3.3 (View Progress Visibility Range):
        // At scroll offset `S`, the visibility range is `[S + inset_start, S + view_size - inset_end]`.
        let cover_start = subject_start - view_size_raw + inset_end;
        let cover_end = subject_end - inset_start;
        let s1 = subject_end - view_size_raw + inset_end;
        let s2 = subject_start - inset_start;
        let contain_start = s1.min(s2);
        let contain_end = s1.max(s2);

        let ranges = ViewRangeBounds {
            cover: (cover_start, cover_end),
            contain: (contain_start, contain_end),
            entry: (cover_start, contain_start),
            exit: (contain_end, cover_end),
            entry_crossing: (cover_start, s1),
            exit_crossing: (s2, cover_end),
            scroll: (0.0, max_scroll),
        };

        let range_start_pos =
            resolve_view_range_point(range_start.0.name, &range_start.0.lp, &ranges, true);
        let range_end_pos =
            resolve_view_range_point(range_end.0.name, &range_end.0.lp, &ranges, false);
        let span = range_end_pos - range_start_pos;
        if span <= 0.0 || !span.is_finite() {
            return None;
        }
        Some(((scroll_pos - range_start_pos) / span) as f64)
    }

    fn evaluate_animation(
        &self,
        target_key: &AnimationSetKey,
        spec: &ScrollDrivenAnimationData,
    ) -> Option<f64> {
        match &spec.timeline {
            GenericAnimationTimeline::Auto => None,
            GenericAnimationTimeline::Scroll(scroll_fn) => {
                let scroller = match scroll_fn.scroller {
                    Scroller::Root => self.root_scroller,
                    Scroller::SelfElement => *self.scrollers.get(&target_key.node)?,
                    Scroller::Nearest => {
                        let nearest = self
                            .elements
                            .get(target_key)
                            .or_else(|| {
                                self.elements
                                    .get(&AnimationSetKey::new_for_non_pseudo(target_key.node))
                            })
                            .and_then(|info| info.nearest_scroller);
                        self.scroller_for_node(nearest)
                    },
                };
                self.evaluate_scroll_progress(
                    scroller,
                    scroll_fn.axis,
                    &spec.range_start,
                    &spec.range_end,
                )
            },
            GenericAnimationTimeline::View(view_fn) => self.evaluate_view_progress(
                target_key,
                view_fn.axis,
                &view_fn.inset,
                &spec.range_start,
                &spec.range_end,
            ),
            GenericAnimationTimeline::Timeline(timeline_name) => {
                if timeline_name.value.is_none() {
                    return None;
                }
                let def = self.lookup_named_timeline(target_key, timeline_name.value.as_atom())?;
                match def {
                    NamedTimelineDef::Scroll {
                        scroller_node,
                        axis,
                    } => {
                        let scroller = *self.scrollers.get(&scroller_node)?;
                        self.evaluate_scroll_progress(
                            scroller,
                            axis,
                            &spec.range_start,
                            &spec.range_end,
                        )
                    },
                    NamedTimelineDef::View {
                        subject_key,
                        axis,
                        inset,
                    } => self.evaluate_view_progress(
                        &subject_key,
                        axis,
                        &inset,
                        &spec.range_start,
                        &spec.range_end,
                    ),
                }
            },
        }
    }
}

struct ViewRangeBounds {
    cover: (f32, f32),
    contain: (f32, f32),
    entry: (f32, f32),
    exit: (f32, f32),
    entry_crossing: (f32, f32),
    exit_crossing: (f32, f32),
    scroll: (f32, f32),
}

fn resolve_scroll_range_point(
    name: TimelineRangeName,
    lp: &LengthPercentage,
    max_scroll: f32,
    is_start: bool,
) -> Option<f32> {
    match name {
        TimelineRangeName::Normal => Some(if is_start { 0.0 } else { max_scroll }),
        TimelineRangeName::None | TimelineRangeName::Scroll => {
            Some(lp.to_used_value(Au::from_f32_px(max_scroll)).to_f32_px())
        },
        // View-only named ranges are invalid on scroll timelines.
        TimelineRangeName::Cover |
        TimelineRangeName::Contain |
        TimelineRangeName::Entry |
        TimelineRangeName::Exit |
        TimelineRangeName::EntryCrossing |
        TimelineRangeName::ExitCrossing => None,
    }
}

fn resolve_view_range_point(
    name: TimelineRangeName,
    lp: &LengthPercentage,
    ranges: &ViewRangeBounds,
    is_start: bool,
) -> f32 {
    let (start, end) = match name {
        TimelineRangeName::Normal => {
            return if is_start {
                ranges.cover.0
            } else {
                ranges.cover.1
            };
        },
        TimelineRangeName::None | TimelineRangeName::Cover => ranges.cover,
        TimelineRangeName::Contain => ranges.contain,
        TimelineRangeName::Entry => ranges.entry,
        TimelineRangeName::Exit => ranges.exit,
        TimelineRangeName::EntryCrossing => ranges.entry_crossing,
        TimelineRangeName::ExitCrossing => ranges.exit_crossing,
        TimelineRangeName::Scroll => ranges.scroll,
    };
    let span = end - start;
    start + lp.to_used_value(Au::from_f32_px(span)).to_f32_px()
}

/// Evaluate all active scroll-driven CSS animations against the current fragment and scroll trees.
pub(crate) fn compute_scroll_driven_updates(
    fragment_tree: &FragmentTree,
    scroll_tree: &ScrollTree,
    pipeline_id: PipelineId,
    animations: &DocumentAnimationSet,
) -> Vec<(AnimationSetKey, usize, Option<f64>)> {
    let specs = animations.scroll_driven_animation_specs();
    if specs.is_empty() {
        return Vec::new();
    }
    let scene = TimelineScene::build(fragment_tree, scroll_tree, pipeline_id);
    specs
        .into_iter()
        .map(|(key, idx, spec)| {
            let progress = scene.evaluate_animation(&key, &spec);
            (key, idx, progress)
        })
        .collect()
}
