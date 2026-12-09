/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ops::Deref;

use style::logical_geometry::{LogicalAxis, PhysicalSide, WritingMode};
use style::properties::ComputedValues;
use style::values::CustomIdent;
use style::values::computed::{BorderSideWidth, GridTemplateAreas, LengthPercentage};
use style::values::generics::grid::{TrackListValue, TrackRepeat, TrackSize};
use style::values::specified::BorderStyle;
use style::values::specified::position::NamedArea;
use style::{Atom, OwnedSlice};

use super::{as_clamped_i16, convert, stylo};
use crate::fragment_tree::FragmentFlags;
use crate::style_ext::ComputedValuesExt;

/// A wrapper struct for anything that Deref's to a [`ComputedValues`], which
/// implements Taffy's layout traits and can used with Taffy's layout algorithms.
pub struct TaffyStyloStyle<T: Deref<Target = ComputedValues>> {
    pub style: T,
    pub container_writing_mode: WritingMode,
    pub fragment_flags: FragmentFlags,
    pub container_items_alignment: Option<(stylo::AlignFlags, stylo::AlignFlags)>,
}

impl<T: Deref<Target = ComputedValues>> TaffyStyloStyle<T> {
    pub fn new(
        style: T,
        container_writing_mode: WritingMode,
        fragment_flags: FragmentFlags,
        container_items_alignment: Option<(stylo::AlignFlags, stylo::AlignFlags)>,
    ) -> Self {
        Self {
            style,
            container_writing_mode,
            fragment_flags,
            container_items_alignment,
        }
    }

    #[inline]
    fn map_sides_to_taffy<R>(&self, left: R, right: R, top: R, bottom: R) -> taffy::Rect<R> {
        let wm = self.container_writing_mode;
        if !wm.is_vertical() {
            return taffy::Rect {
                left,
                right,
                top,
                bottom,
            };
        }

        let top_is_taffy_left =
            (wm.inline_start_physical_side() == PhysicalSide::Top) == wm.is_bidi_ltr();
        let (taffy_left, taffy_right) = if top_is_taffy_left {
            (top, bottom)
        } else {
            (bottom, top)
        };
        let (taffy_top, taffy_bottom) = if wm.block_start_physical_side() == PhysicalSide::Left {
            (left, right)
        } else {
            (right, left)
        };
        taffy::Rect {
            left: taffy_left,
            right: taffy_right,
            top: taffy_top,
            bottom: taffy_bottom,
        }
    }

    #[inline]
    fn map_axes_to_taffy<R>(&self, x: R, y: R) -> taffy::Size<R> {
        if self.container_writing_mode.is_vertical() {
            taffy::Size {
                width: y,
                height: x,
            }
        } else {
            taffy::Size {
                width: x,
                height: y,
            }
        }
    }

    #[inline]
    fn resolve_child_self_alignment(
        &self,
        child_flag: stylo::AlignFlags,
        parent_flag: Option<stylo::AlignFlags>,
        axis: LogicalAxis,
    ) -> Option<taffy::AlignSelf> {
        let flag = match (child_flag.value(), parent_flag) {
            (stylo::AlignFlags::AUTO, Some(parent))
                if matches!(
                    parent.value(),
                    stylo::AlignFlags::SELF_START |
                        stylo::AlignFlags::SELF_END |
                        stylo::AlignFlags::LEFT |
                        stylo::AlignFlags::RIGHT
                ) =>
            {
                parent
            },
            _ => child_flag,
        };
        convert::self_alignment(
            flag,
            axis,
            self.style.writing_mode,
            self.container_writing_mode,
        )
    }
}

impl<T: Deref<Target = ComputedValues>> taffy::CoreStyle for TaffyStyloStyle<T> {
    type CustomIdent = Atom;

    #[inline]
    fn box_generation_mode(&self) -> taffy::BoxGenerationMode {
        convert::box_generation_mode(self.style.get_box().display)
    }

    #[inline]
    fn direction(&self) -> taffy::Direction {
        convert::direction(self.style.slow_clone_direction())
    }

    #[inline]
    fn is_block(&self) -> bool {
        convert::is_block(self.style.get_box().display)
    }

    #[inline]
    fn is_compressible_replaced(&self) -> bool {
        self.fragment_flags.is_compressible_replaced()
    }

    #[inline]
    fn is_replaced(&self) -> bool {
        self.fragment_flags.contains(FragmentFlags::IS_REPLACED)
    }

    #[inline]
    fn box_sizing(&self) -> taffy::BoxSizing {
        convert::box_sizing(self.style.get_position().box_sizing)
    }

    #[inline]
    fn overflow(&self) -> taffy::Point<taffy::Overflow> {
        let box_styles = self.style.get_box();
        let size = self.map_axes_to_taffy(
            convert::overflow(box_styles.overflow_x),
            convert::overflow(box_styles.overflow_y),
        );
        taffy::Point {
            x: size.width,
            y: size.height,
        }
    }

    #[inline]
    fn scrollbar_width(&self) -> f32 {
        0.0
    }

    #[inline]
    fn position(&self) -> taffy::Position {
        convert::position(self.style.get_box().position)
    }

    #[inline]
    fn is_containing_block(&self) -> taffy::ContainingBlockClaims {
        let fixed = self
            .style
            .establishes_containing_block_for_all_descendants(self.fragment_flags);
        let absolute = fixed ||
            self.style
                .establishes_containing_block_for_absolute_descendants(self.fragment_flags);
        taffy::ContainingBlockClaims { absolute, fixed }
    }

    #[inline]
    fn inset(&self) -> taffy::Rect<taffy::LengthPercentageAuto> {
        let position_styles = self.style.get_position();
        self.map_sides_to_taffy(
            convert::inset(&position_styles.left),
            convert::inset(&position_styles.right),
            convert::inset(&position_styles.top),
            convert::inset(&position_styles.bottom),
        )
    }

    #[inline]
    fn size(&self) -> taffy::Size<taffy::Dimension> {
        let position_styles = self.style.get_position();
        self.map_axes_to_taffy(
            convert::dimension(&position_styles.width),
            convert::dimension(&position_styles.height),
        )
    }

    #[inline]
    fn min_size(&self) -> taffy::Size<taffy::LengthPercentageAuto> {
        let position_styles = self.style.get_position();
        self.map_axes_to_taffy(
            convert::min_size(&position_styles.min_width),
            convert::min_size(&position_styles.min_height),
        )
    }

    #[inline]
    fn max_size(&self) -> taffy::Size<taffy::LengthPercentageAuto> {
        let position_styles = self.style.get_position();
        self.map_axes_to_taffy(
            convert::max_size(&position_styles.max_width),
            convert::max_size(&position_styles.max_height),
        )
    }

    #[inline]
    fn aspect_ratio(&self) -> Option<f32> {
        convert::aspect_ratio(self.style.get_position().aspect_ratio).map(|ratio| {
            if self.container_writing_mode.is_vertical() {
                1.0 / ratio
            } else {
                ratio
            }
        })
    }

    #[inline]
    fn margin(&self) -> taffy::Rect<taffy::LengthPercentageAuto> {
        let margin_styles = self.style.get_margin();
        self.map_sides_to_taffy(
            convert::margin(&margin_styles.margin_left),
            convert::margin(&margin_styles.margin_right),
            convert::margin(&margin_styles.margin_top),
            convert::margin(&margin_styles.margin_bottom),
        )
    }

    #[inline]
    fn padding(&self) -> taffy::Rect<taffy::LengthPercentage> {
        let padding_styles = self.style.get_padding();
        self.map_sides_to_taffy(
            convert::length_percentage(&padding_styles.padding_left.0),
            convert::length_percentage(&padding_styles.padding_right.0),
            convert::length_percentage(&padding_styles.padding_top.0),
            convert::length_percentage(&padding_styles.padding_bottom.0),
        )
    }

    #[inline]
    fn border(&self) -> taffy::Rect<taffy::LengthPercentage> {
        let border = self.style.get_border();
        let resolve = |width: &BorderSideWidth, style: BorderStyle| {
            taffy::LengthPercentage::length(if style.none_or_hidden() {
                0.0
            } else {
                width.0.to_f32_px()
            })
        };
        self.map_sides_to_taffy(
            resolve(&border.border_left_width, border.border_left_style),
            resolve(&border.border_right_width, border.border_right_style),
            resolve(&border.border_top_width, border.border_top_style),
            resolve(&border.border_bottom_width, border.border_bottom_style),
        )
    }
}

type SliceMapIter<'a, Input, Output> =
    core::iter::Map<core::slice::Iter<'a, Input>, for<'c> fn(&'c Input) -> Output>;
type SliceMapRefIter<'a, Input, Output> =
    core::iter::Map<core::slice::Iter<'a, Input>, for<'c> fn(&'c Input) -> &'c Output>;

// Line name iterator type aliases
type LineNameSetIter<'a> = SliceMapRefIter<'a, CustomIdent, Atom>;
type LineNameIter<'a> = core::iter::Map<
    core::slice::Iter<'a, OwnedSlice<CustomIdent>>,
    fn(&OwnedSlice<CustomIdent>) -> LineNameSetIter<'_>,
>;

#[derive(Clone)]
pub struct StyloLineNameIter<'a>(LineNameIter<'a>);
impl<'a> StyloLineNameIter<'a> {
    fn new(names: &'a OwnedSlice<OwnedSlice<CustomIdent>>) -> Self {
        Self(names.iter().map(|names| names.iter().map(|ident| &ident.0)))
    }
}
impl<'a> Iterator for StyloLineNameIter<'a> {
    type Item = core::iter::Map<core::slice::Iter<'a, CustomIdent>, fn(&CustomIdent) -> &Atom>;
    fn next(&mut self) -> Option<Self::Item> {
        self.0.next()
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}
impl ExactSizeIterator for StyloLineNameIter<'_> {}
impl<'a> taffy::TemplateLineNames<'a, Atom> for StyloLineNameIter<'a> {
    type LineNameSet<'b>
        = SliceMapRefIter<'b, CustomIdent, Atom>
    where
        Self: 'b;
}

pub struct RepetitionWrapper<'a>(&'a TrackRepeat<LengthPercentage, i32>);

impl taffy::GenericRepetition for RepetitionWrapper<'_> {
    type CustomIdent = Atom;

    type RepetitionTrackList<'a>
        = SliceMapIter<'a, stylo::TrackSize<LengthPercentage>, taffy::TrackSizingFunction>
    where
        Self: 'a;

    type TemplateLineNames<'a>
        = StyloLineNameIter<'a>
    where
        Self: 'a;

    fn count(&self) -> taffy::RepetitionCount {
        convert::track_repeat(self.0.count)
    }

    fn tracks(&self) -> Self::RepetitionTrackList<'_> {
        self.0.track_sizes.iter().map(convert::track_size)
    }

    fn lines_names(&self) -> Self::TemplateLineNames<'_> {
        StyloLineNameIter::new(&self.0.line_names)
    }
}

impl<T: Deref<Target = ComputedValues>> taffy::GridContainerStyle for TaffyStyloStyle<T> {
    type Repetition<'a>
        = RepetitionWrapper<'a>
    where
        Self: 'a;

    type TemplateTrackList<'a>
        = core::iter::Map<
        core::slice::Iter<'a, TrackListValue<LengthPercentage, i32>>,
        fn(
            &'a TrackListValue<LengthPercentage, i32>,
        ) -> taffy::GenericGridTemplateComponent<Atom, RepetitionWrapper<'a>>,
    >
    where
        Self: 'a;

    type AutoTrackList<'a>
        = SliceMapIter<'a, TrackSize<LengthPercentage>, taffy::TrackSizingFunction>
    where
        Self: 'a;

    type TemplateLineNames<'a>
        = StyloLineNameIter<'a>
    where
        Self: 'a;
    type GridTemplateAreas<'a>
        = SliceMapIter<'a, NamedArea, taffy::GridTemplateArea<Atom>>
    where
        Self: 'a;

    #[inline]
    fn grid_template_rows(&self) -> Option<Self::TemplateTrackList<'_>> {
        match &self.style.get_position().grid_template_rows {
            stylo::GenericGridTemplateComponent::None => None,
            stylo::GenericGridTemplateComponent::TrackList(list) => {
                Some(list.values.iter().map(|track| match track {
                    stylo::TrackListValue::TrackSize(size) => {
                        taffy::GenericGridTemplateComponent::Single(convert::track_size(size))
                    },
                    stylo::TrackListValue::TrackRepeat(repeat) => {
                        taffy::GenericGridTemplateComponent::Repeat(RepetitionWrapper(repeat))
                    },
                }))
            },

            // TODO: Implement subgrid
            stylo::GenericGridTemplateComponent::Subgrid(_) => None,
        }
    }

    #[inline]
    fn grid_template_columns(&self) -> Option<Self::TemplateTrackList<'_>> {
        match &self.style.get_position().grid_template_columns {
            stylo::GenericGridTemplateComponent::None => None,
            stylo::GenericGridTemplateComponent::TrackList(list) => {
                Some(list.values.iter().map(|track| match track {
                    stylo::TrackListValue::TrackSize(size) => {
                        taffy::GenericGridTemplateComponent::Single(convert::track_size(size))
                    },
                    stylo::TrackListValue::TrackRepeat(repeat) => {
                        taffy::GenericGridTemplateComponent::Repeat(RepetitionWrapper(repeat))
                    },
                }))
            },

            // TODO: Implement subgrid
            stylo::GenericGridTemplateComponent::Subgrid(_) => None,
        }
    }

    #[inline]
    fn grid_auto_rows(&self) -> Self::AutoTrackList<'_> {
        self.style
            .get_position()
            .grid_auto_rows
            .0
            .iter()
            .map(convert::track_size)
    }

    #[inline]
    fn grid_auto_columns(&self) -> Self::AutoTrackList<'_> {
        self.style
            .get_position()
            .grid_auto_columns
            .0
            .iter()
            .map(convert::track_size)
    }

    fn grid_template_areas(&self) -> Option<Self::GridTemplateAreas<'_>> {
        match &self.style.get_position().grid_template_areas {
            GridTemplateAreas::Areas(areas) => {
                Some(areas.0.areas.iter().map(|area| taffy::GridTemplateArea {
                    name: area.name.clone(),
                    row_start: area.rows.start as u16,
                    row_end: area.rows.end as u16,
                    column_start: area.columns.start as u16,
                    column_end: area.columns.end as u16,
                }))
            },
            GridTemplateAreas::None => None,
        }
    }

    fn grid_template_area_row_count(&self) -> u16 {
        match &self.style.get_position().grid_template_areas {
            GridTemplateAreas::Areas(areas) => as_clamped_i16(areas.0.strings.len() as i32) as u16,
            GridTemplateAreas::None => 0,
        }
    }

    fn grid_template_area_column_count(&self) -> u16 {
        match &self.style.get_position().grid_template_areas {
            GridTemplateAreas::Areas(areas) => as_clamped_i16(areas.0.width as i32) as u16,
            GridTemplateAreas::None => 0,
        }
    }

    fn grid_template_column_names(&self) -> Option<Self::TemplateLineNames<'_>> {
        match &self.style.get_position().grid_template_columns {
            stylo::GenericGridTemplateComponent::None => None,
            stylo::GenericGridTemplateComponent::TrackList(list) => {
                Some(StyloLineNameIter::new(&list.line_names))
            },
            // TODO: Implement subgrid
            stylo::GenericGridTemplateComponent::Subgrid(_) => None,
        }
    }

    fn grid_template_row_names(&self) -> Option<Self::TemplateLineNames<'_>> {
        match &self.style.get_position().grid_template_rows {
            stylo::GenericGridTemplateComponent::None => None,
            stylo::GenericGridTemplateComponent::TrackList(list) => {
                Some(StyloLineNameIter::new(&list.line_names))
            },
            // TODO: Implement subgrid
            stylo::GenericGridTemplateComponent::Subgrid(_) => None,
        }
    }

    #[inline]
    fn grid_auto_flow(&self) -> taffy::GridAutoFlow {
        convert::grid_auto_flow(self.style.get_position().grid_auto_flow)
    }

    #[inline]
    fn gap(&self) -> taffy::Size<taffy::LengthPercentage> {
        let position_styles = self.style.get_position();
        taffy::Size {
            width: convert::gap(&position_styles.column_gap),
            height: convert::gap(&position_styles.row_gap),
        }
    }

    #[inline]
    fn align_content(&self) -> taffy::AlignContent {
        convert::content_alignment(
            self.style.get_position().align_content,
            LogicalAxis::Block,
            self.container_writing_mode,
        )
    }

    #[inline]
    fn justify_content(&self) -> taffy::JustifyContent {
        convert::content_alignment(
            self.style.get_position().justify_content,
            LogicalAxis::Inline,
            self.container_writing_mode,
        )
    }

    #[inline]
    fn align_items(&self) -> taffy::AlignItems {
        convert::items_alignment(
            self.style.get_position().align_items.0,
            LogicalAxis::Block,
            self.container_writing_mode,
        )
    }

    #[inline]
    fn justify_items(&self) -> taffy::AlignItems {
        convert::items_alignment(
            self.style.get_position().justify_items.computed.0.0,
            LogicalAxis::Inline,
            self.container_writing_mode,
        )
    }
}

impl<T: Deref<Target = ComputedValues>> taffy::GridItemStyle for TaffyStyloStyle<T> {
    #[inline]
    fn grid_row(&self) -> taffy::Line<taffy::GridPlacement<Atom>> {
        let position_styles = self.style.get_position();
        taffy::Line {
            start: convert::grid_line(&position_styles.grid_row_start),
            end: convert::grid_line(&position_styles.grid_row_end),
        }
    }

    #[inline]
    fn grid_column(&self) -> taffy::Line<taffy::GridPlacement<Atom>> {
        let position_styles = self.style.get_position();
        taffy::Line {
            start: convert::grid_line(&position_styles.grid_column_start),
            end: convert::grid_line(&position_styles.grid_column_end),
        }
    }

    #[inline]
    fn align_self(&self) -> Option<taffy::AlignSelf> {
        self.resolve_child_self_alignment(
            self.style.get_position().align_self.0,
            self.container_items_alignment.map(|(align, _)| align),
            LogicalAxis::Block,
        )
    }

    #[inline]
    fn justify_self(&self) -> Option<taffy::AlignSelf> {
        self.resolve_child_self_alignment(
            self.style.get_position().justify_self.0,
            self.container_items_alignment.map(|(_, justify)| justify),
            LogicalAxis::Inline,
        )
    }
}
