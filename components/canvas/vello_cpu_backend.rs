/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use euclid::default::{Point2D, Rect, Size2D, Transform2D};
use fonts::FontIdentifier;
use kurbo::Shape;
use malloc_size_of::MallocSizeOf;
use paint_api::SerializableImageData;
use pixels::{Snapshot, SnapshotAlphaMode, SnapshotPixelFormat};
use profile_traits::mem::ReportKind;
use servo_base::generic_channel::GenericSharedMemory;
use servo_canvas_traits::canvas::{
    CompositionOptions, CompositionOrBlending, CompositionStyle, FillOrStrokeStyle, FillRule,
    LineOptions, Path, ShadowOptions, TextRun,
};
use servo_config::pref;
use vello_cpu::{RenderSettings, kurbo, peniko};
use webrender_api::{ImageDescriptor, ImageDescriptorFlags};

use crate::backend::{CanvasStoreSizesPerType, Convert, GenericDrawTarget};
use crate::canvas_data::Filter;

thread_local! {
    /// The shared font cache used by all canvases that render on a thread.
    static SHARED_FONT_CACHE: RefCell<HashMap<FontIdentifier, peniko::FontData>> = RefCell::default();
}

#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
enum State {
    /// Scene is drawing. It will be consumed when rendered.
    Drawing,
    /// Scene is already rendered
    /// Before next draw we need to put current rendering
    /// in the background by calling [`VelloCPUDrawTarget::ensure_drawing`].
    Rendered,
}

pub(crate) struct VelloCPUDrawTarget {
    /// Because this is stateful context
    /// caller cannot assume anything about transform, paint, stroke,
    /// so it should provide it's own used by each command
    /// but it can assume paint_transform to be identity
    /// and fill rule to be `peniko::Fill::NonZero`
    ///
    /// This is because paint_transform is rarely set,
    /// so it's cheaper to always reset it after use.
    ctx: vello_cpu::RenderContext,
    resources: vello_cpu::Resources,
    pixmap: vello_cpu::Pixmap,
    clips: Vec<(Path, kurbo::Affine)>,
    state: State,
}

impl VelloCPUDrawTarget {
    fn with_composition(
        &mut self,
        composition_operation: CompositionOrBlending,
        f: impl FnOnce(&mut Self),
    ) {
        // Fast-path for default and most common composition operation
        if composition_operation == CompositionOrBlending::Composition(CompositionStyle::SourceOver)
        {
            f(self);
            return;
        }
        self.ctx.push_blend_layer(composition_operation.convert());
        f(self);
        self.ctx.pop_layer();
    }

    fn ignore_clips(&mut self, f: impl FnOnce(&mut Self)) {
        // pop all clip layers
        for _ in &self.clips {
            self.ctx.pop_layer();
        }
        f(self);
        // push all clip layers back
        for (path, affine) in &self.clips {
            self.ctx.set_transform(*affine);
            self.ctx.push_clip_layer(&path.0);
        }
    }

    fn ensure_drawing(&mut self) {
        match self.state {
            State::Drawing => {},
            State::Rendered => {
                self.ignore_clips(|self_| {
                    self_.ctx.set_transform(kurbo::Affine::IDENTITY);
                    self_.ctx.set_paint(vello_cpu::Image {
                        image: vello_cpu::ImageSource::Pixmap(Arc::new(self_.pixmap.clone())),
                        sampler: peniko::ImageSampler {
                            x_extend: peniko::Extend::Pad,
                            y_extend: peniko::Extend::Pad,
                            quality: peniko::ImageQuality::Low,
                            alpha: 1.0,
                        },
                    });
                    self_.ctx.fill_rect(&kurbo::Rect::from_origin_size(
                        (0., 0.),
                        self_.size().cast(),
                    ));
                });
                self.state = State::Drawing;
            },
        }
    }

    fn pixmap(&mut self) -> &[u8] {
        if self.state == State::Drawing {
            self.ignore_clips(|self_| {
                self_.ctx.flush();
                self_.ctx.render(&mut self_.pixmap, &mut self_.resources);
                self_.ctx.reset();
                self_.state = State::Rendered;
            });
        }

        self.pixmap.data_as_u8_slice()
    }

    fn size(&self) -> Size2D<u32> {
        Size2D::new(self.ctx.width(), self.ctx.height()).cast()
    }

    fn is_viewport_cleared(&mut self, rect: &Rect<f32>, transform: Transform2D<f64>) -> bool {
        let transformed_rect = transform.outer_transformed_rect(&rect.cast());
        if transformed_rect.is_empty() {
            return false;
        }
        let viewport: Rect<f64> = Rect::from_size(self.get_size().cast());
        let Some(clip) = self.clips.iter().try_fold(viewport, |acc, (path, affine)| {
            let mut bez = path.0.clone();
            bez.apply_affine(*affine);
            acc.intersection(&bez.bounding_box().into())
        }) else {
            // clip makes no visible side effects
            return false;
        };
        transformed_rect.cast().contains_rect(&viewport) && // whole viewport is cleared
            clip.contains_rect(&viewport) // viewport is not clipped
    }

    fn draw_unscaled_pixmap(&mut self, pixmap: Arc<vello_cpu::Pixmap>, origin: Point2D<f64>) {
        let dest_rect = Rect::new(
            origin,
            Size2D::new(pixmap.width() as f64, pixmap.height() as f64),
        );
        self.ctx.set_transform(kurbo::Affine::IDENTITY);
        self.ctx.set_paint(vello_cpu::Image {
            image: vello_cpu::ImageSource::Pixmap(pixmap),
            sampler: peniko::ImageSampler {
                x_extend: peniko::Extend::Pad,
                y_extend: peniko::Extend::Pad,
                quality: peniko::ImageQuality::Low,
                alpha: 1.0,
            },
        });
        self.ctx
            .set_paint_transform(kurbo::Affine::translate((origin.x, origin.y)));
        self.ctx.fill_rect(&dest_rect.into());
        self.ctx.reset_paint_transform();
    }
}

fn box_blur_horizontal(
    src: &[f32],
    dst: &mut [f32],
    width: usize,
    height: usize,
    left_r: usize,
    right_r: usize,
) {
    let inv = 1.0_f64 / (left_r + 1 + right_r) as f64;
    for y in 0..height {
        let row_src = &src[y * width..(y + 1) * width];
        let row_dst = &mut dst[y * width..(y + 1) * width];
        let mut sum = 0.0_f64;
        for &val in &row_src[..=right_r.min(width - 1)] {
            sum += val as f64;
        }
        for x in 0..width {
            row_dst[x] = (sum * inv) as f32;
            if let Some(&val) = row_src.get(x + right_r + 1) {
                sum += val as f64;
            }
            if let Some(old_x) = x.checked_sub(left_r) {
                sum -= row_src[old_x] as f64;
            }
        }
    }
}

fn box_blur_vertical(
    src: &[f32],
    dst: &mut [f32],
    width: usize,
    height: usize,
    top_r: usize,
    bottom_r: usize,
) {
    let inv = 1.0_f64 / (top_r + 1 + bottom_r) as f64;
    for x in 0..width {
        let mut sum = 0.0_f64;
        for y in 0..=bottom_r.min(height - 1) {
            sum += src[y * width + x] as f64;
        }
        for y in 0..height {
            dst[y * width + x] = (sum * inv) as f32;
            if y + bottom_r + 1 < height {
                sum += src[(y + bottom_r + 1) * width + x] as f64;
            }
            if let Some(old_y) = y.checked_sub(top_r) {
                sum -= src[old_y * width + x] as f64;
            }
        }
    }
}

fn create_shadow_pixmap(
    surface: &vello_cpu::Pixmap,
    shadow_options: &ShadowOptions,
) -> Option<(Arc<vello_cpu::Pixmap>, usize)> {
    let shadow_color = shadow_options.color.into_srgb_legacy();
    let sa = shadow_color.alpha.clamp(0.0, 1.0);
    if sa <= 0.0 {
        return None;
    }
    let sr = shadow_color.components.0.clamp(0.0, 1.0);
    let sg = shadow_color.components.1.clamp(0.0, 1.0);
    let sb = shadow_color.components.2.clamp(0.0, 1.0);

    let src_w = surface.width() as usize;
    let src_h = surface.height() as usize;
    let src_bytes = surface.data_as_u8_slice();

    let sigma = if shadow_options.blur.is_finite() && shadow_options.blur > 0.0 {
        (shadow_options.blur * 0.5) as f32
    } else {
        0.0
    };

    let (alpha_buf, out_w, out_h, pad) = if sigma < 0.15 {
        let alphas: Vec<f32> = src_bytes
            .chunks_exact(4)
            .map(|px| px[3] as f32 / 255.0)
            .collect();
        (alphas, src_w, src_h, 0)
    } else if sigma < 2.0 {
        let radius = (3.0 * sigma).ceil() as usize;
        let out_w = src_w + 2 * radius;
        let out_h = src_h + 2 * radius;
        let mut kernel = Vec::with_capacity(2 * radius + 1);
        let two_sigma_sq = 2.0 * sigma * sigma;
        let mut sum = 0.0_f32;
        for k in -(radius as isize)..=(radius as isize) {
            let w = (-((k * k) as f32) / two_sigma_sq).exp();
            kernel.push(w);
            sum += w;
        }
        for w in &mut kernel {
            *w /= sum;
        }

        let mut tmp = vec![0.0_f32; out_w * src_h];
        for y in 0..src_h {
            for ox in 0..out_w {
                let sx_center = ox as isize - radius as isize;
                let mut acc = 0.0_f32;
                for (ki, &kw) in kernel.iter().enumerate() {
                    let sx = sx_center + ki as isize - radius as isize;
                    if sx >= 0 && (sx as usize) < src_w {
                        let a = src_bytes[(y * src_w + sx as usize) * 4 + 3] as f32 / 255.0;
                        acc += a * kw;
                    }
                }
                tmp[y * out_w + ox] = acc;
            }
        }

        let mut alphas = vec![0.0_f32; out_w * out_h];
        for oy in 0..out_h {
            let sy_center = oy as isize - radius as isize;
            for ox in 0..out_w {
                let mut acc = 0.0_f32;
                for (ki, &kw) in kernel.iter().enumerate() {
                    let sy = sy_center + ki as isize - radius as isize;
                    if sy >= 0 && (sy as usize) < src_h {
                        acc += tmp[sy as usize * out_w + ox] * kw;
                    }
                }
                alphas[oy * out_w + ox] = acc;
            }
        }
        (alphas, out_w, out_h, radius)
    } else {
        let d = ((sigma * 3.0 * (2.0 * std::f32::consts::PI).sqrt() / 4.0) + 0.5)
            .floor()
            .max(1.0) as usize;
        let pad = if d % 2 == 1 {
            3 * (d / 2)
        } else {
            3 * (d / 2) - 1
        };
        let out_w = src_w + 2 * pad;
        let out_h = src_h + 2 * pad;
        let mut buf_a = vec![0.0_f32; out_w * out_h];
        let mut buf_b = vec![0.0_f32; out_w * out_h];
        for y in 0..src_h {
            for x in 0..src_w {
                buf_a[(y + pad) * out_w + (x + pad)] =
                    src_bytes[(y * src_w + x) * 4 + 3] as f32 / 255.0;
            }
        }
        let passes = if d % 2 == 1 {
            let h = d / 2;
            [(h, h), (h, h), (h, h)]
        } else {
            let h = d / 2;
            [(h - 1, h), (h, h - 1), (h, h)]
        };
        box_blur_horizontal(&buf_a, &mut buf_b, out_w, out_h, passes[0].0, passes[0].1);
        box_blur_horizontal(&buf_b, &mut buf_a, out_w, out_h, passes[1].0, passes[1].1);
        box_blur_horizontal(&buf_a, &mut buf_b, out_w, out_h, passes[2].0, passes[2].1);
        box_blur_vertical(&buf_b, &mut buf_a, out_w, out_h, passes[0].0, passes[0].1);
        box_blur_vertical(&buf_a, &mut buf_b, out_w, out_h, passes[1].0, passes[1].1);
        box_blur_vertical(&buf_b, &mut buf_a, out_w, out_h, passes[2].0, passes[2].1);
        (buf_a, out_w, out_h, pad)
    };

    let (Ok(w16), Ok(h16)) = (u16::try_from(out_w), u16::try_from(out_h)) else {
        return None;
    };
    let mut shadow_pixmap = vello_cpu::Pixmap::new(w16, h16);
    for (alpha, dst_px) in alpha_buf
        .into_iter()
        .zip(shadow_pixmap.data_as_u8_slice_mut().chunks_exact_mut(4))
    {
        let out_a = (alpha * sa).clamp(0.0, 1.0);
        dst_px[0] = (sr * out_a * 255.0).round() as u8;
        dst_px[1] = (sg * out_a * 255.0).round() as u8;
        dst_px[2] = (sb * out_a * 255.0).round() as u8;
        dst_px[3] = (out_a * 255.0).round() as u8;
    }
    Some((Arc::new(shadow_pixmap), pad))
}

fn worker_thread_count(size: &Size2D<u16>) -> u16 {
    // TODO: Somewhat arbitrary chosen, should be based on a benchmark,
    // measuring where we start to benefit from multithreading
    const SMALL_CANVAS_SIZE: u32 = 512 * 512;
    // For small sizes single-threaded is better.
    if u32::from(size.width) * u32::from(size.height) < SMALL_CANVAS_SIZE {
        0
    } else {
        // The fallback `3` is the default value from `prefs.rs`
        pref!(thread_pool_canvas_workers).try_into().unwrap_or(3)
    }
}

impl GenericDrawTarget for VelloCPUDrawTarget {
    type SourceSurface = Arc<vello_cpu::Pixmap>;

    fn new(size: Size2D<u32>) -> Self {
        let size = size.cast();
        let settings = RenderSettings {
            num_threads: worker_thread_count(&size),
            ..Default::default()
        };
        let ctx = vello_cpu::RenderContext::new_with(size.width, size.height, settings);
        Self {
            ctx,
            resources: vello_cpu::Resources::new(),
            pixmap: vello_cpu::Pixmap::new(size.width, size.height),
            clips: Vec::new(),
            state: State::Rendered,
        }
    }

    fn canvas_store_sizes(
        &self,
        ops: &mut malloc_size_of::MallocSizeOfOps,
    ) -> Option<Vec<CanvasStoreSizesPerType>> {
        Some(vec![CanvasStoreSizesPerType {
            name: "backing-buffer",
            size: self.pixmap.size_of(ops),
            kind: ReportKind::ExplicitJemallocHeapSize,
        }])
    }

    fn clear_rect(&mut self, rect: &Rect<f32>, transform: Transform2D<f64>) {
        // vello_cpu RenderingContext only ever grows,
        // so we need to use every opportunity to shrink it
        if self.is_viewport_cleared(rect, transform) {
            self.ctx.reset();
            self.clips.clear(); // no clips are affecting rendering
            self.state = State::Drawing;
            return;
        }
        self.ensure_drawing();
        let rect: kurbo::Rect = rect.cast().into();
        let mut clip_path = rect.to_path(0.1);
        clip_path.apply_affine(transform.cast().into());
        let blend_mode = peniko::Compose::Clear;
        self.ctx.push_layer(
            Some(&clip_path.to_path(0.1)),
            Some(blend_mode.into()),
            None,
            None,
            None,
        );
        self.ctx.pop_layer();
    }

    fn copy_surface(
        &mut self,
        surface: Self::SourceSurface,
        source: Rect<i32>,
        destination: Point2D<i32>,
    ) {
        let surface_size = Size2D::new(surface.width() as u32, surface.height() as u32);
        let canvas_size = self.size();
        if surface_size.is_empty() || canvas_size.is_empty() || source.is_empty() {
            return;
        }

        let surface_bounds = Rect::from_size(surface_size.to_i32());
        let Some(clipped_src) = source.intersection(&surface_bounds) else {
            return;
        };
        let dst_offset = destination + (clipped_src.origin - source.origin);
        let unclipped_dst = Rect::new(dst_offset, clipped_src.size);
        let canvas_bounds = Rect::from_size(canvas_size.to_i32());
        let Some(dst_rect) = unclipped_dst.intersection(&canvas_bounds) else {
            return;
        };
        if dst_rect.is_empty() {
            return;
        }
        let src_rect = Rect::new(
            clipped_src.origin + (dst_rect.origin - unclipped_dst.origin),
            dst_rect.size,
        )
        .to_u32();
        let dst_rect = dst_rect.to_u32();

        if dst_rect == Rect::from_size(canvas_size) && src_rect == Rect::from_size(surface_size) {
            if self.state == State::Drawing {
                self.ignore_clips(|self_| {
                    self_.ctx.reset();
                    self_.state = State::Rendered;
                });
            }
            match Arc::try_unwrap(surface) {
                Ok(pixmap) => {
                    self.pixmap = pixmap;
                },
                Err(surface) => {
                    self.pixmap
                        .data_as_u8_slice_mut()
                        .copy_from_slice(surface.data_as_u8_slice());
                },
            }
            return;
        }

        let _ = self.pixmap();
        let src_bytes = surface.data_as_u8_slice();
        let dst_bytes = self.pixmap.data_as_u8_slice_mut();
        pixels::copy_rgba8_image(
            surface_size,
            src_rect,
            src_bytes,
            canvas_size,
            dst_rect,
            dst_bytes,
        );
        self.state = State::Rendered;
    }

    fn create_similar_draw_target(&self, size: &Size2D<i32>) -> Self {
        Self::new(size.cast())
    }

    fn draw_surface(
        &mut self,
        mut surface: Self::SourceSurface,
        dest: Rect<f64>,
        source: Rect<f64>,
        filter: Filter,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        self.ensure_drawing();
        let scale_up = dest.size.width > source.size.width || dest.size.height > source.size.height;
        if composition_options.alpha != 1.0 {
            Arc::get_mut(&mut surface)
                .expect("surface should be owned")
                .multiply_alpha((composition_options.alpha * 255.0) as u8);
        }
        self.with_composition(composition_options.composition_operation, move |self_| {
            self_.ctx.set_transform(transform.cast().into());
            self_.ctx.set_paint(vello_cpu::Image {
                image: vello_cpu::ImageSource::Pixmap(surface),
                sampler: peniko::ImageSampler {
                    x_extend: peniko::Extend::Pad,
                    y_extend: peniko::Extend::Pad,
                    // we should only do bicubic when scaling up
                    quality: if scale_up {
                        filter.convert()
                    } else {
                        peniko::ImageQuality::Low
                    },
                    alpha: 1.0,
                },
            });
            self_.ctx.set_paint_transform(
                kurbo::Affine::translate((dest.origin.x, dest.origin.y)).pre_scale_non_uniform(
                    dest.size.width / source.size.width,
                    dest.size.height / source.size.height,
                ),
            );
            self_.ctx.fill_rect(&dest.into());
            self_.ctx.reset_paint_transform();
        })
    }

    fn draw_surface_with_shadow(
        &mut self,
        surface: Self::SourceSurface,
        dest: &Point2D<f32>,
        shadow_options: ShadowOptions,
        composition_options: CompositionOptions,
    ) {
        if surface.width() == 0 || surface.height() == 0 {
            return;
        }
        self.ensure_drawing();

        if let Some((shadow_pixmap, pad)) = create_shadow_pixmap(&surface, &shadow_options) {
            let shadow_origin = Point2D::new(
                dest.x as f64 + shadow_options.offset_x - pad as f64,
                dest.y as f64 + shadow_options.offset_y - pad as f64,
            );
            self.with_composition(composition_options.composition_operation, move |self_| {
                Self::draw_unscaled_pixmap(self_, shadow_pixmap, shadow_origin);
            });
        }

        let foreground_origin = Point2D::new(dest.x as f64, dest.y as f64);
        self.with_composition(composition_options.composition_operation, move |self_| {
            Self::draw_unscaled_pixmap(self_, surface, foreground_origin);
        });
    }

    fn fill(
        &mut self,
        path: &Path,
        fill_rule: FillRule,
        style: FillOrStrokeStyle,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        self.ensure_drawing();
        self.with_composition(composition_options.composition_operation, |self_| {
            self_.ctx.set_transform(transform.cast().into());
            self_.ctx.set_fill_rule(fill_rule.convert());
            self_.ctx.set_paint(paint(style, composition_options.alpha));
            self_.ctx.fill_path(&path.0);
        });
        self.ctx.set_fill_rule(peniko::Fill::NonZero);
    }

    fn cache_fonts(&self, text_runs: &[TextRun]) {
        SHARED_FONT_CACHE.with(|font_cache| {
            let mut font_cache = font_cache.borrow_mut();
            for text_run in text_runs {
                let identifier = &text_run.font.identifier;
                if !font_cache.contains_key(identifier) &&
                    let Some(font_data_and_index) = text_run.font.font_data_and_index()
                {
                    font_cache.insert(identifier.clone(), font_data_and_index.convert());
                }
            }
        });
    }

    fn fill_text(
        &mut self,
        text_runs: Vec<TextRun>,
        style: FillOrStrokeStyle,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        self.ensure_drawing();
        self.ctx.set_paint(paint(style, composition_options.alpha));
        self.ctx.set_transform(transform.cast().into());
        self.with_composition(composition_options.composition_operation, |self_| {
            for text_run in text_runs.iter() {
                SHARED_FONT_CACHE.with(|font_cache| {
                    let identifier = &text_run.font.identifier;
                    if !font_cache.borrow().contains_key(identifier) {
                        let Some(font_data_and_index) = text_run.font.font_data_and_index() else {
                            return;
                        };
                        let font = font_data_and_index.convert();
                        font_cache.borrow_mut().insert(identifier.clone(), font);
                    }

                    let font_cache = font_cache.borrow();
                    let Some(font) = font_cache.get(identifier) else {
                        return;
                    };
                    self_
                        .ctx
                        .glyph_run(&mut self_.resources, font)
                        .font_size(text_run.pt_size)
                        .fill_glyphs(text_run.glyphs_and_positions.iter().map(
                            |glyph_and_position| vello_cpu::Glyph {
                                id: glyph_and_position.id,
                                x: glyph_and_position.point.x,
                                y: glyph_and_position.point.y,
                            },
                        ));
                });
            }
        })
    }

    fn fill_rect(
        &mut self,
        rect: &Rect<f32>,
        style: FillOrStrokeStyle,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        self.ensure_drawing();
        self.with_composition(composition_options.composition_operation, |self_| {
            self_.ctx.set_transform(transform.cast().into());
            self_.ctx.set_paint(paint(style, composition_options.alpha));
            self_.ctx.fill_rect(&rect.cast().into());
        })
    }

    fn get_size(&self) -> Size2D<i32> {
        self.size().cast()
    }

    fn pop_clip(&mut self) {
        if self.clips.pop().is_some() {
            self.ctx.pop_layer();
        }
    }

    fn push_clip(&mut self, path: &Path, fill_rule: FillRule, transform: Transform2D<f64>) {
        let affine = transform.cast().into();
        self.ctx.set_transform(affine);
        self.ctx.set_fill_rule(fill_rule.convert());
        self.ctx.push_clip_layer(&path.0);
        self.clips.push((path.clone(), affine));
        self.ctx.set_fill_rule(peniko::Fill::NonZero);
    }

    fn push_clip_rect(&mut self, rect: &Rect<i32>) {
        let mut path = Path::new();
        let rect = rect.cast();
        path.rect(
            rect.origin.x,
            rect.origin.y,
            rect.size.width,
            rect.size.height,
        );
        self.push_clip(&path, FillRule::Nonzero, Transform2D::identity());
    }

    fn stroke(
        &mut self,
        path: &Path,
        style: FillOrStrokeStyle,
        line_options: LineOptions,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        self.ensure_drawing();
        self.with_composition(composition_options.composition_operation, |self_| {
            self_.ctx.set_transform(transform.cast().into());
            self_.ctx.set_paint(paint(style, composition_options.alpha));
            self_.ctx.set_stroke(line_options.convert());
            self_.ctx.stroke_path(&path.0);
        })
    }

    fn stroke_text(
        &mut self,
        text_runs: Vec<TextRun>,
        style: FillOrStrokeStyle,
        line_options: LineOptions,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        self.ensure_drawing();
        self.ctx.set_paint(paint(style, composition_options.alpha));
        self.ctx.set_stroke(line_options.convert());
        self.ctx.set_transform(transform.cast().into());
        self.with_composition(composition_options.composition_operation, |self_| {
            for text_run in text_runs.iter() {
                SHARED_FONT_CACHE.with(|font_cache| {
                    let identifier = &text_run.font.identifier;
                    if !font_cache.borrow().contains_key(identifier) {
                        let Some(font_data_and_index) = text_run.font.font_data_and_index() else {
                            return;
                        };
                        let font = font_data_and_index.convert();
                        font_cache.borrow_mut().insert(identifier.clone(), font);
                    }

                    let font_cache = font_cache.borrow();
                    let Some(font) = font_cache.get(identifier) else {
                        return;
                    };
                    self_
                        .ctx
                        .glyph_run(&mut self_.resources, font)
                        .font_size(text_run.pt_size)
                        .stroke_glyphs(text_run.glyphs_and_positions.iter().map(
                            |glyph_and_position| vello_cpu::Glyph {
                                id: glyph_and_position.id,
                                x: glyph_and_position.point.x,
                                y: glyph_and_position.point.y,
                            },
                        ));
                });
            }
        })
    }

    fn stroke_rect(
        &mut self,
        rect: &Rect<f32>,
        style: FillOrStrokeStyle,
        line_options: LineOptions,
        composition_options: CompositionOptions,
        transform: Transform2D<f64>,
    ) {
        self.ensure_drawing();
        self.with_composition(composition_options.composition_operation, |self_| {
            self_.ctx.set_transform(transform.cast().into());
            self_.ctx.set_paint(paint(style, composition_options.alpha));
            self_.ctx.set_stroke(line_options.convert());
            self_.ctx.stroke_rect(&rect.cast().into());
        })
    }

    fn image_descriptor_and_serializable_data(
        &mut self,
    ) -> (ImageDescriptor, SerializableImageData) {
        let image_desc = ImageDescriptor {
            format: webrender_api::ImageFormat::RGBA8,
            size: self.size().cast().cast_unit(),
            stride: None,
            offset: 0,
            flags: ImageDescriptorFlags::empty(),
        };
        let data = SerializableImageData::Raw(GenericSharedMemory::from_bytes(self.pixmap()));
        (image_desc, data)
    }

    fn snapshot(&mut self) -> pixels::Snapshot {
        Snapshot::from_vec(
            self.size().cast(),
            SnapshotPixelFormat::RGBA,
            SnapshotAlphaMode::Transparent {
                premultiplied: true,
            },
            self.pixmap().to_vec(),
        )
    }

    fn surface(&mut self) -> Self::SourceSurface {
        self.pixmap(); // sync pixmap
        Arc::new(vello_cpu::Pixmap::from_parts(
            self.pixmap.clone().take(),
            self.pixmap.width(),
            self.pixmap.height(),
        ))
    }

    fn create_source_surface_from_data(&self, data: Snapshot) -> Option<Self::SourceSurface> {
        Some(snapshot_as_pixmap(data))
    }
}

fn snapshot_as_pixmap(mut snapshot: Snapshot) -> Arc<vello_cpu::Pixmap> {
    let size = snapshot.size().cast();
    snapshot.transform(
        SnapshotAlphaMode::Transparent {
            premultiplied: true,
        },
        SnapshotPixelFormat::RGBA,
    );

    Arc::new(vello_cpu::Pixmap::from_parts(
        bytemuck::cast_vec(snapshot.into()),
        size.width,
        size.height,
    ))
}

impl Convert<vello_cpu::PaintType> for FillOrStrokeStyle {
    fn convert(self) -> vello_cpu::PaintType {
        use servo_canvas_traits::canvas::FillOrStrokeStyle::*;
        match self {
            Color(absolute_color) => vello_cpu::PaintType::Solid(absolute_color.convert()),
            LinearGradient(style) => {
                let start = kurbo::Point::new(style.x0, style.y0);
                let end = kurbo::Point::new(style.x1, style.y1);
                let mut gradient = peniko::Gradient::new_linear(start, end);
                gradient.stops = style.stops.convert();
                vello_cpu::PaintType::Gradient(gradient)
            },
            RadialGradient(style) => {
                let center1 = kurbo::Point::new(style.x0, style.y0);
                let center2 = kurbo::Point::new(style.x1, style.y1);
                let mut gradient = peniko::Gradient::new_two_point_radial(
                    center1,
                    style.r0 as f32,
                    center2,
                    style.r1 as f32,
                );
                gradient.stops = style.stops.convert();
                vello_cpu::PaintType::Gradient(gradient)
            },
            Surface(surface_style) => {
                let pixmap = snapshot_as_pixmap(surface_style.surface_data.to_owned());
                vello_cpu::PaintType::Image(vello_cpu::Image {
                    image: vello_cpu::ImageSource::Pixmap(pixmap),
                    sampler: peniko::ImageSampler {
                        x_extend: if surface_style.repeat_x {
                            peniko::Extend::Repeat
                        } else {
                            peniko::Extend::Pad
                        },
                        y_extend: if surface_style.repeat_y {
                            peniko::Extend::Repeat
                        } else {
                            peniko::Extend::Pad
                        },
                        quality: peniko::ImageQuality::Low,
                        alpha: 1.0,
                    },
                })
            },
        }
    }
}

fn paint(style: FillOrStrokeStyle, alpha: f64) -> vello_cpu::PaintType {
    assert!((0.0..=1.0).contains(&alpha));
    let paint = style.convert();
    if alpha == 1.0 {
        paint
    } else {
        match paint {
            vello_cpu::PaintType::Solid(alpha_color) => {
                vello_cpu::PaintType::Solid(alpha_color.multiply_alpha(alpha as f32))
            },
            vello_cpu::PaintType::Gradient(gradient) => {
                vello_cpu::PaintType::Gradient(gradient.multiply_alpha(alpha as f32))
            },
            vello_cpu::PaintType::Image(mut image) => {
                match &mut image.image {
                    vello_cpu::ImageSource::Pixmap(pixmap) => Arc::get_mut(pixmap)
                        .expect("pixmap should not be shared with anyone at this point")
                        .multiply_alpha((alpha * 255.0) as u8),
                    vello_cpu::ImageSource::OpaqueId { .. } => unimplemented!(),
                };
                vello_cpu::PaintType::Image(image)
            },
        }
    }
}
