/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Basic CSS Multi-column Layout (<https://drafts.csswg.org/css-multicol-1/>).

use std::sync::Arc;

use app_units::Au;
use malloc_size_of_derive::MallocSizeOf;
use servo_arc::Arc as ServoArc;
use style::Zero;
use style::properties::ComputedValues;
use style::properties::longhands::column_fill::computed_value::T as ColumnFill;
use style::properties::longhands::column_span::computed_value::T as ColumnSpan;
use style::selector_parser::PseudoElement;
use style::values::computed::{BreakBetween, BreakWithin, Length};
use style::values::generics::column::GenericColumnCount as ColumnCount;
use style::values::generics::length::{
    GenericLengthPercentageOrAuto as LengthPercentageOrAuto,
    GenericLengthPercentageOrNormal as LengthPercentageOrNormal,
};

use crate::cell::ArcRefCell;
use crate::context::LayoutContext;
use crate::flow::float::SequentialLayoutState;
use crate::flow::{
    BlockContainer, BlockFormattingContext, BlockLevelBox, CollapsibleWithParentStartMargin,
    layout_block_level_children,
};
use crate::formatting_contexts::Baselines;
use crate::fragment_tree::{
    BaseFragmentInfo, BoxFragment, CollapsedBlockMargins, Fragment, FragmentFlags,
    PositioningFragment, SpecificLayoutInfo,
};
use crate::geom::{
    LogicalRect, LogicalSides1D, LogicalVec2, PhysicalRect, PhysicalSides, ToLogical,
    ToLogicalWithContainingBlock,
};
use crate::layout_box_base::{IndependentFormattingContextLayoutResult, LayoutBoxBase};
use crate::positioned::{PositioningContext, PositioningContextLength};
use crate::sizing::{ContentSizes, LazySize, SizeConstraint};
use crate::style_ext::ComputedValuesExt;
use crate::{ContainingBlock, ContainingBlockSize};

/// Physical geometry of a single column rule line in content-box coordinates of
/// the multi-column container.
#[derive(Clone, Debug, MallocSizeOf)]
pub(crate) struct MulticolRuleLine {
    pub rect: PhysicalRect<Au>,
    pub is_horizontal_writing_mode: bool,
}

/// Extra layout information attached to a multi-column [`BoxFragment`] so the
/// display list builder can paint `column-rule` lines between adjacent columns.
#[derive(Clone, Debug, MallocSizeOf)]
pub(crate) struct SpecificMulticolInfo {
    pub rules: Vec<MulticolRuleLine>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ColumnGeometry {
    pub used_count: usize,
    pub used_width: Au,
    pub used_width_px: f64,
    pub gap_px: f64,
    pub stride_px: f64,
}

impl ColumnGeometry {
    #[inline]
    fn column_inline_offset(&self, col_idx: usize) -> Au {
        let px = (col_idx as f64 * self.stride_px).clamp(0.0, (i32::MAX / 120) as f64);
        Au::from_f32_px(px as f32)
    }

    #[inline]
    fn rule_inline_start(&self, gap_idx: usize, rule_width: Au) -> Au {
        let gap_start_px = (gap_idx as f64) * self.stride_px + self.used_width_px;
        let center_px = gap_start_px + (self.gap_px - rule_width.to_f32_px() as f64) * 0.5;
        Au::from_f32_px(center_px.clamp(-(i32::MAX / 120) as f64, (i32::MAX / 120) as f64) as f32)
    }
}

/// Resolve `column-gap`, `used_count` (`N`), and `used_width` (`W`) per CSS Multicol §3.4.
pub(crate) fn resolve_column_geometry(
    style: &ComputedValues,
    available_inline: Au,
) -> ColumnGeometry {
    let available = available_inline.max(Au::zero());
    let available_px = available.to_f32_px() as f64;
    let column_style = style.get_column();

    let gap_px = match style.get_column_gap() {
        LengthPercentageOrNormal::Normal => {
            (style.get_font().font_size.computed_size().px() as f64).max(0.0)
        },
        LengthPercentageOrNormal::LengthPercentage(lp) => {
            (lp.0.resolve(Length::new(available_px as f32)).px() as f64).max(0.0)
        },
    };

    let col_width_px = match column_style.column_width {
        LengthPercentageOrAuto::Auto => None,
        LengthPercentageOrAuto::LengthPercentage(len) => Some((len.px() as f64).max(0.0)),
    };
    let col_count = match column_style.column_count {
        ColumnCount::Auto => None,
        ColumnCount::Integer(n) => Some((n.0).max(1) as usize),
    };

    if available <= Au::zero() {
        return ColumnGeometry {
            used_count: col_count.unwrap_or(1),
            used_width: Au::zero(),
            used_width_px: 0.0,
            gap_px,
            stride_px: gap_px,
        };
    }

    let (used_count, used_width_px) = match (col_width_px, col_count) {
        (None, None) => (1, available_px),
        (Some(w), None) => {
            let denom = w + gap_px;
            let n = if denom <= 0.0 {
                1
            } else {
                (((available_px + gap_px) / denom).floor() as i64).max(1) as usize
            };
            let used_w = ((available_px + gap_px) / n as f64 - gap_px).max(0.0);
            (n, used_w)
        },
        (None, Some(n)) => {
            let n = n.max(1);
            let used_w = ((available_px - (n - 1) as f64 * gap_px) / n as f64).max(0.0);
            (n, used_w)
        },
        (Some(w), Some(n)) => {
            let n = n.max(1);
            let denom = w + gap_px;
            let by_width = if denom <= 0.0 {
                n
            } else {
                (((available_px + gap_px) / denom).floor() as i64).max(1) as usize
            };
            let used_n = n.min(by_width).max(1);
            let used_w = ((available_px + gap_px) / used_n as f64 - gap_px).max(0.0);
            (used_n, used_w)
        },
    };

    let stride_px = used_width_px + gap_px;
    let clamped_w_px = used_width_px.clamp(0.0, (i32::MAX / 120) as f64);

    ColumnGeometry {
        used_count,
        used_width: Au::from_f32_px(clamped_w_px as f32),
        used_width_px,
        gap_px,
        stride_px,
    }
}

/// Intrinsic inline content sizes for a multi-column container.
pub(crate) fn multicol_inline_content_sizes(
    style: &ComputedValues,
    inner: ContentSizes,
) -> ContentSizes {
    let column_style = style.get_column();
    let gap = match style.get_column_gap() {
        LengthPercentageOrNormal::Normal => {
            Au::from_f32_px(style.get_font().font_size.computed_size().px()).max(Au::zero())
        },
        LengthPercentageOrNormal::LengthPercentage(lp) => {
            lp.maybe_to_used_value(None).unwrap_or_default().max(Au::zero())
        },
    };
    let col_width = match column_style.column_width {
        LengthPercentageOrAuto::Auto => None,
        LengthPercentageOrAuto::LengthPercentage(len) => {
            Some(Au::from_f32_px(len.px()).max(Au::zero()))
        },
    };
    let col_count = match column_style.column_count {
        ColumnCount::Auto => None,
        ColumnCount::Integer(n) => Some((n.0).max(1) as i32),
    };

    match (col_width, col_count) {
        (Some(w), Some(n)) => {
            let preferred =
                Au(w.0.saturating_mul(n).saturating_add(gap.0.saturating_mul(n - 1)));
            ContentSizes {
                min_content: inner.min_content.min(w),
                max_content: preferred.max(inner.min_content),
            }
        },
        (Some(w), None) => ContentSizes {
            min_content: inner.min_content.min(w),
            max_content: inner.max_content.max(w),
        },
        (None, Some(n)) => ContentSizes {
            min_content: inner.min_content,
            max_content: Au(inner
                .max_content
                .0
                .saturating_mul(n)
                .saturating_add(gap.0.saturating_mul(n - 1))),
        },
        (None, None) => inner,
    }
}

#[derive(Clone)]
struct BreakUnit {
    fragment: Fragment,
    /// Block-start coordinate of this unit's border box (or fragment rect) in the
    /// unfragmented single-column strip.
    orig_block_start: Au,
    /// Offset from border-box block-start to content-box block-start (for baseline export).
    content_inset_block_start: Au,
    /// Block size of this unit's border box (or line box).
    border_block_size: Au,
    /// Block margins of this unit (used for inter-item spacing within a column).
    margin_start: Au,
    margin_end: Au,
    /// Whether this unit must not be split (`break-inside: avoid | avoid-column`).
    avoid_break: bool,
    /// Whether a forced column break occurs before/after this unit.
    break_before_column: bool,
    break_after_column: bool,
    /// Whether a break should be avoided before/after this unit.
    avoid_break_before: bool,
    avoid_break_after: bool,
    /// Whether this unit is an out-of-flow placeholder (zero height, kept in order).
    is_placeholder: bool,
    /// Whether this unit is a `Fragment::Float`.
    is_float: bool,
}

impl BreakUnit {
    fn is_sliceable_solid_box(&self) -> bool {
        if self.is_placeholder || self.is_float || self.avoid_break {
            return false;
        }
        let Fragment::Box(ref box_frag) = self.fragment else {
            return false;
        };
        if !box_frag.children.is_empty() ||
            box_frag.padding != PhysicalSides::zero() ||
            box_frag.border != PhysicalSides::zero() ||
            box_frag.base.flags.contains(FragmentFlags::IS_REPLACED)
        {
            return false;
        }
        box_frag
            .style()
            .get_outline()
            .outline_style
            .none_or_hidden()
    }
}

fn is_spanner(block_level_box: &BlockLevelBox) -> bool {
    match block_level_box {
        BlockLevelBox::Independent(ifc) => {
            ifc.style().get_column().column_span == ColumnSpan::All
        },
        BlockLevelBox::SameFormattingContextBlock(block) => {
            block.base.style.get_column().column_span == ColumnSpan::All
        },
        _ => false,
    }
}

fn contains_nested_spanner(block_level_box: &BlockLevelBox) -> bool {
    if is_spanner(block_level_box) {
        return true;
    }
    let BlockLevelBox::SameFormattingContextBlock(block) = block_level_box else {
        return false;
    };
    if block
        .base
        .style
        .establishes_containing_block_for_all_descendants(block.base.base_fragment_info.flags)
    {
        return false;
    }
    match &block.contents {
        BlockContainer::BlockLevelBoxes(children) => {
            children.iter().any(|c| contains_nested_spanner(&c.borrow()))
        },
        BlockContainer::InlineFormattingContext(_) => false,
    }
}

enum MulticolSegment {
    Columns(Vec<ArcRefCell<BlockLevelBox>>),
    Spanners {
        boxes: Vec<ArcRefCell<BlockLevelBox>>,
        ancestor_styles: Vec<ServoArc<ComputedValues>>,
    },
}

fn ancestor_styles_match(a: &[ServoArc<ComputedValues>], b: &[ServoArc<ComputedValues>]) -> bool {
    a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| ServoArc::ptr_eq(x, y))
}

fn collect_multicol_segments(
    boxes: &[ArcRefCell<BlockLevelBox>],
    ancestor_styles: &[ServoArc<ComputedValues>],
    out: &mut Vec<MulticolSegment>,
) {
    for child in boxes {
        let child_ref = child.borrow();
        if is_spanner(&child_ref) {
            drop(child_ref);
            match out.last_mut() {
                Some(MulticolSegment::Spanners {
                    boxes: spanner_boxes,
                    ancestor_styles: prev_ancestors,
                }) if ancestor_styles_match(prev_ancestors, ancestor_styles) => {
                    spanner_boxes.push(child.clone());
                },
                _ => out.push(MulticolSegment::Spanners {
                    boxes: vec![child.clone()],
                    ancestor_styles: ancestor_styles.to_vec(),
                }),
            }
            continue;
        }
        if let BlockLevelBox::SameFormattingContextBlock(ref block) = *child_ref &&
            !block
                .base
                .style
                .establishes_containing_block_for_all_descendants(
                    block.base.base_fragment_info.flags,
                ) &&
            let BlockContainer::BlockLevelBoxes(ref inner_boxes) = block.contents &&
            inner_boxes.iter().any(|c| contains_nested_spanner(&c.borrow()))
        {
            let mut next_ancestors = ancestor_styles.to_vec();
            let style = &block.base.style;
            if style.get_effects().opacity != 1.0 {
                next_ancestors.push(style.clone());
            }
            let inner_cloned: Vec<ArcRefCell<BlockLevelBox>> = inner_boxes.clone();
            drop(child_ref);
            collect_multicol_segments(&inner_cloned, &next_ancestors, out);
            continue;
        }
        drop(child_ref);
        match out.last_mut() {
            Some(MulticolSegment::Columns(cols)) => cols.push(child.clone()),
            _ => out.push(MulticolSegment::Columns(vec![child.clone()])),
        }
    }
}

fn break_within_avoids_column(style: &ComputedValues) -> bool {
    matches!(
        style.get_box().break_inside,
        BreakWithin::Avoid | BreakWithin::AvoidColumn
    )
}

fn break_between_forces_column(v: BreakBetween) -> bool {
    matches!(v, BreakBetween::Column)
}

fn break_between_avoids_column(v: BreakBetween) -> bool {
    matches!(v, BreakBetween::Avoid | BreakBetween::AvoidColumn)
}

/// Only unwrap anonymous wrapper blocks generated by Servo (e.g., anonymous block
/// boxes wrapping inline runs next to block children). Real DOM element `BoxFragment`s
/// are always preserved so outlines, margins, backgrounds, positioning, overflow clips,
/// list markers, and repaint-only restyles remain intact.
fn is_anonymous_unwrap_candidate(box_frag: &BoxFragment) -> bool {
    let style = box_frag.style();
    matches!(style.pseudo(), Some(PseudoElement::ServoAnonymousBox)) &&
        !break_within_avoids_column(&style) &&
        !box_frag.children.is_empty()
}

fn collect_break_units(
    fragments: Vec<Fragment>,
    containing_block: &ContainingBlock,
    parent_offset: Au,
    out: &mut Vec<BreakUnit>,
) {
    let writing_mode = containing_block.style.writing_mode;
    for fragment in fragments {
        match &fragment {
            Fragment::AbsoluteOrFixedPositionedPlaceholder(_) => {
                out.push(BreakUnit {
                    fragment,
                    orig_block_start: parent_offset,
                    content_inset_block_start: Au::zero(),
                    border_block_size: Au::zero(),
                    margin_start: Au::zero(),
                    margin_end: Au::zero(),
                    avoid_break: false,
                    break_before_column: false,
                    break_after_column: false,
                    avoid_break_before: false,
                    avoid_break_after: false,
                    is_placeholder: true,
                    is_float: false,
                });
            },
            Fragment::Box(box_frag) => {
                let border_rect = box_frag.border_rect().to_logical(containing_block);
                let content_origin_block = box_frag
                    .content_rect()
                    .origin
                    .to_logical(containing_block)
                    .block;
                let margin = box_frag.margin.to_logical(writing_mode);
                let abs_block_start = parent_offset + border_rect.start_corner.block;

                if is_anonymous_unwrap_candidate(box_frag) {
                    let children = box_frag.children.clone();
                    collect_break_units(
                        children,
                        containing_block,
                        parent_offset + content_origin_block,
                        out,
                    );
                    continue;
                }

                let (avoid_break, break_before, break_after) = {
                    let style = box_frag.style();
                    let box_style = style.get_box();
                    (
                        break_within_avoids_column(&style) ||
                            box_frag.base.flags.contains(FragmentFlags::IS_REPLACED),
                        box_style.break_before,
                        box_style.break_after,
                    )
                };
                out.push(BreakUnit {
                    fragment,
                    orig_block_start: abs_block_start,
                    content_inset_block_start: content_origin_block - border_rect.start_corner.block,
                    border_block_size: border_rect.size.block.max(Au::zero()),
                    margin_start: margin.block_start,
                    margin_end: margin.block_end,
                    avoid_break,
                    break_before_column: break_between_forces_column(break_before),
                    break_after_column: break_between_forces_column(break_after),
                    avoid_break_before: break_between_avoids_column(break_before),
                    avoid_break_after: break_between_avoids_column(break_after),
                    is_placeholder: false,
                    is_float: false,
                });
            },
            Fragment::Positioning(pos_frag) => {
                let rect = pos_frag.base.rect().to_logical(containing_block);
                out.push(BreakUnit {
                    fragment,
                    orig_block_start: parent_offset + rect.start_corner.block,
                    content_inset_block_start: Au::zero(),
                    border_block_size: rect.size.block.max(Au::zero()),
                    margin_start: Au::zero(),
                    margin_end: Au::zero(),
                    avoid_break: true,
                    break_before_column: false,
                    break_after_column: false,
                    avoid_break_before: false,
                    avoid_break_after: false,
                    is_placeholder: false,
                    is_float: false,
                });
            },
            Fragment::Float(box_frag) => {
                let border_rect = box_frag.border_rect().to_logical(containing_block);
                let margin = box_frag.margin.to_logical(writing_mode);
                out.push(BreakUnit {
                    fragment,
                    orig_block_start: parent_offset + border_rect.start_corner.block,
                    content_inset_block_start: Au::zero(),
                    border_block_size: border_rect.size.block.max(Au::zero()),
                    margin_start: margin.block_start,
                    margin_end: margin.block_end,
                    avoid_break: true,
                    break_before_column: false,
                    break_after_column: false,
                    avoid_break_before: false,
                    avoid_break_after: false,
                    is_placeholder: false,
                    is_float: true,
                });
            },
            _ => {
                let rect = fragment
                    .base()
                    .map(|b| b.rect().to_logical(containing_block))
                    .unwrap_or_else(LogicalRect::zero);
                out.push(BreakUnit {
                    fragment,
                    orig_block_start: parent_offset + rect.start_corner.block,
                    content_inset_block_start: Au::zero(),
                    border_block_size: rect.size.block.max(Au::zero()),
                    margin_start: Au::zero(),
                    margin_end: Au::zero(),
                    avoid_break: true,
                    break_before_column: false,
                    break_after_column: false,
                    avoid_break_before: false,
                    avoid_break_after: false,
                    is_placeholder: false,
                    is_float: false,
                });
            },
        }
    }
}

/// If a childless solid `BoxFragment` without `break-inside: avoid` is taller than
/// `slice_height`, split it into column-sized box slices so tall single-div WPT
/// reftests paginate cleanly across columns.
fn maybe_slice_tall_units(
    units: Vec<BreakUnit>,
    slice_height: Au,
    containing_block: &ContainingBlock,
) -> Vec<BreakUnit> {
    if slice_height <= Au::zero() {
        return units;
    }
    let writing_mode = containing_block.style.writing_mode;
    let mut expanded = Vec::with_capacity(units.len());
    for unit in units {
        if !unit.is_sliceable_solid_box() || unit.border_block_size <= slice_height {
            expanded.push(unit);
            continue;
        }
        let Fragment::Box(ref box_frag) = unit.fragment else {
            expanded.push(unit);
            continue;
        };

        let style = box_frag.style().clone();
        let orig_logical = box_frag.content_rect().to_logical(containing_block);
        let mut remaining = unit.border_block_size;
        let mut first = true;
        while remaining > Au::zero() {
            let chunk = remaining.min(slice_height);
            let is_last = remaining <= slice_height;
            let slice_rect = LogicalRect {
                start_corner: LogicalVec2 {
                    inline: orig_logical.start_corner.inline,
                    block: Au::zero(),
                },
                size: LogicalVec2 {
                    inline: orig_logical.size.inline,
                    block: chunk,
                },
            }
            .as_physical(Some(containing_block));

            let mut slice_margin = box_frag.margin.to_logical(writing_mode);
            if !first {
                slice_margin.block_start = Au::zero();
            }
            if !is_last {
                slice_margin.block_end = Au::zero();
            }
            let base_info = BaseFragmentInfo {
                tag: box_frag.base.tag,
                flags: box_frag.base.flags,
            };
            let slice_box = BoxFragment::new(
                base_info,
                style.clone(),
                Vec::new(),
                slice_rect,
                PhysicalSides::zero(),
                PhysicalSides::zero(),
                slice_margin.to_physical(writing_mode),
                None,
            );
            expanded.push(BreakUnit {
                fragment: Fragment::Box(Arc::new(slice_box)),
                orig_block_start: Au::zero(),
                content_inset_block_start: Au::zero(),
                border_block_size: chunk,
                margin_start: if first { unit.margin_start } else { Au::zero() },
                margin_end: if is_last { unit.margin_end } else { Au::zero() },
                avoid_break: false,
                break_before_column: if first {
                    unit.break_before_column
                } else {
                    false
                },
                break_after_column: if is_last {
                    unit.break_after_column
                } else {
                    false
                },
                avoid_break_before: if first {
                    unit.avoid_break_before
                } else {
                    false
                },
                avoid_break_after: if is_last {
                    unit.avoid_break_after
                } else {
                    false
                },
                is_placeholder: false,
                is_float: false,
            });
            remaining -= chunk;
            first = false;
        }
    }
    expanded
}

fn collapsed_gap(prev_end: Au, next_start: Au) -> Au {
    if prev_end >= Au::zero() && next_start >= Au::zero() {
        prev_end.max(next_start)
    } else if prev_end < Au::zero() && next_start < Au::zero() {
        prev_end.min(next_start)
    } else {
        prev_end + next_start
    }
}

/// Partition indices of non-placeholder, non-attached-float units into atomic
/// break groups honoring `break-after: avoid | avoid-column` and
/// `break-before: avoid | avoid-column`.
fn compute_group_height(units: &[BreakUnit], start_idx: usize) -> (usize, Au) {
    let mut end_idx = start_idx;
    let mut group_h = units[start_idx].border_block_size;
    let mut prev_end = units[start_idx].margin_end;
    let mut prev_avoid_after = units[start_idx].avoid_break_after;
    let mut prev_forced_after = units[start_idx].break_after_column;

    let mut j = start_idx + 1;
    while j < units.len() {
        let u = &units[j];
        if u.is_placeholder || u.is_float {
            j += 1;
            continue;
        }
        if prev_forced_after || u.break_before_column {
            break;
        }
        if prev_avoid_after || u.avoid_break_before {
            let gap = collapsed_gap(prev_end, u.margin_start);
            group_h = (group_h + gap + u.border_block_size).max(Au::zero());
            prev_end = u.margin_end;
            prev_avoid_after = u.avoid_break_after;
            prev_forced_after = u.break_after_column;
            end_idx = j;
            j += 1;
        } else {
            break;
        }
    }
    (end_idx, group_h)
}

/// Simulate greedy column packing for a candidate column height `limit`, returning
/// `(columns_used, max_column_height)`.
fn pack_columns_measure(units: &[BreakUnit], limit: Au) -> (usize, Au) {
    let mut col_idx: usize = 0;
    let mut col_y = Au::zero();
    let mut col_has_item = false;
    let mut prev_margin_end = Au::zero();
    let mut prev_forced_after = false;
    let mut max_col_h = Au::zero();
    let mut any_real = false;

    let mut i = 0;
    while i < units.len() {
        let unit = &units[i];
        if unit.is_placeholder || unit.is_float {
            i += 1;
            continue;
        }
        any_real = true;
        let (group_end, group_h) = compute_group_height(units, i);
        let force_break = col_has_item && (prev_forced_after || unit.break_before_column);
        let gap = if col_has_item && !force_break {
            collapsed_gap(prev_margin_end, unit.margin_start)
        } else {
            Au::zero()
        };
        let next_y = col_y + gap + group_h;
        if force_break || (col_has_item && next_y > limit) {
            max_col_h = max_col_h.max(col_y);
            col_idx += 1;
            col_y = group_h;
            prev_margin_end = units[group_end].margin_end;
            prev_forced_after = units[group_end].break_after_column;
            col_has_item = true;
        } else {
            col_y = next_y.max(Au::zero());
            prev_margin_end = units[group_end].margin_end;
            prev_forced_after = units[group_end].break_after_column;
            col_has_item = true;
        }
        i = group_end + 1;
    }

    if !any_real {
        return (0, Au::zero());
    }
    max_col_h = max_col_h.max(col_y);
    (col_idx + 1, max_col_h)
}

/// Compute the balanced column height so all `units` fit within `used_count` columns.
fn compute_balanced_height(units: &[BreakUnit], used_count: usize, allow_slice: bool) -> Au {
    let mut max_unsliceable = Au::zero();
    let mut total = Au::zero();
    let mut prev_end = Au::zero();
    let mut first = true;

    let mut i = 0;
    while i < units.len() {
        let u = &units[i];
        if u.is_placeholder || u.is_float {
            i += 1;
            continue;
        }
        let (group_end, group_h) = compute_group_height(units, i);
        let group_is_single_sliceable =
            allow_slice && group_end == i && u.is_sliceable_solid_box();
        if !group_is_single_sliceable {
            max_unsliceable = max_unsliceable.max(group_h);
        }
        let gap = if first {
            Au::zero()
        } else {
            collapsed_gap(prev_end, u.margin_start)
        };
        total += gap + group_h;
        prev_end = units[group_end].margin_end;
        first = false;
        i = group_end + 1;
    }

    if total <= Au::zero() || used_count <= 1 {
        return total.max(Au::zero());
    }

    let avg = Au(((total.0 as i64 + used_count as i64 - 1) / used_count as i64) as i32);
    let mut lo = max_unsliceable.max(avg);
    let mut hi = total.max(lo);

    // Binary search for the smallest column height that fits into `<= used_count` columns.
    while lo < hi {
        let mid = Au(((lo.0 as i64 + hi.0 as i64) / 2) as i32);
        let (cols, _) = pack_columns_measure(units, mid);
        if cols <= used_count {
            hi = mid;
        } else {
            lo = Au(mid.0.saturating_add(1));
        }
    }
    lo
}

struct RowLayoutOutput {
    height: Au,
    baselines: Baselines,
}

#[expect(clippy::too_many_arguments)]
fn layout_multicol_row(
    units: Vec<BreakUnit>,
    geometry: ColumnGeometry,
    column_height_limit: Option<Au>,
    column_fill: ColumnFill,
    row_block_start: Au,
    containing_block: &ContainingBlock,
    container_style: &ServoArc<ComputedValues>,
    out_fragments: &mut Vec<Fragment>,
    out_rules: &mut Vec<MulticolRuleLine>,
) -> RowLayoutOutput {
    if units.is_empty() {
        return RowLayoutOutput {
            height: Au::zero(),
            baselines: Baselines::default(),
        };
    }

    let writing_mode = containing_block.style.writing_mode;

    let target_limit = match (column_height_limit, column_fill) {
        (Some(definite_h), ColumnFill::Auto) => definite_h.max(Au::zero()),
        (Some(definite_h), ColumnFill::Balance) => {
            let balanced = compute_balanced_height(&units, geometry.used_count, true);
            balanced.min(definite_h.max(Au::zero()))
        },
        (None, _) => compute_balanced_height(&units, geometry.used_count, true),
    };

    let units = maybe_slice_tall_units(units, target_limit, containing_block);

    // Recompute target height if slicing produced new units under balance mode.
    let effective_limit = match (column_height_limit, column_fill) {
        (Some(definite_h), ColumnFill::Auto) => definite_h.max(Au::zero()),
        (Some(definite_h), ColumnFill::Balance) => {
            compute_balanced_height(&units, geometry.used_count, false)
                .min(definite_h.max(Au::zero()))
        },
        (None, _) => compute_balanced_height(&units, geometry.used_count, false),
    };

    let mut col_idx: usize = 0;
    let mut col_y = Au::zero();
    let mut col_has_item = false;
    let mut prev_margin_end = Au::zero();
    let mut prev_forced_after = false;
    let mut max_col_h = Au::zero();
    let mut any_real = false;

    // Track last anchor in-flow unit so associated `Fragment::Float` fragments stay in the
    // same column at their relative block offset instead of spilling into an extra column.
    let mut last_anchor: Option<(usize, Au, Au, Au)> = None; // (col_idx, orig_start, orig_end, placed_y)

    // Baseline tracking: first baseline from column 0, last baseline = max across all columns.
    let mut row_first_baseline: Option<Au> = None;
    let mut row_last_baseline: Option<Au> = None;

    let mut i = 0;
    while i < units.len() {
        let unit = &units[i];
        if unit.is_placeholder {
            out_fragments.push(unit.fragment.clone());
            i += 1;
            continue;
        }
        if unit.is_float {
            let (float_col, float_placed_y) = if let Some((a_col, a_orig_start, a_orig_end, a_placed_y)) =
                last_anchor
                && unit.orig_block_start >= a_orig_start
                && unit.orig_block_start <= a_orig_end
            {
                (a_col, (a_placed_y + (unit.orig_block_start - a_orig_start)).max(Au::zero()))
            } else {
                let start_y = col_y.max(Au::zero());
                if start_y + unit.border_block_size > effective_limit && col_has_item {
                    max_col_h = max_col_h.max(col_y);
                    col_idx += 1;
                    col_y = Au::zero();
                    col_has_item = false;
                    prev_margin_end = Au::zero();
                    (col_idx, Au::zero())
                } else {
                    (col_idx, start_y)
                }
            };
            any_real = true;
            if float_col == col_idx {
                col_y = col_y.max(float_placed_y + unit.border_block_size);
                col_has_item = true;
            } else {
                max_col_h = max_col_h.max(float_placed_y + unit.border_block_size);
            }
            let col_inline = geometry.column_inline_offset(float_col);
            let wrapper_rect = LogicalRect {
                start_corner: LogicalVec2 {
                    inline: col_inline,
                    block: row_block_start + float_placed_y - unit.orig_block_start,
                },
                size: LogicalVec2 {
                    inline: geometry.used_width,
                    block: unit.border_block_size,
                },
            }
            .as_physical(Some(containing_block));
            out_fragments.push(Fragment::Positioning(PositioningFragment::new_anonymous(
                container_style.clone(),
                wrapper_rect,
                vec![unit.fragment.clone()],
                false,
            )));
            i += 1;
            continue;
        }

        any_real = true;
        let (group_end, group_h) = compute_group_height(&units, i);
        let force_break = col_has_item && (prev_forced_after || unit.break_before_column);
        let gap = if col_has_item && !force_break {
            collapsed_gap(prev_margin_end, unit.margin_start)
        } else {
            Au::zero()
        };
        let next_y = col_y + gap + group_h;
        if force_break || (col_has_item && next_y > effective_limit) {
            max_col_h = max_col_h.max(col_y);
            col_idx += 1;
            col_y = Au::zero();
            col_has_item = false;
            prev_margin_end = Au::zero();
        }

        // Place every unit in the atomic break group `[i..=group_end]` sequentially in `col_idx`.
        for u in &units[i..=group_end] {
            if u.is_placeholder {
                out_fragments.push(u.fragment.clone());
                continue;
            }
            let u_gap = if col_has_item {
                collapsed_gap(prev_margin_end, u.margin_start)
            } else {
                Au::zero()
            };
            let placed_block_in_col = (col_y + u_gap).max(Au::zero());
            col_y = placed_block_in_col + u.border_block_size;
            prev_margin_end = u.margin_end;
            col_has_item = true;
            last_anchor = Some((
                col_idx,
                u.orig_block_start,
                u.orig_block_start + u.border_block_size,
                placed_block_in_col,
            ));

            if let Fragment::Box(box_frag) = &u.fragment {
                let b = box_frag.baselines(writing_mode);
                let content_offset =
                    row_block_start + placed_block_in_col + u.content_inset_block_start;
                if col_idx == 0 &&
                    row_first_baseline.is_none() &&
                    let Some(first) = b.first
                {
                    row_first_baseline = Some(first + content_offset);
                }
                if let Some(last) = b.last {
                    let candidate = last + content_offset;
                    row_last_baseline = Some(
                        row_last_baseline
                            .map_or(candidate, |cur| cur.max(candidate)),
                    );
                }
            }

            let col_inline = geometry.column_inline_offset(col_idx);
            let wrapper_rect = LogicalRect {
                start_corner: LogicalVec2 {
                    inline: col_inline,
                    block: row_block_start + placed_block_in_col - u.orig_block_start,
                },
                size: LogicalVec2 {
                    inline: geometry.used_width,
                    block: u.border_block_size,
                },
            }
            .as_physical(Some(containing_block));

            out_fragments.push(Fragment::Positioning(PositioningFragment::new_anonymous(
                container_style.clone(),
                wrapper_rect,
                vec![u.fragment.clone()],
                false,
            )));
        }

        prev_forced_after = units[group_end].break_after_column;
        i = group_end + 1;
    }

    if !any_real {
        return RowLayoutOutput {
            height: Au::zero(),
            baselines: Baselines::default(),
        };
    }

    max_col_h = max_col_h.max(col_y);
    let cols_used = col_idx + 1;
    let rule_height = match (column_height_limit, column_fill) {
        (Some(definite_h), ColumnFill::Auto) => definite_h.max(max_col_h),
        _ => max_col_h,
    };

    let column_style = container_style.get_column();
    let rule_width = column_style.column_rule_width.0;
    if cols_used >= 2 &&
        rule_height > Au::zero() &&
        rule_width > Au::zero() &&
        !column_style.column_rule_style.none_or_hidden()
    {
        let is_horizontal = containing_block.style.writing_mode.is_horizontal();
        for c in 0..(cols_used - 1) {
            let rule_inline_start = geometry.rule_inline_start(c, rule_width);
            let rule_rect = LogicalRect {
                start_corner: LogicalVec2 {
                    inline: rule_inline_start,
                    block: row_block_start,
                },
                size: LogicalVec2 {
                    inline: rule_width,
                    block: rule_height,
                },
            }
            .as_physical(Some(containing_block));
            out_rules.push(MulticolRuleLine {
                rect: rule_rect,
                is_horizontal_writing_mode: is_horizontal,
            });
        }
    }

    RowLayoutOutput {
        height: max_col_h,
        baselines: Baselines {
            first: row_first_baseline,
            last: row_last_baseline,
        },
    }
}

/// Lay out a multi-column container. Returns `None` when the container resolves to a
/// single unconstrained column with no spanners, allowing the caller to fall back to
/// normal BFC layout with zero overhead and full fidelity.
pub(super) fn layout_multicol(
    bfc: &BlockFormattingContext,
    layout_context: &LayoutContext,
    positioning_context: &mut PositioningContext,
    containing_block: &ContainingBlock,
    _lazy_block_size: &LazySize,
    base: &LayoutBoxBase,
) -> Option<IndependentFormattingContextLayoutResult> {
    let style = &base.style;
    let geometry = resolve_column_geometry(style, containing_block.size.inline);
    let column_fill = style.get_column().column_fill;
    let block_limit = match containing_block.size.block {
        SizeConstraint::Definite(size) => Some(size),
        SizeConstraint::MinMax(_, max_size) => max_size,
    };

    // Single unconstrained column behaves identically to normal BFC layout (including
    // full-width spanners, list-item markers, and margin collapsing).
    if geometry.used_count <= 1 && block_limit.is_none() {
        return None;
    }

    let has_any_spanner = match &bfc.contents {
        BlockContainer::BlockLevelBoxes(child_boxes) => child_boxes
            .iter()
            .any(|child| contains_nested_spanner(&child.borrow())),
        BlockContainer::InlineFormattingContext(_) => false,
    };

    let ignore_block_margins_for_stretch = LogicalSides1D::new(false, false);

    let column_cb = ContainingBlock {
        size: ContainingBlockSize {
            inline: geometry.used_width,
            block: SizeConstraint::default(),
        },
        style: containing_block.style,
    };

    let mut out_fragments = Vec::new();
    let mut out_rules = Vec::new();
    let mut cursor_block = Au::zero();
    let mut depends_on_block_constraints = block_limit.is_some();
    let mut baselines = Baselines::default();

    match &bfc.contents {
        BlockContainer::InlineFormattingContext(ifc) => {
            let mut sequential_layout_state = if ifc.contains_floats {
                Some(SequentialLayoutState::new(column_cb.size.inline))
            } else {
                None
            };
            let mut row_pos_ctx = PositioningContext::default();
            let ifc_result = ifc.layout(
                layout_context,
                &mut row_pos_ctx,
                &column_cb,
                sequential_layout_state.as_mut(),
                CollapsibleWithParentStartMargin {
                    collapsible: false,
                    has_preceding_float: false,
                },
                ignore_block_margins_for_stretch,
            );
            positioning_context.append(row_pos_ctx);
            depends_on_block_constraints |= ifc_result.depends_on_block_constraints;
            let mut units = Vec::new();
            collect_break_units(ifc_result.fragments, &column_cb, Au::zero(), &mut units);
            let row_out = layout_multicol_row(
                units,
                geometry,
                block_limit,
                column_fill,
                Au::zero(),
                containing_block,
                style,
                &mut out_fragments,
                &mut out_rules,
            );
            cursor_block = row_out.height;
            baselines = Baselines {
                first: row_out.baselines.first.or(ifc_result.baselines.first),
                last: row_out.baselines.last.or(ifc_result.baselines.last),
            };
        },
        BlockContainer::BlockLevelBoxes(child_boxes) => {
            let mut segments = Vec::new();
            collect_multicol_segments(child_boxes, &[], &mut segments);

            for (seg_idx, segment) in segments.iter().enumerate() {
                match segment {
                    MulticolSegment::Spanners {
                        boxes: spanner_boxes,
                        ancestor_styles,
                    } => {
                        let mut seq_state = if bfc.contains_floats {
                            Some(SequentialLayoutState::new(containing_block.size.inline))
                        } else {
                            None
                        };
                        let mut spanner_pos_ctx = PositioningContext::default();
                        let spanner_res = layout_block_level_children(
                            layout_context,
                            &mut spanner_pos_ctx,
                            spanner_boxes,
                            containing_block,
                            seq_state.as_mut(),
                            CollapsibleWithParentStartMargin {
                                collapsible: false,
                                has_preceding_float: false,
                            },
                            ignore_block_margins_for_stretch,
                        );
                        depends_on_block_constraints |= spanner_res.depends_on_block_constraints;
                        let spanner_h = spanner_res.content_block_size +
                            spanner_res.collapsible_margins_in_children.end.solve();
                        if baselines.first.is_none() &&
                            let Some(first) = spanner_res.baselines.first
                        {
                            baselines.first = Some(first + cursor_block);
                        }
                        if let Some(last) = spanner_res.baselines.last {
                            baselines.last = Some(last + cursor_block);
                        }
                        let wrapper_rect = LogicalRect {
                            start_corner: LogicalVec2 {
                                inline: Au::zero(),
                                block: cursor_block,
                            },
                            size: LogicalVec2 {
                                inline: containing_block.size.inline,
                                block: spanner_h.max(Au::zero()),
                            },
                        }
                        .as_physical(Some(containing_block));
                        spanner_pos_ctx.adjust_static_position_of_hoisted_fragments_with_offset(
                            &wrapper_rect.origin.to_vector(),
                            PositioningContextLength::zero(),
                        );
                        positioning_context.append(spanner_pos_ctx);

                        let mut wrapped_frags = spanner_res.fragments;
                        for anc_style in ancestor_styles.iter().rev() {
                            let anc_rect = PhysicalRect::from_size(wrapper_rect.size);
                            wrapped_frags = vec![Fragment::Box(Arc::new(BoxFragment::new(
                                BaseFragmentInfo::anonymous(),
                                anc_style.clone(),
                                wrapped_frags,
                                anc_rect,
                                PhysicalSides::zero(),
                                PhysicalSides::zero(),
                                PhysicalSides::zero(),
                                None,
                            )))];
                        }

                        out_fragments.push(Fragment::Positioning(
                            PositioningFragment::new_anonymous(
                                style.clone(),
                                wrapper_rect,
                                wrapped_frags,
                                false,
                            ),
                        ));
                        cursor_block += spanner_h.max(Au::zero());
                    },
                    MulticolSegment::Columns(row_boxes) => {
                        let mut seq_state = if bfc.contains_floats {
                            Some(SequentialLayoutState::new(column_cb.size.inline))
                        } else {
                            None
                        };
                        let mut row_pos_ctx = PositioningContext::default();
                        let row_res = layout_block_level_children(
                            layout_context,
                            &mut row_pos_ctx,
                            row_boxes,
                            &column_cb,
                            seq_state.as_mut(),
                            CollapsibleWithParentStartMargin {
                                collapsible: false,
                                has_preceding_float: false,
                            },
                            ignore_block_margins_for_stretch,
                        );
                        let row_origin = LogicalRect {
                            start_corner: LogicalVec2 {
                                inline: Au::zero(),
                                block: cursor_block,
                            },
                            size: LogicalVec2::zero(),
                        }
                        .as_physical(Some(containing_block))
                        .origin
                        .to_vector();
                        row_pos_ctx.adjust_static_position_of_hoisted_fragments_with_offset(
                            &row_origin,
                            PositioningContextLength::zero(),
                        );
                        positioning_context.append(row_pos_ctx);
                        depends_on_block_constraints |= row_res.depends_on_block_constraints;

                        let mut units = Vec::new();
                        collect_break_units(row_res.fragments, &column_cb, Au::zero(), &mut units);

                        // Per CSS Multicol §6.1, content before a spanner is always balanced
                        // across columns; remaining rows respect definite/max container height.
                        let is_followed_by_spanner = seg_idx + 1 < segments.len();
                        let (row_limit, row_fill) = if is_followed_by_spanner {
                            (
                                block_limit.map(|h| (h - cursor_block).max(Au::zero())),
                                ColumnFill::Balance,
                            )
                        } else if has_any_spanner {
                            (
                                block_limit.map(|h| (h - cursor_block).max(Au::zero())),
                                column_fill,
                            )
                        } else {
                            (block_limit, column_fill)
                        };

                        let row_out = layout_multicol_row(
                            units,
                            geometry,
                            row_limit,
                            row_fill,
                            cursor_block,
                            containing_block,
                            style,
                            &mut out_fragments,
                            &mut out_rules,
                        );
                        if baselines.first.is_none() {
                            baselines.first = row_out
                                .baselines
                                .first
                                .or_else(|| row_res.baselines.first.map(|b| b + cursor_block));
                        }
                        if let Some(last) = row_out
                            .baselines
                            .last
                            .or_else(|| row_res.baselines.last.map(|b| b + cursor_block))
                        {
                            baselines.last = Some(last);
                        }
                        cursor_block += row_out.height;
                    },
                }
            }
        },
    }

    let specific_layout_info = if out_rules.is_empty() {
        None
    } else {
        Some(SpecificLayoutInfo::Multicol(Box::new(SpecificMulticolInfo {
            rules: out_rules,
        })))
    };

    Some(IndependentFormattingContextLayoutResult {
        fragments: out_fragments,
        content_block_size: cursor_block,
        content_inline_size_for_table: None,
        baselines,
        depends_on_block_constraints,
        specific_layout_info,
        collapsible_margins_in_children: CollapsedBlockMargins::zero(),
    })
}
