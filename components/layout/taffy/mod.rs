/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
mod layout;
mod stylo_taffy;
use std::fmt;

use app_units::Au;
use malloc_size_of_derive::MallocSizeOf;
use script::layout_dom::ServoLayoutNode;
use servo_arc::Arc;
use style::Atom;
use style::context::SharedStyleContext;
use style::logical_geometry::{PhysicalSide, WritingMode};
use style::properties::ComputedValues;
pub(crate) use stylo_taffy::TaffyStyloStyle;
use taffy::GridItemStyle;

use crate::PropagatedBoxTreeData;
use crate::cell::ArcRefCell;
use crate::construct_modern::{ModernContainerBuilder, ModernItemKind};
use crate::context::LayoutContext;
use crate::dom::{LayoutBox, WeakLayoutBox};
use crate::dom_traversal::{NodeAndStyleInfo, NonReplacedContents};
use crate::formatting_contexts::IndependentFormattingContext;
use crate::fragment_tree::{BoxFragment, Fragment, FragmentFlags};
use crate::geom::{PhysicalPoint, PhysicalRect, PhysicalSides, PhysicalSize, PhysicalVec};
use crate::layout_box_base::LayoutBoxBase;
use crate::positioned::{AbsolutelyPositionedBox, PositioningContext};

#[derive(Debug, MallocSizeOf)]
pub(crate) struct TaffyContainer {
    children: Vec<ArcRefCell<TaffyItemBox>>,
    style: Arc<ComputedValues>,
    fragment_flags: FragmentFlags,
}

impl TaffyContainer {
    pub fn construct(
        context: &LayoutContext,
        info: &NodeAndStyleInfo,
        contents: NonReplacedContents,
        propagated_data: PropagatedBoxTreeData,
        fragment_flags: FragmentFlags,
    ) -> Self {
        let mut builder = ModernContainerBuilder::new(context, info, propagated_data);
        contents.traverse(context, info, &mut builder);
        let items = builder.finish();

        let children = items
            .into_iter()
            .map(|item| {
                let taffy_item_box = match item.kind {
                    ModernItemKind::InFlow(independent_formatting_context) => {
                        ArcRefCell::new(TaffyItemBox::new(TaffyItemBoxInner::InFlowBox(
                            independent_formatting_context,
                        )))
                    },
                    ModernItemKind::OutOfFlow(independent_formatting_context) => {
                        let abs_pos_box = ArcRefCell::new(AbsolutelyPositionedBox::new(
                            independent_formatting_context,
                        ));
                        ArcRefCell::new(TaffyItemBox::new(
                            TaffyItemBoxInner::OutOfFlowAbsolutelyPositionedBox(abs_pos_box),
                        ))
                    },
                    ModernItemKind::ReusedBox(layout_box) => match layout_box {
                        LayoutBox::TaffyItemBox(taffy_item_box) => taffy_item_box,
                        _ => unreachable!("Undamaged taffy level element should be associated with taffy level box"),
                    },
                };

                item.box_slot.set(LayoutBox::TaffyItemBox(taffy_item_box.clone()));
                taffy_item_box
            })
            .collect();

        Self {
            children,
            style: info.style.clone(),
            fragment_flags,
        }
    }

    pub(crate) fn repair_style(&mut self, new_style: &Arc<ComputedValues>) {
        self.style = new_style.clone();
    }
}

#[derive(MallocSizeOf)]
pub(crate) struct TaffyItemBox {
    pub(crate) taffy_layout: taffy::Layout,
    pub(crate) taffy_baselines: taffy::Baselines,
    pub(crate) child_fragments: Vec<Fragment>,
    pub(crate) positioning_context: PositioningContext,
    pub(crate) style: Arc<ComputedValues>,
    pub(crate) taffy_level_box: TaffyItemBoxInner,
}

#[expect(clippy::large_enum_variant)]
#[derive(Debug, MallocSizeOf)]
pub(crate) enum TaffyItemBoxInner {
    InFlowBox(IndependentFormattingContext),
    OutOfFlowAbsolutelyPositionedBox(ArcRefCell<AbsolutelyPositionedBox>),
}

impl fmt::Debug for TaffyItemBox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TaffyItemBox")
            .field("taffy_layout", &self.taffy_layout)
            .field("taffy_baselines", &self.taffy_baselines)
            .field("child_fragments", &self.child_fragments.len())
            .field("style", &self.style)
            .field("taffy_level_box", &self.taffy_level_box)
            .finish()
    }
}

impl TaffyItemBox {
    fn new(inner: TaffyItemBoxInner) -> Self {
        let style: Arc<ComputedValues> = match &inner {
            TaffyItemBoxInner::InFlowBox(item) => item.style().clone(),
            TaffyItemBoxInner::OutOfFlowAbsolutelyPositionedBox(absbox) => {
                (*absbox).borrow().context.style().clone()
            },
        };

        Self {
            taffy_layout: Default::default(),
            taffy_baselines: taffy::Baselines::NONE,
            child_fragments: Vec::new(),
            positioning_context: PositioningContext::default(),
            style,
            taffy_level_box: inner,
        }
    }

    pub(crate) fn with_base<T>(&self, callback: impl FnOnce(&LayoutBoxBase) -> T) -> T {
        match self.taffy_level_box {
            TaffyItemBoxInner::InFlowBox(ref independent_formatting_context) => {
                callback(&independent_formatting_context.base)
            },
            TaffyItemBoxInner::OutOfFlowAbsolutelyPositionedBox(ref positioned_box) => {
                callback(&positioned_box.borrow().context.base)
            },
        }
    }

    pub(crate) fn with_base_mut<T>(&mut self, callback: impl FnOnce(&mut LayoutBoxBase) -> T) -> T {
        match &mut self.taffy_level_box {
            TaffyItemBoxInner::InFlowBox(independent_formatting_context) => {
                callback(&mut independent_formatting_context.base)
            },
            TaffyItemBoxInner::OutOfFlowAbsolutelyPositionedBox(positioned_box) => {
                callback(&mut positioned_box.borrow_mut().context.base)
            },
        }
    }

    pub(crate) fn repair_style(
        &mut self,
        context: &SharedStyleContext,
        node: &ServoLayoutNode,
        new_style: &Arc<ComputedValues>,
    ) {
        self.style = new_style.clone();
        match &mut self.taffy_level_box {
            TaffyItemBoxInner::InFlowBox(independent_formatting_context) => {
                independent_formatting_context.repair_style(context, node, new_style)
            },
            TaffyItemBoxInner::OutOfFlowAbsolutelyPositionedBox(positioned_box) => positioned_box
                .borrow_mut()
                .context
                .repair_style(context, node, new_style),
        }
    }

    pub(crate) fn attached_to_tree(&self, layout_box: WeakLayoutBox) {
        match &self.taffy_level_box {
            TaffyItemBoxInner::InFlowBox(formatting_context) => {
                formatting_context.attached_to_tree(layout_box)
            },
            TaffyItemBoxInner::OutOfFlowAbsolutelyPositionedBox(positioned_box) => positioned_box
                .borrow_mut()
                .context
                .attached_to_tree(layout_box),
        }
    }
}

#[inline]
pub(super) fn top_is_taffy_left(writing_mode: WritingMode) -> bool {
    (writing_mode.inline_start_physical_side() == PhysicalSide::Top) == writing_mode.is_bidi_ltr()
}

#[inline]
pub(super) fn taffy_sides_to_physical<T>(
    rect: taffy::Rect<T>,
    writing_mode: WritingMode,
) -> PhysicalSides<T> {
    if !writing_mode.is_vertical() {
        return PhysicalSides::new(rect.top, rect.right, rect.bottom, rect.left);
    }

    let (top, bottom) = if top_is_taffy_left(writing_mode) {
        (rect.left, rect.right)
    } else {
        (rect.right, rect.left)
    };
    let (left, right) = if writing_mode.block_start_physical_side() == PhysicalSide::Left {
        (rect.top, rect.bottom)
    } else {
        (rect.bottom, rect.top)
    };
    PhysicalSides::new(top, right, bottom, left)
}

#[inline]
pub(super) fn taffy_rect_to_physical(
    x: Au,
    y: Au,
    width: Au,
    height: Au,
    container_border_box_in_taffy: taffy::Size<Au>,
    writing_mode: WritingMode,
) -> PhysicalRect<Au> {
    if !writing_mode.is_vertical() {
        return PhysicalRect::new(PhysicalPoint::new(x, y), PhysicalSize::new(width, height));
    }

    let phys_x = if writing_mode.block_start_physical_side() == PhysicalSide::Left {
        y
    } else {
        container_border_box_in_taffy.height - y - height
    };
    let phys_y = if top_is_taffy_left(writing_mode) {
        x
    } else {
        container_border_box_in_taffy.width - x - width
    };
    PhysicalRect::new(
        PhysicalPoint::new(phys_x, phys_y),
        PhysicalSize::new(height, width),
    )
}

/// Details from Taffy grid layout that will be stored
#[derive(Clone, Debug, MallocSizeOf)]
pub(crate) struct SpecificTaffyGridInfo {
    pub info: taffy::DetailedGridInfo<Atom>,
}

impl SpecificTaffyGridInfo {
    fn from_detailed_grid_layout(grid_info: taffy::DetailedGridInfo<Atom>) -> Self {
        Self { info: grid_info }
    }

    /// Resolve the grid area of an absolutely positioned grid item, returning a rectangle
    /// relative to the grid container's content box.
    pub(crate) fn resolve_grid_area(
        &self,
        containing_block_fragment: &BoxFragment,
        item_style: &ComputedValues,
    ) -> PhysicalRect<Au> {
        let writing_mode = containing_block_fragment.style().writing_mode;
        // Fragment flags are not used when resolving the grid area, so empty flags are
        // sufficient here.
        let item_style =
            TaffyStyloStyle::new(item_style, writing_mode, FragmentFlags::empty(), None);

        // Convert direction to Taffy type
        let direction = if writing_mode.is_bidi_ltr() {
            taffy::Direction::Ltr
        } else {
            taffy::Direction::Rtl
        };

        // Convert padding box to Taffy type
        let containing_block_border = containing_block_fragment.border;
        let border_rect = containing_block_fragment.border_rect();
        let container_border_box_in_taffy = if writing_mode.is_vertical() {
            taffy::Size {
                width: border_rect.height(),
                height: border_rect.width(),
            }
        } else {
            taffy::Size {
                width: border_rect.width(),
                height: border_rect.height(),
            }
        };
        let taffy_border = if !writing_mode.is_vertical() {
            taffy::Rect {
                left: containing_block_border.left,
                right: containing_block_border.right,
                top: containing_block_border.top,
                bottom: containing_block_border.bottom,
            }
        } else {
            let (left, right) = if top_is_taffy_left(writing_mode) {
                (containing_block_border.top, containing_block_border.bottom)
            } else {
                (containing_block_border.bottom, containing_block_border.top)
            };
            let (top, bottom) = if writing_mode.block_start_physical_side() == PhysicalSide::Left {
                (containing_block_border.left, containing_block_border.right)
            } else {
                (containing_block_border.right, containing_block_border.left)
            };
            taffy::Rect {
                left,
                right,
                top,
                bottom,
            }
        };
        let padding_box = taffy::Rect {
            left: taffy_border.left.to_f32_px(),
            right: (container_border_box_in_taffy.width - taffy_border.right).to_f32_px(),
            top: taffy_border.top.to_f32_px(),
            bottom: (container_border_box_in_taffy.height - taffy_border.bottom).to_f32_px(),
        };

        // Call into Taffy to resolve grid area
        let area = self.info.resolve_absolute_grid_area(
            item_style.grid_row(),
            item_style.grid_column(),
            direction,
            padding_box,
        );

        // Convert grid area into a PhysicalRect, and adjust it to be relative to the content box.
        let containing_block_padding = containing_block_fragment.padding;
        taffy_rect_to_physical(
            Au::from_f32_px(area.left),
            Au::from_f32_px(area.top),
            Au::from_f32_px(area.right - area.left),
            Au::from_f32_px(area.bottom - area.top),
            container_border_box_in_taffy,
            writing_mode,
        )
        .translate(-PhysicalVec::new(
            containing_block_border.left + containing_block_padding.left,
            containing_block_border.top + containing_block_padding.top,
        ))
    }
}
