/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use euclid::default::{Point2D, Rect, Size2D, Transform2D, Vector2D};
use malloc_size_of::MallocSizeOfOps;
use paint_api::CrossProcessPaintApi;
use pixels::{Snapshot, SnapshotAlphaMode, SnapshotPixelFormat};
use profile_traits::mem::Report;
use servo_base::Epoch;
use servo_canvas_traits::canvas::*;
use webrender_api::ImageKey;

use crate::backend::GenericDrawTarget;

// Asserts on WR texture cache update for zero sized image with raw data.
// https://github.com/servo/webrender/blob/main/webrender/src/texture_cache.rs#L1475
const MIN_WR_IMAGE_SIZE: Size2D<u64> = Size2D::new(1, 1);

#[derive(Clone, Copy)]
pub(crate) enum Filter {
    Bilinear,
    Nearest,
}

pub(crate) struct CanvasData<DrawTarget: GenericDrawTarget> {
    draw_target: DrawTarget,
    paint_api: CrossProcessPaintApi,
    image_key: Option<ImageKey>,
    current_filter: Vec<CanvasFilterOp>,
}

impl<DrawTarget: GenericDrawTarget> CanvasData<DrawTarget> {
    pub(crate) fn new(
        size: Size2D<u64>,
        paint_api: CrossProcessPaintApi,
    ) -> CanvasData<DrawTarget> {
        CanvasData {
            draw_target: DrawTarget::new(size.max(MIN_WR_IMAGE_SIZE).cast()),
            paint_api,
            image_key: None,
            current_filter: Vec::new(),
        }
    }

    pub(crate) fn set_filter(&mut self, filter: Vec<CanvasFilterOp>) {
        self.current_filter = filter;
    }

    pub(crate) fn set_image_key(&mut self, image_key: ImageKey) {
        let (descriptor, data) = self.draw_target.image_descriptor_and_serializable_data();
        self.paint_api.add_image(image_key, descriptor, data, false);

        if let Some(old_image_key) = self.image_key.replace(image_key) {
            self.paint_api.delete_image(old_image_key);
        }
    }

    /// Returns memory-usage reports for a canvas.
    ///
    /// Called once for each canvas during memory reporting.
    pub(crate) fn collect_memory_report(
        &self,
        canvas_id: CanvasId,
        ops: &mut MallocSizeOfOps,
    ) -> Vec<Report> {
        let dimensions = self.draw_target.get_size();
        let canvas_info_string = format!(
            "canvas(id={}, {}x{})",
            canvas_id.0, dimensions.width, dimensions.height
        );
        self.draw_target
            .canvas_store_sizes(ops)
            .unwrap_or_default()
            .into_iter()
            .map(|canvas_store_type| Report {
                path: profile_traits::path!["canvas", canvas_info_string, canvas_store_type.name],
                kind: canvas_store_type.kind,
                size: canvas_store_type.size,
            })
            .collect()
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn draw_image(
        &mut self,
        snapshot: Snapshot,
        dest_rect: Rect<f64>,
        source_rect: Rect<f64>,
        smoothing_enabled: bool,
        shadow_options: ShadowOptions,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        // We round up the floating pixel values to draw the pixels
        let source_rect = source_rect.ceil();
        // It discards the extra pixels (if any) that won't be painted
        let snapshot = if Rect::from_size(snapshot.size().to_f64()).contains_rect(&source_rect) {
            snapshot.get_rect(source_rect.to_u32())
        } else {
            snapshot
        };

        let writer = |draw_target: &mut DrawTarget,
                      transform: Transform2D<f64>,
                      composition_options: CompositionOptions| {
            write_image::<DrawTarget>(
                draw_target,
                snapshot,
                dest_rect,
                smoothing_enabled,
                composition_options,
                transform,
            );
        };

        if !self.current_filter.is_empty() || shadow_options.need_to_draw_shadow() {
            let rect = Rect::new(
                Point2D::new(dest_rect.origin.x as f32, dest_rect.origin.y as f32),
                Size2D::new(dest_rect.size.width as f32, dest_rect.size.height as f32),
            );

            self.draw_with_filter_and_shadow(
                &rect,
                shadow_options,
                composition_options,
                transform,
                writer,
            );
        } else {
            writer(&mut self.draw_target, transform, composition_options);
        }
    }

    pub(crate) fn fill_text(
        &mut self,
        text_bounds: Rect<f64>,
        text_runs: Vec<TextRun>,
        fill_or_stroke_style: FillOrStrokeStyle,
        shadow_options: ShadowOptions,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        self.draw_target.cache_fonts(&text_runs);
        let bounds = text_bounds.cast::<f32>().inflate(4.0, 4.0);
        self.draw_styled(
            bounds,
            fill_or_stroke_style,
            shadow_options,
            composition_options,
            transform,
            |draw_target, style, composition_options, transform| {
                draw_target.fill_text(text_runs, style, composition_options, transform);
            },
        );
    }

    pub(crate) fn stroke_text(
        &mut self,
        text_bounds: Rect<f64>,
        text_runs: Vec<TextRun>,
        fill_or_stroke_style: FillOrStrokeStyle,
        line_options: LineOptions,
        shadow_options: ShadowOptions,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        self.draw_target.cache_fonts(&text_runs);
        let pad = stroke_shadow_margin(&line_options) + 2.0;
        let bounds = text_bounds.cast::<f32>().inflate(pad, pad);
        self.draw_styled(
            bounds,
            fill_or_stroke_style,
            shadow_options,
            composition_options,
            transform,
            |draw_target, style, composition_options, transform| {
                draw_target.stroke_text(
                    text_runs,
                    style,
                    line_options,
                    composition_options,
                    transform,
                );
            },
        );
    }

    pub(crate) fn fill_rect(
        &mut self,
        rect: &Rect<f32>,
        style: FillOrStrokeStyle,
        shadow_options: ShadowOptions,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        self.draw_styled(
            *rect,
            style,
            shadow_options,
            composition_options,
            transform,
            |draw_target, style, composition_options, transform| {
                draw_target.fill_rect(rect, style, composition_options, transform);
            },
        );
    }

    pub(crate) fn clear_rect(&mut self, rect: &Rect<f32>, transform: Transform2D<f64>) {
        self.draw_target.clear_rect(rect, transform);
    }

    pub(crate) fn stroke_rect(
        &mut self,
        rect: &Rect<f32>,
        style: FillOrStrokeStyle,
        line_options: LineOptions,
        shadow_options: ShadowOptions,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        let pad = (line_options.width as f32 * 0.75) + 2.0;
        self.draw_styled(
            rect.inflate(pad, pad),
            style,
            shadow_options,
            composition_options,
            transform,
            |draw_target, style, composition_options, transform| {
                draw_target.stroke_rect(rect, style, line_options, composition_options, transform);
            },
        );
    }

    pub(crate) fn fill_path(
        &mut self,
        path: &Path,
        fill_rule: FillRule,
        style: FillOrStrokeStyle,
        shadow_options: ShadowOptions,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        let bounds = path.bounding_box().cast::<f32>().inflate(1.0, 1.0);
        self.draw_styled(
            bounds,
            style,
            shadow_options,
            composition_options,
            transform,
            |draw_target, style, composition_options, transform| {
                draw_target.fill(path, fill_rule, style, composition_options, transform);
            },
        );
    }

    pub(crate) fn stroke_path(
        &mut self,
        path: &Path,
        style: FillOrStrokeStyle,
        line_options: LineOptions,
        shadow_options: ShadowOptions,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        let pad = stroke_shadow_margin(&line_options);
        let bounds = path.bounding_box().cast::<f32>().inflate(pad, pad);
        self.draw_styled(
            bounds,
            style,
            shadow_options,
            composition_options,
            transform,
            |draw_target, style, composition_options, transform| {
                draw_target.stroke(path, style, line_options, composition_options, transform);
            },
        );
    }

    pub(crate) fn clip_path(
        &mut self,
        path: &Path,
        fill_rule: FillRule,
        transform: Transform2D<f64>,
    ) {
        self.draw_target.push_clip(path, fill_rule, transform);
    }

    /// <https://html.spec.whatwg.org/multipage/#reset-the-rendering-context-to-its-default-state>
    pub(crate) fn recreate(&mut self, size: Option<Size2D<u64>>) {
        let size = size
            .unwrap_or_else(|| self.draw_target.get_size().to_u64())
            .max(MIN_WR_IMAGE_SIZE);

        // Step 1. Clear canvas's bitmap to transparent black.
        self.current_filter.clear();
        self.draw_target = self
            .draw_target
            .create_similar_draw_target(&Size2D::new(size.width, size.height).cast());

        self.update_image_rendering(None);
    }

    /// Update image in WebRender
    pub(crate) fn update_image_rendering(&mut self, canvas_epoch: Option<Epoch>) {
        let Some(image_key) = self.image_key else {
            return;
        };

        let (descriptor, data) = {
            let _span =
                profile_traits::trace_span!("image_descriptor_and_serializable_data").entered();
            self.draw_target.image_descriptor_and_serializable_data()
        };

        self.paint_api
            .update_image(image_key, descriptor, data, canvas_epoch);
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-putimagedata>
    pub(crate) fn put_image_data(&mut self, snapshot: Snapshot, rect: Rect<u32>) {
        assert_eq!(rect.size, snapshot.size());
        let source_surface = self
            .draw_target
            .create_source_surface_from_data(snapshot)
            .unwrap();
        self.draw_target.copy_surface(
            source_surface,
            Rect::from_size(rect.size.to_i32()),
            rect.origin.to_i32(),
        );
    }

    fn create_draw_target_for_shadow(&self, source_rect: &Rect<f32>) -> DrawTarget {
        self.draw_target.create_similar_draw_target(&Size2D::new(
            source_rect.size.width as i32,
            source_rect.size.height as i32,
        ))
    }

    fn draw_styled<F>(
        &mut self,
        bounds: Rect<f32>,
        style: FillOrStrokeStyle,
        shadow_options: ShadowOptions,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
        draw_fn: F,
    ) where
        F: FnOnce(&mut DrawTarget, FillOrStrokeStyle, CompositionOptions, Transform2D<f64>),
    {
        if style.is_zero_size_gradient() {
            return; // Paint nothing if gradient size is zero.
        }

        let bound_box = bounds.cast();
        if !self.current_filter.is_empty() || shadow_options.need_to_draw_shadow() {
            self.draw_with_filter_and_shadow(
                &bounds,
                shadow_options,
                composition_options,
                transform,
                |draw_target, shadow_transform, scratch_composition| {
                    Self::maybe_bound_draw_target_with_pattern(
                        draw_target,
                        style,
                        scratch_composition,
                        &bound_box,
                        shadow_transform,
                        |dt, bounded_style| {
                            draw_fn(dt, bounded_style, scratch_composition, shadow_transform);
                        },
                    );
                },
            );
        } else {
            Self::maybe_bound_draw_target_with_pattern(
                &mut self.draw_target,
                style,
                composition_options,
                &bound_box,
                transform,
                |dt, bounded_style| draw_fn(dt, bounded_style, composition_options, transform),
            );
        }
    }

    fn draw_with_filter_and_shadow<F>(
        &mut self,
        rect: &Rect<f32>,
        shadow_options: ShadowOptions,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
        draw_source: F,
    ) where
        F: FnOnce(&mut DrawTarget, Transform2D<f64>, CompositionOptions),
    {
        if self.current_filter.is_empty() {
            self.draw_with_shadow(rect, shadow_options, composition_options, transform, draw_source);
            return;
        }

        let raw_src_rect = transform.outer_transformed_rect(&rect.cast()).round_out();
        if raw_src_rect.size.width <= 0.0 || raw_src_rect.size.height <= 0.0 {
            return;
        }
        let filter_ops = self.current_filter.clone();
        let (filter_pad_x, filter_pad_y) = filter_expansion_padding(&filter_ops);
        let canvas_rect = Rect::from_size(self.draw_target.get_size().cast::<f64>());
        let shadow_pad = if shadow_options.need_to_draw_shadow()
            && shadow_options.blur > 0.0
            && shadow_options.blur.is_finite()
        {
            (shadow_options.blur * 1.5).ceil().min(4096.0)
        } else {
            0.0
        };
        let shadow_needed_rect = if shadow_options.need_to_draw_shadow() {
            canvas_rect
                .translate(-Vector2D::new(
                    shadow_options.offset_x,
                    shadow_options.offset_y,
                ))
                .inflate(shadow_pad, shadow_pad)
        } else {
            canvas_rect
        };
        let needed_rect = canvas_rect
            .union(&shadow_needed_rect)
            .inflate(filter_pad_x, filter_pad_y);
        let expanded_src = raw_src_rect.inflate(filter_pad_x, filter_pad_y);
        let Some(scratch_rect) = expanded_src.intersection(&needed_rect) else {
            return;
        };
        let scratch_rect = scratch_rect.round_out();
        if scratch_rect.size.width <= 0.0 || scratch_rect.size.height <= 0.0 {
            return;
        }

        let mut new_draw_target = self.create_draw_target_for_shadow(&scratch_rect.cast());
        let scratch_transform = transform
            .then(&Transform2D::identity().pre_translate(-scratch_rect.origin.to_vector()));
        let scratch_composition = CompositionOptions {
            alpha: if shadow_options.need_to_draw_shadow() {
                composition_options.alpha
            } else {
                1.0
            },
            composition_operation: CompositionOrBlending::Composition(CompositionStyle::SourceOver),
        };
        draw_source(&mut new_draw_target, scratch_transform, scratch_composition);

        let mut snapshot = new_draw_target.snapshot();
        apply_canvas_filters(&mut snapshot, &filter_ops);
        let Some(filtered_surface) = self.draw_target.create_source_surface_from_data(snapshot)
        else {
            return;
        };

        if shadow_options.need_to_draw_shadow() {
            self.draw_target.draw_surface_with_shadow(
                filtered_surface,
                &Point2D::new(scratch_rect.origin.x as f32, scratch_rect.origin.y as f32),
                shadow_options,
                composition_options,
            );
        } else {
            let src_rect = Rect::from_size(scratch_rect.size);
            self.draw_target.draw_surface(
                filtered_surface,
                scratch_rect,
                src_rect,
                Filter::Nearest,
                composition_options,
                Transform2D::identity(),
            );
        }
    }

    fn draw_with_shadow<F>(
        &mut self,
        rect: &Rect<f32>,
        shadow_options: ShadowOptions,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
        draw_shadow_source: F,
    ) where
        F: FnOnce(&mut DrawTarget, Transform2D<f64>, CompositionOptions),
    {
        let raw_src_rect = transform.outer_transformed_rect(&rect.cast()).round_out();
        if raw_src_rect.size.width <= 0.0 || raw_src_rect.size.height <= 0.0 {
            return;
        }
        let canvas_rect = Rect::from_size(self.draw_target.get_size().cast::<f64>());
        let blur_pad = if shadow_options.blur > 0.0 && shadow_options.blur.is_finite() {
            (shadow_options.blur * 1.5).ceil().min(4096.0)
        } else {
            0.0
        };
        let shadow_needed_rect = canvas_rect
            .translate(-Vector2D::new(
                shadow_options.offset_x,
                shadow_options.offset_y,
            ))
            .inflate(blur_pad, blur_pad);
        let needed_rect = canvas_rect.union(&shadow_needed_rect);
        let Some(shadow_src_rect) = raw_src_rect.intersection(&needed_rect) else {
            return;
        };
        let shadow_src_rect = shadow_src_rect.round_out();
        if shadow_src_rect.size.width <= 0.0 || shadow_src_rect.size.height <= 0.0 {
            return;
        }

        let mut new_draw_target = self.create_draw_target_for_shadow(&shadow_src_rect.cast());
        let shadow_transform = transform
            .then(&Transform2D::identity().pre_translate(-shadow_src_rect.origin.to_vector()));
        let scratch_composition = CompositionOptions {
            alpha: composition_options.alpha,
            composition_operation: CompositionOrBlending::Composition(CompositionStyle::SourceOver),
        };
        draw_shadow_source(&mut new_draw_target, shadow_transform, scratch_composition);
        self.draw_target.draw_surface_with_shadow(
            new_draw_target.surface(),
            &Point2D::new(
                shadow_src_rect.origin.x as f32,
                shadow_src_rect.origin.y as f32,
            ),
            shadow_options,
            composition_options,
        );
    }

    /// Push a clip to the draw target to respect the non-repeating bound (either x, y, or both)
    /// of the given pattern.
    fn maybe_bound_draw_target_with_pattern<F>(
        draw_target: &mut DrawTarget,
        style: FillOrStrokeStyle,
        composition_options: CompositionOptions,
        path_bound_box: &Rect<f64>,
        transform: Transform2D<f64>,
        draw_shape: F,
    ) where
        F: FnOnce(&mut DrawTarget, FillOrStrokeStyle),
    {
        let x_bound = style.x_bound();
        let y_bound = style.y_bound();
        // Clear operations are also unbounded.
        if matches!(
            composition_options.composition_operation,
            CompositionOrBlending::Composition(CompositionStyle::Clear)
        ) || (x_bound.is_none() && y_bound.is_none())
        {
            draw_shape(draw_target, style);
            return;
        }
        let rect = Rect::from_size(Size2D::new(
            x_bound.unwrap_or(path_bound_box.size.width.ceil() as u32),
            y_bound.unwrap_or(path_bound_box.size.height.ceil() as u32),
        ))
        .cast();
        let rect = transform.outer_transformed_rect(&rect);
        draw_target.push_clip_rect(&rect.cast());
        draw_shape(draw_target, style);
        draw_target.pop_clip();
    }

    /// It reads image data from the canvas
    /// canvas_size: The size of the canvas we're reading from
    /// read_rect: The area of the canvas we want to read from
    #[servo_tracing::instrument(skip_all)]
    pub(crate) fn read_pixels(&mut self, read_rect: Option<Rect<u32>>) -> Snapshot {
        let canvas_size = self.draw_target.get_size().cast();

        if let Some(read_rect) = read_rect {
            let canvas_rect = Rect::from_size(canvas_size);
            if canvas_rect
                .intersection(&read_rect)
                .is_none_or(|rect| rect.is_empty())
            {
                Snapshot::empty()
            } else if read_rect == canvas_rect {
                self.draw_target.snapshot()
            } else {
                self.draw_target.snapshot().get_rect(read_rect)
            }
        } else {
            self.draw_target.snapshot()
        }
    }

    pub(crate) fn pop_clips(&mut self, clips: usize) {
        for _ in 0..clips {
            self.draw_target.pop_clip();
        }
    }
}

impl<D: GenericDrawTarget> Drop for CanvasData<D> {
    fn drop(&mut self) {
        if let Some(image_key) = self.image_key {
            self.paint_api.delete_image(image_key);
        }
    }
}

/// It writes an image to the destination target
/// draw_target: the destination target where the image_data will be copied
/// image_data: Pixel information of the image to be written. It takes RGBA8
/// image_size: The size of the image to be written
/// dest_rect: Area of the destination target where the pixels will be copied
/// smoothing_enabled: It determines if smoothing is applied to the image result
/// premultiply: Determines whenever the image data should be premultiplied or not
fn write_image<DrawTarget: GenericDrawTarget>(
    draw_target: &mut DrawTarget,
    snapshot: Snapshot,
    dest_rect: Rect<f64>,
    smoothing_enabled: bool,
    composition_options: CompositionOptions,
    transform: Transform2D<f64>,
) {
    if snapshot.size().is_empty() {
        return;
    }

    let image_rect = Rect::new(Point2D::zero(), snapshot.size().cast());

    // From spec https://html.spec.whatwg.org/multipage/#dom-context-2d-drawimage
    // When scaling up, if the imageSmoothingEnabled attribute is set to true, the user agent should attempt
    // to apply a smoothing algorithm to the image data when it is scaled.
    // Otherwise, the image must be rendered using nearest-neighbor interpolation.
    let filter = if smoothing_enabled {
        Filter::Bilinear
    } else {
        Filter::Nearest
    };

    let source_surface = draw_target
        .create_source_surface_from_data(snapshot)
        .unwrap();

    draw_target.draw_surface(
        source_surface,
        dest_rect,
        image_rect,
        filter,
        composition_options,
        transform,
    );
}

fn stroke_shadow_margin(line_options: &LineOptions) -> f32 {
    let base = line_options.width * 0.75;
    let miter = match line_options.join_style {
        LineJoinStyle::Miter => {
            line_options.width * 0.5 * line_options.miter_limit.clamp(1.0, 16.0)
        },
        _ => base,
    };
    base.max(miter) as f32 + 2.0
}

fn filter_expansion_padding(ops: &[CanvasFilterOp]) -> (f64, f64) {
    let mut pad_x = 0.0_f64;
    let mut pad_y = 0.0_f64;
    for op in ops {
        match *op {
            CanvasFilterOp::Blur(sigma) if sigma.is_finite() && sigma > 0.0 => {
                let p = (sigma as f64 * 3.0).ceil().min(256.0);
                pad_x += p;
                pad_y += p;
            },
            CanvasFilterOp::DropShadow {
                offset_x,
                offset_y,
                blur,
                ..
            } => {
                let bp = if blur.is_finite() && blur > 0.0 {
                    (blur as f64 * 3.0).ceil().min(256.0)
                } else {
                    0.0
                };
                pad_x += offset_x.abs() as f64 + bp;
                pad_y += offset_y.abs() as f64 + bp;
            },
            _ => {},
        }
    }
    (pad_x.min(512.0), pad_y.min(512.0))
}

fn apply_canvas_filters(snapshot: &mut Snapshot, ops: &[CanvasFilterOp]) {
    if ops.is_empty() {
        return;
    }
    let width = snapshot.size().width as usize;
    let height = snapshot.size().height as usize;
    if width == 0 || height == 0 {
        return;
    }
    snapshot.transform(
        SnapshotAlphaMode::Transparent {
            premultiplied: false,
        },
        SnapshotPixelFormat::RGBA,
    );
    let data = snapshot.as_raw_bytes_mut();
    if data.len() < width * height * 4 {
        return;
    }

    for op in ops {
        match *op {
            CanvasFilterOp::Blur(sigma) => {
                if sigma.is_finite() && sigma > 0.05 {
                    blur_rgba_unpremul_in_place(data, width, height, sigma.min(128.0));
                }
            },
            CanvasFilterOp::Brightness(amount) => {
                let a = amount.max(0.0);
                for px in data.chunks_exact_mut(4) {
                    px[0] = ((px[0] as f32) * a).clamp(0.0, 255.0).round() as u8;
                    px[1] = ((px[1] as f32) * a).clamp(0.0, 255.0).round() as u8;
                    px[2] = ((px[2] as f32) * a).clamp(0.0, 255.0).round() as u8;
                }
            },
            CanvasFilterOp::Contrast(amount) => {
                let a = amount.max(0.0);
                let intercept = 127.5 * (1.0 - a);
                for px in data.chunks_exact_mut(4) {
                    px[0] = ((px[0] as f32) * a + intercept).clamp(0.0, 255.0).round() as u8;
                    px[1] = ((px[1] as f32) * a + intercept).clamp(0.0, 255.0).round() as u8;
                    px[2] = ((px[2] as f32) * a + intercept).clamp(0.0, 255.0).round() as u8;
                }
            },
            CanvasFilterOp::Grayscale(amount) => {
                let t = amount.clamp(0.0, 1.0);
                let inv = 1.0 - t;
                let m = [
                    0.2126 + 0.7874 * inv,
                    0.7152 - 0.7152 * inv,
                    0.0722 - 0.0722 * inv,
                    0.2126 - 0.2126 * inv,
                    0.7152 + 0.2848 * inv,
                    0.0722 - 0.0722 * inv,
                    0.2126 - 0.2126 * inv,
                    0.7152 - 0.7152 * inv,
                    0.0722 + 0.9278 * inv,
                ];
                apply_rgb_matrix(data, &m);
            },
            CanvasFilterOp::Sepia(amount) => {
                let t = amount.clamp(0.0, 1.0);
                let inv = 1.0 - t;
                let m = [
                    0.393 + 0.607 * inv,
                    0.769 - 0.769 * inv,
                    0.189 - 0.189 * inv,
                    0.349 - 0.349 * inv,
                    0.686 + 0.314 * inv,
                    0.168 - 0.168 * inv,
                    0.272 - 0.272 * inv,
                    0.534 - 0.534 * inv,
                    0.131 + 0.869 * inv,
                ];
                apply_rgb_matrix(data, &m);
            },
            CanvasFilterOp::Saturate(amount) => {
                let s = amount.max(0.0);
                let m = [
                    0.213 + 0.787 * s,
                    0.715 - 0.715 * s,
                    0.072 - 0.072 * s,
                    0.213 - 0.213 * s,
                    0.715 + 0.285 * s,
                    0.072 - 0.072 * s,
                    0.213 - 0.213 * s,
                    0.715 - 0.715 * s,
                    0.072 + 0.928 * s,
                ];
                apply_rgb_matrix(data, &m);
            },
            CanvasFilterOp::HueRotate(rad) => {
                let (sin_v, cos_v) = rad.sin_cos();
                let m = [
                    0.213 + cos_v * 0.787 - sin_v * 0.213,
                    0.715 - cos_v * 0.715 - sin_v * 0.715,
                    0.072 - cos_v * 0.072 + sin_v * 0.928,
                    0.213 - cos_v * 0.213 + sin_v * 0.143,
                    0.715 + cos_v * 0.285 + sin_v * 0.140,
                    0.072 - cos_v * 0.072 - sin_v * 0.283,
                    0.213 - cos_v * 0.213 - sin_v * 0.787,
                    0.715 - cos_v * 0.715 + sin_v * 0.715,
                    0.072 + cos_v * 0.928 + sin_v * 0.072,
                ];
                apply_rgb_matrix(data, &m);
            },
            CanvasFilterOp::Invert(amount) => {
                let t = amount.clamp(0.0, 1.0);
                let slope = 1.0 - 2.0 * t;
                let offset = 255.0 * t;
                for px in data.chunks_exact_mut(4) {
                    px[0] = ((px[0] as f32) * slope + offset).clamp(0.0, 255.0).round() as u8;
                    px[1] = ((px[1] as f32) * slope + offset).clamp(0.0, 255.0).round() as u8;
                    px[2] = ((px[2] as f32) * slope + offset).clamp(0.0, 255.0).round() as u8;
                }
            },
            CanvasFilterOp::Opacity(amount) => {
                let a = amount.clamp(0.0, 1.0);
                for px in data.chunks_exact_mut(4) {
                    px[3] = ((px[3] as f32) * a).clamp(0.0, 255.0).round() as u8;
                }
            },
            CanvasFilterOp::DropShadow {
                offset_x,
                offset_y,
                blur,
                color,
            } => {
                apply_drop_shadow_in_place(data, width, height, offset_x, offset_y, blur, color);
            },
        }
    }
}

fn apply_rgb_matrix(data: &mut [u8], m: &[f32; 9]) {
    for px in data.chunks_exact_mut(4) {
        let r = px[0] as f32;
        let g = px[1] as f32;
        let b = px[2] as f32;
        px[0] = (m[0] * r + m[1] * g + m[2] * b).clamp(0.0, 255.0).round() as u8;
        px[1] = (m[3] * r + m[4] * g + m[5] * b).clamp(0.0, 255.0).round() as u8;
        px[2] = (m[6] * r + m[7] * g + m[8] * b).clamp(0.0, 255.0).round() as u8;
    }
}

fn blur_channel_separable(src: &[f32], width: usize, height: usize, sigma: f32) -> Vec<f32> {
    let radius = (3.0 * sigma).ceil().min(128.0) as isize;
    if radius <= 0 {
        return src.to_vec();
    }
    let two_sigma_sq = 2.0 * sigma * sigma;
    let mut kernel = Vec::with_capacity((2 * radius + 1) as usize);
    let mut sum = 0.0_f32;
    for k in -radius..=radius {
        let w = (-((k * k) as f32) / two_sigma_sq).exp();
        kernel.push(w);
        sum += w;
    }
    for w in &mut kernel {
        *w /= sum;
    }

    let mut tmp = vec![0.0_f32; width * height];
    for y in 0..height {
        let row = y * width;
        for x in 0..width {
            let mut acc = 0.0_f32;
            for (ki, &kw) in kernel.iter().enumerate() {
                let sx = x as isize + ki as isize - radius;
                if sx >= 0 && (sx as usize) < width {
                    acc += src[row + sx as usize] * kw;
                }
            }
            tmp[row + x] = acc;
        }
    }

    let mut out = vec![0.0_f32; width * height];
    for y in 0..height {
        for x in 0..width {
            let mut acc = 0.0_f32;
            for (ki, &kw) in kernel.iter().enumerate() {
                let sy = y as isize + ki as isize - radius;
                if sy >= 0 && (sy as usize) < height {
                    acc += tmp[sy as usize * width + x] * kw;
                }
            }
            out[y * width + x] = acc;
        }
    }
    out
}

fn blur_rgba_unpremul_in_place(data: &mut [u8], width: usize, height: usize, sigma: f32) {
    let n = width * height;
    let mut pr = vec![0.0_f32; n];
    let mut pg = vec![0.0_f32; n];
    let mut pb = vec![0.0_f32; n];
    let mut pa = vec![0.0_f32; n];
    for i in 0..n {
        let a = data[i * 4 + 3] as f32 / 255.0;
        pr[i] = (data[i * 4] as f32 / 255.0) * a;
        pg[i] = (data[i * 4 + 1] as f32 / 255.0) * a;
        pb[i] = (data[i * 4 + 2] as f32 / 255.0) * a;
        pa[i] = a;
    }
    let br = blur_channel_separable(&pr, width, height, sigma);
    let bg = blur_channel_separable(&pg, width, height, sigma);
    let bb = blur_channel_separable(&pb, width, height, sigma);
    let ba = blur_channel_separable(&pa, width, height, sigma);
    for i in 0..n {
        let a = ba[i].clamp(0.0, 1.0);
        if a > 1e-6 {
            data[i * 4] = ((br[i] / a).clamp(0.0, 1.0) * 255.0).round() as u8;
            data[i * 4 + 1] = ((bg[i] / a).clamp(0.0, 1.0) * 255.0).round() as u8;
            data[i * 4 + 2] = ((bb[i] / a).clamp(0.0, 1.0) * 255.0).round() as u8;
            data[i * 4 + 3] = (a * 255.0).round() as u8;
        } else {
            data[i * 4] = 0;
            data[i * 4 + 1] = 0;
            data[i * 4 + 2] = 0;
            data[i * 4 + 3] = 0;
        }
    }
}

fn apply_drop_shadow_in_place(
    data: &mut [u8],
    width: usize,
    height: usize,
    offset_x: f32,
    offset_y: f32,
    blur: f32,
    color: style::color::AbsoluteColor,
) {
    let srgb = color.into_srgb_legacy();
    let sa = srgb.alpha.clamp(0.0, 1.0);
    if sa <= 0.0 {
        return;
    }
    let sr = srgb.components.0.clamp(0.0, 1.0);
    let sg = srgb.components.1.clamp(0.0, 1.0);
    let sb = srgb.components.2.clamp(0.0, 1.0);

    let n = width * height;
    let dx = offset_x.round() as isize;
    let dy = offset_y.round() as isize;
    let mut shifted_alpha = vec![0.0_f32; n];
    for y in 0..height {
        let sy = y as isize - dy;
        if sy < 0 || sy as usize >= height {
            continue;
        }
        for x in 0..width {
            let sx = x as isize - dx;
            if sx < 0 || sx as usize >= width {
                continue;
            }
            shifted_alpha[y * width + x] =
                data[(sy as usize * width + sx as usize) * 4 + 3] as f32 / 255.0;
        }
    }
    let shadow_alpha = if blur.is_finite() && blur > 0.05 {
        blur_channel_separable(&shifted_alpha, width, height, blur.min(128.0))
    } else {
        shifted_alpha
    };

    for i in 0..n {
        let src_a = data[i * 4 + 3] as f32 / 255.0;
        let src_r = data[i * 4] as f32 / 255.0;
        let src_g = data[i * 4 + 1] as f32 / 255.0;
        let src_b = data[i * 4 + 2] as f32 / 255.0;

        let dst_a = (shadow_alpha[i] * sa).clamp(0.0, 1.0);
        let out_a = src_a + dst_a * (1.0 - src_a);
        if out_a > 1e-6 {
            let out_r = (src_r * src_a + sr * dst_a * (1.0 - src_a)) / out_a;
            let out_g = (src_g * src_a + sg * dst_a * (1.0 - src_a)) / out_a;
            let out_b = (src_b * src_a + sb * dst_a * (1.0 - src_a)) / out_a;
            data[i * 4] = (out_r.clamp(0.0, 1.0) * 255.0).round() as u8;
            data[i * 4 + 1] = (out_g.clamp(0.0, 1.0) * 255.0).round() as u8;
            data[i * 4 + 2] = (out_b.clamp(0.0, 1.0) * 255.0).round() as u8;
            data[i * 4 + 3] = (out_a.clamp(0.0, 1.0) * 255.0).round() as u8;
        } else {
            data[i * 4] = 0;
            data[i * 4 + 1] = 0;
            data[i * 4 + 2] = 0;
            data[i * 4 + 3] = 0;
        }
    }
}

pub(crate) trait RectToi32 {
    fn ceil(&self) -> Rect<f64>;
}

impl RectToi32 for Rect<f64> {
    fn ceil(&self) -> Rect<f64> {
        Rect::new(
            Point2D::new(self.origin.x.ceil(), self.origin.y.ceil()),
            Size2D::new(self.size.width.ceil(), self.size.height.ceil()),
        )
    }
}
