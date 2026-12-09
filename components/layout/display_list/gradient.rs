/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use app_units::Au;
use euclid::Size2D;
use style::Zero;
use style::color::mix::{ColorInterpolationMethod, ColorMixItem, HueInterpolationMethod, mix_many};
use style::color::{AbsoluteColor, ColorSpace};
use style::properties::ComputedValues;
use style::values::computed::image::{EndingShape, Gradient, LineDirection};
use style::values::computed::{Angle, AngleOrPercentage, Color, LengthPercentage, Position};
use style::values::generics::color::ColorMixFlags;
use style::values::generics::image::{
    Circle, ColorStop, Ellipse, GradientFlags, GradientItem, ShapeExtent,
};
use webrender_api::units::LayoutPixel;
use webrender_api::{
    self as wr, ConicGradient as WebRenderConicGradient, ExtendMode,
    Gradient as WebRenderLinearGradient, RadialGradient as WebRenderRadialGradient, units,
};

pub(super) enum WebRenderGradient {
    Linear(WebRenderLinearGradient),
    Radial(WebRenderRadialGradient),
    Conic(WebRenderConicGradient),
}

pub(super) fn build(
    style: &ComputedValues,
    gradient: &Gradient,
    size: Size2D<f32, LayoutPixel>,
    builder: &mut super::DisplayListBuilder,
) -> WebRenderGradient {
    match gradient {
        Gradient::Linear {
            items,
            direction,
            color_interpolation_method,
            flags,
            compat_mode: _,
        } => build_linear(
            style,
            items,
            direction,
            color_interpolation_method,
            *flags,
            size,
            builder,
        ),
        Gradient::Radial {
            shape,
            position,
            color_interpolation_method,
            items,
            flags,
            compat_mode: _,
        } => build_radial(
            style,
            items,
            shape,
            position,
            color_interpolation_method,
            *flags,
            size,
            builder,
        ),
        Gradient::Conic {
            angle,
            position,
            color_interpolation_method,
            items,
            flags,
        } => build_conic(
            style,
            *angle,
            position,
            color_interpolation_method,
            items,
            *flags,
            size,
            builder,
        ),
    }
}

pub(super) struct LinearGradientParams {
    pub start_point: units::LayoutPoint,
    pub end_point: units::LayoutPoint,
    pub extend_mode: ExtendMode,
    pub stops: Vec<wr::GradientStop>,
}

/// Compute the WebRender gradient line, extend mode, and stops for a CSS linear gradient.
///
/// <https://drafts.csswg.org/css-images-3/#linear-gradients>
pub(super) fn resolve_linear_gradient(
    style: &ComputedValues,
    items: &[GradientItem<Color, LengthPercentage>],
    line_direction: &LineDirection,
    color_interpolation_method: &ColorInterpolationMethod,
    flags: GradientFlags,
    gradient_box: Size2D<f32, LayoutPixel>,
) -> LinearGradientParams {
    use style::values::specified::position::HorizontalPositionKeyword::*;
    use style::values::specified::position::VerticalPositionKeyword::*;
    use units::LayoutVector2D as Vec2;

    // A vector of length 1.0 in the direction of the gradient line
    let direction = match line_direction {
        LineDirection::Horizontal(Right) => Vec2::new(1., 0.),
        LineDirection::Vertical(Top) => Vec2::new(0., -1.),
        LineDirection::Horizontal(Left) => Vec2::new(-1., 0.),
        LineDirection::Vertical(Bottom) => Vec2::new(0., 1.),

        LineDirection::Angle(angle) => {
            let radians = angle.radians();
            // “`0deg` points upward,
            //  and positive angles represent clockwise rotation,
            //  so `90deg` point toward the right.”
            Vec2::new(radians.sin(), -radians.cos())
        },

        LineDirection::Corner(horizontal, vertical) => {
            // “If the argument instead specifies a corner of the box such as `to top left`,
            //  the gradient line must be angled such that it points
            //  into the same quadrant as the specified corner,
            //  and is perpendicular to a line intersecting
            //  the two neighboring corners of the gradient box.”

            // Note that that last line is a diagonal of the gradient box rectangle,
            // since two neighboring corners of a third corner
            // are necessarily opposite to each other.

            // `{ x: gradient_box.width, y: gradient_box.height }` is such a diagonal vector,
            // from the bottom left corner to the top right corner of the gradient box.
            // (Both coordinates are positive.)
            // Changing either or both signs produces the other three (oriented) diagonals.

            // Swapping the coordinates `{ x: gradient_box.height, y: gradient_box.height }`
            // produces a vector perpendicular to some diagonal of the rectangle.
            // Finally, we choose the sign of each cartesian coordinate
            // such that our vector points to the desired quadrant.

            let x = match horizontal {
                Right => gradient_box.height,
                Left => -gradient_box.height,
            };
            let y = match vertical {
                Top => -gradient_box.width,
                Bottom => gradient_box.width,
            };

            // `{ x, y }` is now a vector of arbitrary length
            // with the same direction as the gradient line.
            // This normalizes the length to 1.0:
            Vec2::new(x, y).normalize()
        },
    };

    // This formula is given as `abs(W * sin(A)) + abs(H * cos(A))` in a note in the spec, under
    // https://drafts.csswg.org/css-images-3/#linear-gradient-syntax
    //
    // Sketch of a proof:
    //
    // * Take the top side of the gradient box rectangle. It is a segment of length `W`
    // * Project onto the gradient line. You get a segment of length `abs(W * sin(A))`
    // * Similarly, the left side of the rectangle (length `H`)
    //   projects to a segment of length `abs(H * cos(A))`
    // * These two segments add up to exactly the gradient line.
    //
    // See the illustration in the example under
    // https://drafts.csswg.org/css-images-3/#linear-gradient-syntax
    let gradient_line_length =
        (gradient_box.width * direction.x).abs() + (gradient_box.height * direction.y).abs();

    let half_gradient_line = direction * (gradient_line_length / 2.);
    let center = (gradient_box / 2.).to_vector().to_point();
    let start_point = center - half_gradient_line;
    let end_point = center + half_gradient_line;

    let extend_mode = if flags.contains(GradientFlags::REPEATING) {
        wr::ExtendMode::Repeat
    } else {
        wr::ExtendMode::Clamp
    };

    let mut color_stops =
        gradient_items_to_color_stops(style, items, Au::from_f32_px(gradient_line_length));
    let stops = create_webrender_stops(&mut color_stops, color_interpolation_method, extend_mode);

    LinearGradientParams {
        start_point,
        end_point,
        extend_mode,
        stops,
    }
}

/// <https://drafts.csswg.org/css-images-3/#linear-gradients>
pub(super) fn build_linear(
    style: &ComputedValues,
    items: &[GradientItem<Color, LengthPercentage>],
    line_direction: &LineDirection,
    color_interpolation_method: &ColorInterpolationMethod,
    flags: GradientFlags,
    gradient_box: Size2D<f32, LayoutPixel>,
    builder: &mut super::DisplayListBuilder,
) -> WebRenderGradient {
    let params = resolve_linear_gradient(
        style,
        items,
        line_direction,
        color_interpolation_method,
        flags,
        gradient_box,
    );

    WebRenderGradient::Linear(builder.wr().create_gradient(
        params.start_point,
        params.end_point,
        params.stops,
        params.extend_mode,
    ))
}

/// <https://drafts.csswg.org/css-images-3/#radial-gradients>
#[expect(clippy::too_many_arguments)]
pub(super) fn build_radial(
    style: &ComputedValues,
    items: &[GradientItem<Color, LengthPercentage>],
    shape: &EndingShape,
    center: &Position,
    color_interpolation_method: &ColorInterpolationMethod,
    flags: GradientFlags,
    gradient_box: Size2D<f32, LayoutPixel>,
    builder: &mut super::DisplayListBuilder,
) -> WebRenderGradient {
    let center = units::LayoutPoint::new(
        center
            .horizontal
            .to_used_value(Au::from_f32_px(gradient_box.width))
            .to_f32_px(),
        center
            .vertical
            .to_used_value(Au::from_f32_px(gradient_box.height))
            .to_f32_px(),
    );
    let radii = match shape {
        EndingShape::Circle(circle) => {
            let radius = match circle {
                Circle::Radius(r) => r.0.px(),
                Circle::Extent(extent) => match extent {
                    ShapeExtent::ClosestSide | ShapeExtent::Contain => {
                        let vec = abs_vector_to_corner(gradient_box, center, f32::min);
                        vec.x.min(vec.y)
                    },
                    ShapeExtent::FarthestSide => {
                        let vec = abs_vector_to_corner(gradient_box, center, f32::max);
                        vec.x.max(vec.y)
                    },
                    ShapeExtent::ClosestCorner => {
                        abs_vector_to_corner(gradient_box, center, f32::min).length()
                    },
                    ShapeExtent::FarthestCorner | ShapeExtent::Cover => {
                        abs_vector_to_corner(gradient_box, center, f32::max).length()
                    },
                },
            };
            units::LayoutSize::new(radius, radius)
        },
        EndingShape::Ellipse(Ellipse::Radii(rx, ry)) => units::LayoutSize::new(
            rx.0.to_used_value(Au::from_f32_px(gradient_box.width))
                .to_f32_px(),
            ry.0.to_used_value(Au::from_f32_px(gradient_box.height))
                .to_f32_px(),
        ),
        EndingShape::Ellipse(Ellipse::Extent(extent)) => match extent {
            ShapeExtent::ClosestSide | ShapeExtent::Contain => {
                abs_vector_to_corner(gradient_box, center, f32::min).to_size()
            },
            ShapeExtent::FarthestSide => {
                abs_vector_to_corner(gradient_box, center, f32::max).to_size()
            },
            ShapeExtent::ClosestCorner => {
                abs_vector_to_corner(gradient_box, center, f32::min).to_size() *
                    (std::f32::consts::FRAC_1_SQRT_2 * 2.0)
            },
            ShapeExtent::FarthestCorner | ShapeExtent::Cover => {
                abs_vector_to_corner(gradient_box, center, f32::max).to_size() *
                    (std::f32::consts::FRAC_1_SQRT_2 * 2.0)
            },
        },
    };

    /// Returns the distance to the nearest or farthest sides in the respective dimension,
    /// depending on `select`.
    fn abs_vector_to_corner(
        gradient_box: units::LayoutSize,
        center: units::LayoutPoint,
        select: impl Fn(f32, f32) -> f32,
    ) -> units::LayoutVector2D {
        let left = center.x.abs();
        let top = center.y.abs();
        let right = (gradient_box.width - center.x).abs();
        let bottom = (gradient_box.height - center.y).abs();
        units::LayoutVector2D::new(select(left, right), select(top, bottom))
    }

    // “The gradient line’s starting point is at the center of the gradient,
    //  and it extends toward the right, with the ending point on the point
    //  where the gradient line intersects the ending shape.”
    let gradient_line_length = radii.width;

    let extend_mode = if flags.contains(GradientFlags::REPEATING) {
        wr::ExtendMode::Repeat
    } else {
        wr::ExtendMode::Clamp
    };

    let mut color_stops =
        gradient_items_to_color_stops(style, items, Au::from_f32_px(gradient_line_length));
    let stops = create_webrender_stops(&mut color_stops, color_interpolation_method, extend_mode);

    WebRenderGradient::Radial(builder.wr().create_radial_gradient(
        center,
        radii,
        stops,
        extend_mode,
    ))
}

/// <https://drafts.csswg.org/css-images-4/#conic-gradients>
#[expect(clippy::too_many_arguments)]
fn build_conic(
    style: &ComputedValues,
    angle: Angle,
    center: &Position,
    color_interpolation_method: &ColorInterpolationMethod,
    items: &[GradientItem<Color, AngleOrPercentage>],
    flags: GradientFlags,
    gradient_box: Size2D<f32, LayoutPixel>,
    builder: &mut super::DisplayListBuilder<'_>,
) -> WebRenderGradient {
    let center = units::LayoutPoint::new(
        center
            .horizontal
            .to_used_value(Au::from_f32_px(gradient_box.width))
            .to_f32_px(),
        center
            .vertical
            .to_used_value(Au::from_f32_px(gradient_box.height))
            .to_f32_px(),
    );

    let extend_mode = if flags.contains(GradientFlags::REPEATING) {
        wr::ExtendMode::Repeat
    } else {
        wr::ExtendMode::Clamp
    };

    let mut color_stops = conic_gradient_items_to_color_stops(style, items);
    let stops = create_webrender_stops(&mut color_stops, color_interpolation_method, extend_mode);

    WebRenderGradient::Conic(builder.wr().create_conic_gradient(
        center,
        angle.radians(),
        stops,
        extend_mode,
    ))
}

fn conic_gradient_items_to_color_stops(
    style: &ComputedValues,
    items: &[GradientItem<Color, AngleOrPercentage>],
) -> Vec<ColorStop<AbsoluteColor, f32>> {
    // Remove color transititon hints, which are not supported yet.
    // https://drafts.csswg.org/css-images-4/#color-transition-hint
    //
    // This gives an approximation of the gradient that might be visibly wrong,
    // but maybe better than not parsing that value at all?
    // It’s debatble whether that’s better or worse
    // than not parsing and allowing authors to set a fallback.
    // Either way, the best outcome is to add support.
    // Gecko does so by approximating the non-linear interpolation
    // by up to 10 piece-wise linear segments (9 intermediate color stops)
    items
        .iter()
        .filter_map(|item| {
            match item {
                GradientItem::SimpleColorStop(color) => Some(ColorStop {
                    color: style.resolve_color(color),
                    position: None,
                }),
                GradientItem::ComplexColorStop { color, position } => Some(ColorStop {
                    color: style.resolve_color(color),
                    position: match position {
                        AngleOrPercentage::Percentage(percentage) => Some(percentage.0),
                        AngleOrPercentage::Angle(angle) => Some(angle.degrees() / 360.),
                    },
                }),
                // FIXME: approximate like in:
                // https://searchfox.org/mozilla-central/rev/f98dad153b59a985efd4505912588d4651033395/layout/painting/nsCSSRenderingGradients.cpp#315-391
                GradientItem::InterpolationHint(_) => None,
            }
        })
        .collect()
}

fn gradient_items_to_color_stops(
    style: &ComputedValues,
    items: &[GradientItem<Color, LengthPercentage>],
    gradient_line_length: Au,
) -> Vec<ColorStop<AbsoluteColor, f32>> {
    // Remove color transititon hints, which are not supported yet.
    // https://drafts.csswg.org/css-images-4/#color-transition-hint
    //
    // This gives an approximation of the gradient that might be visibly wrong,
    // but maybe better than not parsing that value at all?
    // It’s debatble whether that’s better or worse
    // than not parsing and allowing authors to set a fallback.
    // Either way, the best outcome is to add support.
    // Gecko does so by approximating the non-linear interpolation
    // by up to 10 piece-wise linear segments (9 intermediate color stops)
    items
        .iter()
        .filter_map(|item| {
            match item {
                GradientItem::SimpleColorStop(color) => Some(ColorStop {
                    color: style.resolve_color(color),
                    position: None,
                }),
                GradientItem::ComplexColorStop { color, position } => Some(ColorStop {
                    color: style.resolve_color(color),
                    position: Some(if gradient_line_length.is_zero() {
                        0.
                    } else {
                        position.to_used_value(gradient_line_length).to_f32_px() /
                            gradient_line_length.to_f32_px()
                    }),
                }),
                // FIXME: approximate like in:
                // https://searchfox.org/mozilla-central/rev/f98dad153b59a985efd4505912588d4651033395/layout/painting/nsCSSRenderingGradients.cpp#315-391
                GradientItem::InterpolationHint(_) => None,
            }
        })
        .collect()
}

/// Maximum stops per WebRender gradient so `2 + gpu_gradient_stops_blocks(n)`
/// never exceeds WebRender's `MAX_VERTEX_TEXTURE_WIDTH` (1024 f32 blocks):
/// at `n = 720`, `2 + (1 + 720 + 156 + 145) = 1024`; at `n = 721`, `1025 > 1024`.
const MAX_WEBRENDER_GRADIENT_STOPS: usize = 720;
const WEBRENDER_MAX_GRADIENT_GPU_BLOCKS: usize = 1024;
const GRADIENT_STOP_OFFSET_EPS: f32 = 1e-6;
const GRADIENT_STOP_COLOR_EPS: f32 = 1e-5;

/// Computes WebRender's f32 GPU buffer block count (`2 + gpu_gradient_stops_blocks(num_stops)`).
fn webrender_gradient_gpu_blocks(num_stops: usize) -> usize {
    let header_blocks = 1;
    let color_blocks = num_stops;
    let mut num_blocks_for_level = 1;
    let mut offset_blocks = 1;
    while offset_blocks * 4 < num_stops {
        num_blocks_for_level *= 5;
        offset_blocks += num_blocks_for_level;
    }
    let num_blocks_for_last_level = num_blocks_for_level.min(num_stops / 5 + 1);
    offset_blocks -= num_blocks_for_level;
    offset_blocks += num_blocks_for_last_level;
    2 + header_blocks + color_blocks + offset_blocks
}

fn gradient_colors_close(a: wr::ColorF, b: wr::ColorF) -> bool {
    (a.r - b.r).abs() <= GRADIENT_STOP_COLOR_EPS &&
        (a.g - b.g).abs() <= GRADIENT_STOP_COLOR_EPS &&
        (a.b - b.b).abs() <= GRADIENT_STOP_COLOR_EPS &&
        (a.a - b.a).abs() <= GRADIENT_STOP_COLOR_EPS
}

/// Caps gradient stops to `MAX_WEBRENDER_GRADIENT_STOPS` while preserving the first/last
/// stops and hard-stop discontinuities via uniform resampling inside continuous runs.
fn cap_webrender_gradient_stops(stops: Vec<wr::GradientStop>) -> Vec<wr::GradientStop> {
    cap_webrender_gradient_stops_with_limit(stops, MAX_WEBRENDER_GRADIENT_STOPS)
}

fn cap_webrender_gradient_stops_with_limit(
    stops: Vec<wr::GradientStop>,
    max_stops: usize,
) -> Vec<wr::GradientStop> {
    if stops.len() <= max_stops || max_stops < 2 {
        return stops;
    }

    // Drop exact/near-identical redundant stops emitted at segment boundaries while keeping
    // any hard-stop transitions where color changes at the same offset.
    let mut compact: Vec<wr::GradientStop> = Vec::with_capacity(stops.len());
    for stop in stops {
        if let Some(prev) = compact.last() {
            if (stop.offset - prev.offset).abs() <= GRADIENT_STOP_OFFSET_EPS &&
                gradient_colors_close(stop.color, prev.color)
            {
                continue;
            }
        }
        compact.push(stop);
    }

    if compact.len() <= max_stops {
        debug_assert!(webrender_gradient_gpu_blocks(compact.len()) <= WEBRENDER_MAX_GRADIENT_GPU_BLOCKS);
        return compact;
    }

    // Partition into continuous runs split at hard-stop discontinuities.
    let mut runs: Vec<&[wr::GradientStop]> = Vec::new();
    let mut run_start = 0;
    for i in 1..compact.len() {
        if (compact[i].offset - compact[i - 1].offset).abs() <= GRADIENT_STOP_OFFSET_EPS {
            runs.push(&compact[run_start..i]);
            run_start = i;
        }
    }
    runs.push(&compact[run_start..]);

    let total_anchors: usize = runs.iter().map(|run| run.len().min(2)).sum();
    if total_anchors > max_stops {
        let mut anchors = Vec::with_capacity(total_anchors);
        for run in &runs {
            anchors.push(run[0]);
            if run.len() >= 2 {
                anchors.push(run[run.len() - 1]);
            }
        }
        let interior_budget = max_stops - 2;
        let interior_count = anchors.len() - 2;
        let mut result = Vec::with_capacity(max_stops);
        result.push(anchors[0]);
        for j in 0..interior_budget {
            let idx = 1 + (j * interior_count + interior_count / 2) / interior_budget;
            result.push(anchors[idx]);
        }
        result.push(anchors[anchors.len() - 1]);
        debug_assert!(webrender_gradient_gpu_blocks(result.len()) <= WEBRENDER_MAX_GRADIENT_GPU_BLOCKS);
        return result;
    }

    let remaining_budget = max_stops - total_anchors;
    let total_interior: usize = runs.iter().map(|run| run.len().saturating_sub(2)).sum();
    let mut quotas = vec![0usize; runs.len()];
    if remaining_budget > 0 && total_interior > 0 {
        let mut assigned = 0usize;
        for (i, run) in runs.iter().enumerate() {
            let cap = run.len().saturating_sub(2);
            quotas[i] = (remaining_budget * cap) / total_interior;
            assigned += quotas[i];
        }
        let mut leftover = remaining_budget.saturating_sub(assigned);
        if leftover > 0 {
            let mut order: Vec<(usize, usize)> = runs
                .iter()
                .enumerate()
                .filter_map(|(i, run)| {
                    let cap = run.len().saturating_sub(2);
                    (quotas[i] < cap).then_some((i, (remaining_budget * cap) % total_interior))
                })
                .collect();
            order.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            for (i, _) in order {
                if leftover == 0 {
                    break;
                }
                quotas[i] += 1;
                leftover -= 1;
            }
        }
    }

    let mut result = Vec::with_capacity(max_stops.min(compact.len()));
    for (i, run) in runs.iter().enumerate() {
        result.push(run[0]);
        let interior_count = run.len().saturating_sub(2);
        let k = quotas[i];
        for j in 0..k {
            let idx = 1 + (j * interior_count + interior_count / 2) / k;
            result.push(run[idx]);
        }
        if run.len() >= 2 {
            result.push(run[run.len() - 1]);
        }
    }

    debug_assert!(webrender_gradient_gpu_blocks(result.len()) <= WEBRENDER_MAX_GRADIENT_GPU_BLOCKS);
    result
}

fn create_webrender_stops(
    stops: &mut [ColorStop<AbsoluteColor, f32>],
    interpolation_method: &ColorInterpolationMethod,
    extend_mode: ExtendMode,
) -> Vec<wr::GradientStop> {
    let stops = fixup_stops(stops);
    let webrender_stops = if interpolation_method.space != ColorSpace::Srgb {
        interpolate_gradient_stop_colors(&stops, interpolation_method, extend_mode)
    } else {
        stops
            .iter()
            .map(|stop| wr::GradientStop {
                color: super::rgba(stop.color),
                offset: stop.position,
            })
            .collect()
    };
    cap_webrender_gradient_stops(webrender_stops)
}

#[derive(Clone, Copy)]
struct UsedColorStop {
    color: AbsoluteColor,
    position: f32,
}

/// <https://drafts.csswg.org/css-images-4/#color-stop-fixup>
fn fixup_stops(stops: &mut [ColorStop<AbsoluteColor, f32>]) -> Vec<UsedColorStop> {
    assert!(!stops.is_empty());

    // https://drafts.csswg.org/css-images-4/#color-stop-fixup
    if let first_position @ None = &mut stops.first_mut().unwrap().position {
        *first_position = Some(0.);
    }
    if let last_position @ None = &mut stops.last_mut().unwrap().position {
        *last_position = Some(1.);
    }

    let mut iter = stops.iter_mut();
    let mut max_so_far = iter.next().unwrap().position.unwrap();
    for stop in iter {
        if let Some(position) = &mut stop.position {
            if *position < max_so_far {
                *position = max_so_far
            } else {
                max_so_far = *position
            }
        }
    }

    let mut used_color_stops = Vec::with_capacity(stops.len());
    let mut iter = stops.iter().enumerate();
    let (_, first) = iter.next().unwrap();
    let first_stop_position = first.position.unwrap();
    used_color_stops.push(UsedColorStop {
        position: first_stop_position,
        color: first.color,
    });
    if stops.len() == 1 {
        used_color_stops.push(used_color_stops[0]);
    }

    let mut last_positioned_stop_index = 0;
    let mut last_positioned_stop_position = first_stop_position;
    for (i, stop) in iter {
        if let Some(position) = stop.position {
            let step_count = i - last_positioned_stop_index;
            if step_count > 1 {
                let step = (position - last_positioned_stop_position) / step_count as f32;
                for j in 1..step_count {
                    let color = stops[last_positioned_stop_index + j].color;
                    let position = last_positioned_stop_position + j as f32 * step;
                    used_color_stops.push(UsedColorStop { position, color })
                }
            }
            last_positioned_stop_index = i;
            last_positioned_stop_position = position;
            used_color_stops.push(UsedColorStop {
                position,
                color: stop.color,
            })
        }
    }

    used_color_stops
}

/// This is a port of Gecko's WrColorStopInterpolator:
///
/// See
/// <https://searchfox.org/firefox-main/rev/4b851f6b592ecf1112ee47dd25e8de28c892ad67/layout/painting/nsCSSRenderingGradients.cpp#1200>
fn interpolate_gradient_stop_colors(
    stops: &[UsedColorStop],
    interpolation_method: &ColorInterpolationMethod,
    extend_mode: wr::ExtendMode,
) -> Vec<wr::GradientStop> {
    if stops.is_empty() {
        return Vec::new();
    }

    // This could be made tunable, but at 1.0/128 the error is largely
    // irrelevant, as WebRender re-encodes it to 128 pairs of stops.
    //
    // Note that we don't attempt to place the positions of these stops
    // precisely at intervals, we just add this many extra stops across the
    // range where it is convenient.
    const FULL_RANGE_EXTRA_STOPS: usize = 128;

    // This indicates that we want to extend the end position on the last stop,
    // which only matters if this is a CSS non-repeating gradient with
    // StyleHueInterpolationMethod::Longer (only valid for hsl/hwb/lch/oklch).
    //
    // For the specific case of longer hue interpolation on a CSS non-repeating
    // gradient, we have to pretend there is another stop at position=1.0 that
    // duplicates the last stop, this is probably only used for things like a
    // color wheel. No such problem for SVG as it doesn't have that complexity.
    let extend = extend_mode == wr::ExtendMode::Clamp &&
        interpolation_method.hue == HueInterpolationMethod::Longer;
    let extend_ends = extend || stops.len() == 1;
    let extend_start = extend_ends && stops[0].position > 0.0;
    let extend_end = extend_ends && stops[stops.len() - 1].position < 1.0;

    // We always emit at least two stops (start and end) for each input stop,
    // which avoids ambiguity with incomplete oklch/lch/hsv/hsb color stops for
    // the last stop pair, where the last color stop can't be interpreted on its
    // own because it actually depends on the previous stop.
    let mut output = Vec::with_capacity(stops.len() * 2 + FULL_RANGE_EXTRA_STOPS);

    let mut emit_segment = |start: &UsedColorStop,
                            end: &UsedColorStop,
                            start_position: f32,
                            end_position: f32,
                            forced_extra_stops: Option<u32>| {
        let end_position = if start_position.is_finite() && end_position.is_finite() {
            end_position.max(start_position)
        } else {
            start_position
        };
        let extra_stops = match forced_extra_stops {
            Some(count) => count.max(1),
            None => {
                let raw_delta = end_position - start_position;
                let delta = if raw_delta.is_finite() {
                    raw_delta.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                ((delta * FULL_RANGE_EXTRA_STOPS as f32).floor() as u32)
                    .clamp(1, FULL_RANGE_EXTRA_STOPS as u32)
            },
        };

        let step = 1.0 / (extra_stops as f32);
        for extra_stop in 0..=extra_stops {
            let progress = if extra_stop == extra_stops {
                1.0
            } else {
                (extra_stop as f32) * step
            };
            let position = start_position + progress * (end_position - start_position);

            let color = mix_many(
                *interpolation_method,
                [
                    ColorMixItem::new(start.color, 1.0 - progress),
                    ColorMixItem::new(end.color, progress),
                ],
                ColorMixFlags::empty(),
            );

            output.push(wr::GradientStop {
                color: super::rgba(color),
                offset: position,
            });
        }
    };

    if extend_start {
        let first = &stops[0];
        emit_segment(first, first, 0.0, first.position, Some(1));
    }

    for pair in stops.windows(2) {
        let start = &pair[0];
        let end = &pair[1];
        emit_segment(start, end, start.position, end.position, None);
    }

    if extend_end {
        let last = &stops[stops.len() - 1];
        emit_segment(last, last, last.position, 1.0, Some(1));
    }

    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_webrender_gradient_gpu_blocks_bound() {
        for n in 0..=MAX_WEBRENDER_GRADIENT_STOPS {
            assert!(
                webrender_gradient_gpu_blocks(n) <= WEBRENDER_MAX_GRADIENT_GPU_BLOCKS,
                "stop count {n} exceeded 1024 blocks: {}",
                webrender_gradient_gpu_blocks(n),
            );
        }
        assert_eq!(
            webrender_gradient_gpu_blocks(MAX_WEBRENDER_GRADIENT_STOPS),
            WEBRENDER_MAX_GRADIENT_GPU_BLOCKS,
        );
        assert!(
            webrender_gradient_gpu_blocks(MAX_WEBRENDER_GRADIENT_STOPS + 1) >
                WEBRENDER_MAX_GRADIENT_GPU_BLOCKS,
        );
    }

    #[test]
    fn test_interpolate_oklab_uses_segment_delta() {
        let c1 = AbsoluteColor::srgb_legacy(255, 0, 0, 1.0);
        let c2 = AbsoluteColor::srgb_legacy(0, 0, 255, 1.0);
        let method = ColorInterpolationMethod::oklab();

        // A short segment near the end (`0.95..1.0`, delta = 0.05) should generate
        // `floor(0.05 * 128) = 6` extra steps (7 stops), not `floor(1.0 * 128) = 128`.
        let short_stops = [
            UsedColorStop {
                color: c1,
                position: 0.95,
            },
            UsedColorStop {
                color: c2,
                position: 1.0,
            },
        ];
        let short_out = interpolate_gradient_stop_colors(&short_stops, &method, ExtendMode::Clamp);
        assert_eq!(short_out.len(), 7);
        assert!((short_out.first().unwrap().offset - 0.95).abs() < 1e-6);
        assert!((short_out.last().unwrap().offset - 1.0).abs() < 1e-6);

        // Hard stop / degenerate (`0.5..0.5`) should preserve exact 2-stop transition.
        let hard_stops = [
            UsedColorStop {
                color: c1,
                position: 0.5,
            },
            UsedColorStop {
                color: c2,
                position: 0.5,
            },
        ];
        let hard_out = interpolate_gradient_stop_colors(&hard_stops, &method, ExtendMode::Clamp);
        assert_eq!(hard_out.len(), 2);
        assert!((hard_out[0].offset - 0.5).abs() < 1e-6);
        assert!((hard_out[1].offset - 0.5).abs() < 1e-6);
        assert!(hard_out[0].color.r > 0.9 && hard_out[1].color.b > 0.9);
    }

    #[test]
    fn test_longer_hue_boundary_handling() {
        let method = ColorInterpolationMethod {
            space: ColorSpace::Oklch,
            hue: HueInterpolationMethod::Longer,
        };
        let c1 = AbsoluteColor::srgb_legacy(255, 0, 0, 1.0);
        let c2 = AbsoluteColor::srgb_legacy(0, 255, 0, 1.0);

        // Already covering `0.0..=1.0`: should not emit redundant extension segments.
        let full = interpolate_gradient_stop_colors(
            &[
                UsedColorStop {
                    color: c1,
                    position: 0.0,
                },
                UsedColorStop {
                    color: c2,
                    position: 1.0,
                },
            ],
            &method,
            ExtendMode::Clamp,
        );
        assert_eq!(full.len(), 129);
        assert!((full.first().unwrap().offset - 0.0).abs() < 1e-6);
        assert!((full.last().unwrap().offset - 1.0).abs() < 1e-6);

        // Inset range `0.25..0.75`: should extend flat ends to `0.0` and `1.0`.
        let inset = interpolate_gradient_stop_colors(
            &[
                UsedColorStop {
                    color: c1,
                    position: 0.25,
                },
                UsedColorStop {
                    color: c2,
                    position: 0.75,
                },
            ],
            &method,
            ExtendMode::Clamp,
        );
        assert!((inset.first().unwrap().offset - 0.0).abs() < 1e-6);
        assert!((inset.last().unwrap().offset - 1.0).abs() < 1e-6);
        assert!(inset.len() < 80);
    }

    #[test]
    fn test_cap_preserves_endpoints_and_hard_stops() {
        let mut stops = Vec::new();
        for i in 0..500 {
            let t = (i as f32 / 499.0) * 0.4;
            stops.push(wr::GradientStop {
                color: wr::ColorF::new(t, 0.2, 0.3, 1.0),
                offset: t,
            });
        }
        // Hard stop discontinuity at 0.4: green-ish jump to blue-ish.
        stops.push(wr::GradientStop {
            color: wr::ColorF::new(0.0, 1.0, 0.0, 1.0),
            offset: 0.4,
        });
        for i in 1..500 {
            let t = 0.4 + (i as f32 / 499.0) * 0.6;
            stops.push(wr::GradientStop {
                color: wr::ColorF::new(0.0, 0.5, t, 1.0),
                offset: t,
            });
        }

        let capped = cap_webrender_gradient_stops(stops);
        assert!(capped.len() <= MAX_WEBRENDER_GRADIENT_STOPS);
        assert!(webrender_gradient_gpu_blocks(capped.len()) <= WEBRENDER_MAX_GRADIENT_GPU_BLOCKS);
        assert!((capped.first().unwrap().offset - 0.0).abs() < 1e-6);
        assert!((capped.last().unwrap().offset - 1.0).abs() < 1e-6);
        assert!(gradient_colors_close(
            capped.last().unwrap().color,
            wr::ColorF::new(0.0, 0.5, 1.0, 1.0),
        ));

        let hard_idx = capped
            .windows(2)
            .position(|w| (w[0].offset - w[1].offset).abs() <= GRADIENT_STOP_OFFSET_EPS)
            .expect("hard stop discontinuity must be preserved");
        assert!((capped[hard_idx].offset - 0.4).abs() < 1e-6);
        assert!(gradient_colors_close(
            capped[hard_idx].color,
            wr::ColorF::new(0.4, 0.2, 0.3, 1.0),
        ));
        assert!(gradient_colors_close(
            capped[hard_idx + 1].color,
            wr::ColorF::new(0.0, 1.0, 0.0, 1.0),
        ));

        // Pathological case: > 1000 hard-stop pairs still obeys WebRender's 1024-block limit.
        let mut hard_many = Vec::new();
        for i in 0..800 {
            let offset = i as f32 / 800.0;
            hard_many.push(wr::GradientStop {
                color: wr::ColorF::new(1.0, 0.0, 0.0, 1.0),
                offset,
            });
            hard_many.push(wr::GradientStop {
                color: wr::ColorF::new(0.0, 0.0, 1.0, 1.0),
                offset,
            });
        }
        let capped_many = cap_webrender_gradient_stops(hard_many);
        assert!(capped_many.len() <= MAX_WEBRENDER_GRADIENT_STOPS);
        assert!(
            webrender_gradient_gpu_blocks(capped_many.len()) <= WEBRENDER_MAX_GRADIENT_GPU_BLOCKS,
        );
    }

    #[test]
    fn test_create_webrender_stops_multistop_oklab_within_gpu_limit() {
        let method = ColorInterpolationMethod::oklab();
        let mut input: Vec<ColorStop<AbsoluteColor, f32>> = (0..100)
            .map(|i| {
                let t = i as f32 / 99.0;
                ColorStop {
                    color: AbsoluteColor::srgb_legacy((t * 255.0) as u8, 128, 255 - (t * 255.0) as u8, 1.0),
                    position: Some(t),
                }
            })
            .collect();

        let result = create_webrender_stops(&mut input, &method, ExtendMode::Clamp);
        assert!(result.len() <= MAX_WEBRENDER_GRADIENT_STOPS);
        assert!(webrender_gradient_gpu_blocks(result.len()) <= WEBRENDER_MAX_GRADIENT_GPU_BLOCKS);
        assert!((result.first().unwrap().offset - 0.0).abs() < 1e-6);
        assert!((result.last().unwrap().offset - 1.0).abs() < 1e-6);
        for pair in result.windows(2) {
            assert!(pair[0].offset <= pair[1].offset + 1e-6);
        }
    }
}
