/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![cfg_attr(crown, allow(crown::jscontext_first_arg))]

use std::cell::Cell;
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use app_units::Au;
use cssparser::Parser;
use cssparser::color::clamp_unit_f32;
use euclid::default::{Point2D, Rect, Size2D, Transform2D};
use euclid::{Scale, Vector2D, vec2};
use fonts::{
    FontBaseline, FontContext, FontGroup, FontIdentifier, FontMetrics, FontRef, ShapingFlags,
    ShapingOptions,
};
use icu_locale_core::subtags::Language;
use js::context::{JSContext, NoGC};
use net_traits::image_cache::{ImageCache, ImageResponse};
use net_traits::request::CorsSettings;
use pixels::{Snapshot, SnapshotAlphaMode, SnapshotColorSpace, SnapshotPixelFormat};
use rustc_hash::FxHashSet;
use script_bindings::cell::DomRefCell;
use servo_arc::Arc as ServoArc;
use servo_base::generic_channel::GenericBufferedSender;
use servo_base::{Epoch, generic_channel};
use servo_canvas_traits::canvas::{
    CanvasCommand, CanvasFilterOp, CanvasFont, CanvasId, CanvasMsg, CompositionOptions,
    CompositionOrBlending, FillOrStrokeStyle, FillRule, GlyphAndPosition, LineCapStyle,
    LineJoinStyle, LineOptions, LinearGradientStyle, Path, RadialGradientStyle, RangeError,
    RepetitionStyle, RoundRectRadius, SAFE_MAX_IPC_FDS, ShadowOptions, TextRun,
};
use servo_constellation_traits::ScriptToConstellationMessage;
use servo_url::{ImmutableOrigin, ServoUrl};
use style::Zero;
use style::color::{AbsoluteColor, ColorFlags, ColorSpace};
use style::computed_values::direction::T as StyleDirection;
use style::computed_values::font_variant_position::T as FontVariantPosition;
use style::context::QuirksMode;
use style::device::Device;
use style::device::servo::{FontMetricsProvider, MediaData};
use style::font_metrics::FontMetrics as StyleFontMetrics;
use style::media_queries::MediaType;
use style::properties::ComputedValues;
use style::properties::longhands::font_variant_caps::computed_value::T as FontVariantCaps;
use style::properties::shorthands::font as css_font_shorthand;
use style::properties::style_structs::Font;
use style::queries::values::PrefersColorScheme;
use style::servo::media_features::PointerCapabilities;
use style::stylesheets::CssRuleType;
use style::values::computed::color::Color as ComputedColor;
use style::values::computed::font::{
    self as computed_font, FontStyle, GenericFontFamily, QueryFontMetricsFlags,
};
use style::values::computed::{
    CSSPixelLength, Context as ComputedContext, FontFeatureSettings, FontSize,
    FontVariantEastAsian, FontVariantLigatures, FontVariantNumeric, Length, NonNegativeLength,
    ToComputedValue,
};
use style::values::specified::color::Color;
use style::values::specified::font::{
    self as specified_font, FontSize as SpecifiedFontSize, KeywordInfo,
};
use style_traits::values::ToCss;
use style_traits::{CssWriter, ParsingMode};
use unicode_script::Script;
use webrender_api::ImageKey;

use crate::canvas_context::{CanvasContext, OffscreenRenderingContext, RenderingContext};
use crate::conversions::Convert;
use crate::css::css::{ANONYMOUS_CONTENT_URL_DATA, parser_context_for_anonymous_content};
use crate::dom::bindings::codegen::Bindings::CanvasRenderingContext2DBinding::{
    CanvasColorType, CanvasDirection, CanvasFillRule, CanvasImageSource, CanvasLineCap,
    CanvasLineJoin, CanvasTextAlign, CanvasTextBaseline, ImageDataMethods, ImageDataSettings,
    PredefinedColorSpace,
};
use crate::dom::bindings::codegen::Bindings::DOMMatrixBinding::DOMMatrix2DInit;
use crate::dom::bindings::codegen::UnionTypes::{
    StringOrCanvasGradientOrCanvasPattern, UnrestrictedDoubleOrDOMPointInit,
    UnrestrictedDoubleOrDOMPointInitOrUnrestrictedDoubleOrDOMPointInitSequence,
};
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::canvasgradient::{CanvasGradient, CanvasGradientStyle, ToFillOrStrokeStyle};
use crate::dom::canvaspattern::CanvasPattern;
use crate::dom::dommatrix::DOMMatrix;
use crate::dom::dommatrixreadonly::dommatrix2dinit_to_matrix;
use crate::dom::element::Element;
use crate::dom::globalscope::GlobalScope;
use crate::dom::html::htmlcanvaselement::HTMLCanvasElement;
use crate::dom::html::htmlelement::HTMLElement;
use crate::dom::html::htmlimageelement::HTMLImageElement;
use crate::dom::html::htmlvideoelement::HTMLVideoElement;
use crate::dom::imagebitmap::ImageBitmap;
use crate::dom::imagedata::ImageData;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::{Node, NodeTraits};
use crate::dom::offscreencanvas::OffscreenCanvas;
use crate::dom::paintworkletglobalscope::PaintWorkletGlobalScope;
use crate::dom::textmetrics::TextMetrics;

const HANGING_BASELINE_DEFAULT: f64 = 0.8;
const IDEOGRAPHIC_BASELINE_DEFAULT: f64 = 0.5;

#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
#[derive(Clone, JSTraceable, MallocSizeOf)]
pub(super) enum CanvasFillOrStrokeStyle {
    Color(#[no_trace] AbsoluteColor),
    Gradient(Dom<CanvasGradient>),
    Pattern(Dom<CanvasPattern>),
}

impl CanvasFillOrStrokeStyle {
    fn to_fill_or_stroke_style(&self, color_space: PredefinedColorSpace) -> FillOrStrokeStyle {
        match self {
            CanvasFillOrStrokeStyle::Color(rgba) => {
                FillOrStrokeStyle::Color(color_in_canvas_space(*rgba, color_space))
            },
            CanvasFillOrStrokeStyle::Gradient(gradient) => {
                gradient.to_fill_or_stroke_style(color_space)
            },
            CanvasFillOrStrokeStyle::Pattern(pattern) => {
                pattern.to_fill_or_stroke_style(color_space)
            },
        }
    }
}

#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
#[derive(Clone, JSTraceable, MallocSizeOf)]
pub(super) struct CanvasContextState {
    global_alpha: f64,
    #[no_trace]
    global_composition: CompositionOrBlending,
    image_smoothing_enabled: bool,
    fill_style: CanvasFillOrStrokeStyle,
    stroke_style: CanvasFillOrStrokeStyle,
    line_width: f64,
    #[no_trace]
    line_cap: LineCapStyle,
    #[no_trace]
    line_join: LineJoinStyle,
    miter_limit: f64,
    line_dash: Vec<f64>,
    line_dash_offset: f64,
    #[no_trace]
    transform: Transform2D<f64>,
    shadow_offset_x: f64,
    shadow_offset_y: f64,
    shadow_blur: f64,
    #[no_trace]
    shadow_color: AbsoluteColor,
    filter_str: String,
    #[no_trace]
    filter_ops: Vec<CanvasFilterOp>,
    #[no_trace]
    #[conditional_malloc_size_of]
    font_style: Option<ServoArc<Font>>,
    text_align: CanvasTextAlign,
    text_baseline: CanvasTextBaseline,
    direction: CanvasDirection,
    /// The number of clips pushed onto the context while in this state.
    /// When restoring old state, same number of clips will be popped to restore state.
    clips_pushed: usize,
}

impl CanvasContextState {
    const DEFAULT_FONT_STYLE: &'static str = "10px sans-serif";

    pub(super) fn new() -> CanvasContextState {
        CanvasContextState {
            global_alpha: 1.0,
            global_composition: CompositionOrBlending::default(),
            image_smoothing_enabled: true,
            fill_style: CanvasFillOrStrokeStyle::Color(AbsoluteColor::BLACK),
            stroke_style: CanvasFillOrStrokeStyle::Color(AbsoluteColor::BLACK),
            line_width: 1.0,
            line_cap: LineCapStyle::Butt,
            line_join: LineJoinStyle::Miter,
            miter_limit: 10.0,
            transform: Transform2D::identity(),
            shadow_offset_x: 0.0,
            shadow_offset_y: 0.0,
            shadow_blur: 0.0,
            shadow_color: AbsoluteColor::TRANSPARENT_BLACK,
            filter_str: String::from("none"),
            filter_ops: Vec::new(),
            font_style: None,
            text_align: CanvasTextAlign::Start,
            text_baseline: CanvasTextBaseline::Alphabetic,
            direction: CanvasDirection::Inherit,
            line_dash: Vec::new(),
            line_dash_offset: 0.0,
            clips_pushed: 0,
        }
    }

    fn composition_options(&self) -> CompositionOptions {
        CompositionOptions {
            alpha: self.global_alpha,
            composition_operation: self.global_composition,
        }
    }

    fn shadow_options(&self, color_space: PredefinedColorSpace) -> ShadowOptions {
        ShadowOptions {
            offset_x: self.shadow_offset_x,
            offset_y: self.shadow_offset_y,
            blur: self.shadow_blur,
            color: color_in_canvas_space(self.shadow_color, color_space),
        }
    }

    fn line_options(&self) -> LineOptions {
        LineOptions {
            width: self.line_width,
            cap_style: self.line_cap,
            join_style: self.line_join,
            miter_limit: self.miter_limit,
            dash: self.line_dash.iter().map(|x| *x as f32).collect(),
            dash_offset: self.line_dash_offset,
        }
    }
}

#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
#[derive(JSTraceable, MallocSizeOf)]
pub(super) struct CanvasState {
    #[no_trace]
    canvas_id: CanvasId,
    #[no_trace]
    size: Cell<Size2D<u64>>,
    color_space: PredefinedColorSpace,
    color_type: CanvasColorType,
    state: DomRefCell<CanvasContextState>,
    origin_clean: Cell<bool>,
    #[ignore_malloc_size_of = "ImageCache"]
    #[no_trace]
    image_cache: Arc<dyn ImageCache>,
    /// The base URL for resolving CSS image URL values.
    /// Needed because of <https://github.com/servo/servo/issues/17625>
    #[no_trace]
    base_url: ServoUrl,
    #[no_trace]
    origin: ImmutableOrigin,
    /// Any missing image URLs.
    #[no_trace]
    missing_image_urls: DomRefCell<Vec<ServoUrl>>,
    saved_states: DomRefCell<Vec<CanvasContextState>>,
    /// <https://html.spec.whatwg.org/multipage/#current-default-path>
    #[no_trace]
    current_default_path: DomRefCell<Path>,
    /// Buffered sender for batching canvas commands.
    #[no_trace]
    pub(super) buffered_sender: GenericBufferedSender<CanvasMsg, CanvasCommand>,
    /// Web/ArrayBuffer font identifiers whose font bytes have already been flushed to
    /// `CanvasPaintThread` and cached in its thread-local `SHARED_FONT_CACHE`.
    #[no_trace]
    sent_web_fonts: DomRefCell<FxHashSet<FontIdentifier>>,
    /// Web/ArrayBuffer font identifiers whose font bytes are currently queued inside
    /// `buffered_sender`. Moved into `sent_web_fonts` on flush and cleared on discard.
    #[no_trace]
    buffered_web_fonts: DomRefCell<FxHashSet<FontIdentifier>>,
}

/// Part of step 5 of <https://html.spec.whatwg.org/multipage/#dom-context-2d-roundrect>
/// Validation is done later as order of operations matter.
pub(super) fn round_rect_radii(
    radii: &UnrestrictedDoubleOrDOMPointInitOrUnrestrictedDoubleOrDOMPointInitSequence,
) -> Vec<RoundRectRadius> {
    fn from_inner(radius: &UnrestrictedDoubleOrDOMPointInit) -> RoundRectRadius {
        match radius {
            UnrestrictedDoubleOrDOMPointInit::UnrestrictedDouble(radius) => RoundRectRadius {
                x: *radius,
                y: *radius,
            },
            UnrestrictedDoubleOrDOMPointInit::DOMPointInit(point) => RoundRectRadius {
                x: point.x,
                y: point.y,
            },
        }
    }

    match radii {
        UnrestrictedDoubleOrDOMPointInitOrUnrestrictedDoubleOrDOMPointInitSequence::UnrestrictedDouble(radius) => {
            vec![RoundRectRadius {
                x: *radius,
                y: *radius,
            }]
        },
        UnrestrictedDoubleOrDOMPointInitOrUnrestrictedDoubleOrDOMPointInitSequence::DOMPointInit(point) => {
            vec![RoundRectRadius {
                x: point.x,
                y: point.y,
            }]
        },
        UnrestrictedDoubleOrDOMPointInitOrUnrestrictedDoubleOrDOMPointInitSequence::UnrestrictedDoubleOrDOMPointInitSequence(radii) => {
            radii.iter().map(from_inner).collect()
        },
    }
}

/// Converts a [`RangeError`] from `Path::round_rect` into a DOM `Error`.
pub(super) fn round_rect_error(error: RangeError) -> Error {
    match error {
        RangeError::InvalidSize => {
            Error::Range(c"radii must be a list of size one, two, three, or four".to_owned())
        },
        RangeError::NegativeRadius => Error::Range(c"radii must not be negative".to_owned()),
    }
}

impl CanvasState {
    pub(super) fn new(
        global: &GlobalScope,
        size: Size2D<u64>,
        color_space: PredefinedColorSpace,
        color_type: CanvasColorType,
    ) -> Option<CanvasState> {
        debug!("Creating new canvas rendering context.");
        let (sender, receiver) =
            profile_traits::generic_channel::channel(global.time_profiler_chan().clone()).unwrap();
        let script_to_constellation_chan = global.script_to_constellation_chan();
        debug!("Asking constellation to create new canvas thread.");
        let size = adjust_canvas_size(size);
        if script_to_constellation_chan
            .send(ScriptToConstellationMessage::CreateCanvasPaintThread(
                size, sender,
            ))
            .is_err()
        {
            return None;
        }
        let (canvas_thread_sender, canvas_id) = receiver.recv().ok()??;
        debug!("Done.");
        // Worklets always receive a unique origin. This messes with fetching
        // cached images in the case of paint worklets, since the image cache
        // is keyed on the origin requesting the image data.
        let origin = if global.is::<PaintWorkletGlobalScope>() {
            global.api_base_url().origin()
        } else {
            global.origin().immutable().clone()
        };
        Some(CanvasState {
            canvas_id,
            size: Cell::new(size),
            color_space,
            color_type,
            state: DomRefCell::new(CanvasContextState::new()),
            origin_clean: Cell::new(true),
            image_cache: global.image_cache(),
            base_url: global.api_base_url(),
            missing_image_urls: DomRefCell::new(Vec::new()),
            saved_states: DomRefCell::new(Vec::new()),
            origin,
            current_default_path: DomRefCell::new(Path::new()),
            buffered_sender: GenericBufferedSender::new(
                canvas_thread_sender,
                Box::new(move |cmds| (canvas_id, CanvasCommand::ProcessBatchMessages(cmds))),
                servo_config::pref!(dom_canvas_msg_buffer_size) as usize,
            )
            .with_weight_limit(
                SAFE_MAX_IPC_FDS,
                Box::new(CanvasCommand::estimated_ipc_fds),
            ),
            sent_web_fonts: DomRefCell::new(FxHashSet::default()),
            buffered_web_fonts: DomRefCell::new(FxHashSet::default()),
        })
    }

    pub(super) fn set_image_key(&self, image_key: ImageKey) {
        // Flushing is not required for correctness, but optimization heuristics for heavy command.
        self.send_canvas_command_immediate(CanvasCommand::SetImageKey(image_key));
    }

    pub(super) fn get_missing_image_urls(&self) -> &DomRefCell<Vec<ServoUrl>> {
        &self.missing_image_urls
    }

    pub(super) fn get_canvas_id(&self) -> CanvasId {
        self.canvas_id
    }

    pub(super) fn bitmap_dimensions(&self) -> Size2D<u64> {
        self.size.get()
    }

    pub(super) fn is_paintable(&self) -> bool {
        !self.size.get().is_empty()
    }

    fn mark_buffered_fonts_flushed(&self) {
        let mut buffered = self.buffered_web_fonts.borrow_mut();
        if !buffered.is_empty() {
            self.sent_web_fonts.borrow_mut().extend(buffered.drain());
        }
    }

    fn flush_buffered_commands(&self) {
        if let Err(error) = self.buffered_sender.flush() {
            debug!("Canvas flush failed (channel closed): {error}");
            return;
        }
        self.mark_buffered_fonts_flushed();
    }

    fn discard_buffered_commands(&self) {
        self.buffered_sender.discard();
        self.buffered_web_fonts.borrow_mut().clear();
    }

    fn deduplicate_command_web_fonts(&self, msg: &mut CanvasCommand) {
        let text_runs = match msg {
            CanvasCommand::FillText(_, runs, ..) | CanvasCommand::StrokeText(_, runs, ..) => runs,
            _ => return,
        };
        let sent = self.sent_web_fonts.borrow();
        let buffered = self.buffered_web_fonts.borrow();
        let mut seen_in_cmd = FxHashSet::default();
        for run in text_runs.iter_mut() {
            if run.font.data.is_some() &&
                (sent.contains(&run.font.identifier) ||
                    buffered.contains(&run.font.identifier) ||
                    !seen_in_cmd.insert(run.font.identifier.clone()))
            {
                run.font.data = None;
            }
        }
    }

    fn collect_command_web_fonts(msg: &CanvasCommand) -> Vec<FontIdentifier> {
        let text_runs = match msg {
            CanvasCommand::FillText(_, runs, ..) | CanvasCommand::StrokeText(_, runs, ..) => runs,
            _ => return Vec::new(),
        };
        text_runs
            .iter()
            .filter(|run| run.font.data.is_some())
            .map(|run| run.font.identifier.clone())
            .collect()
    }

    fn send_buffered_chunk(&self, chunk: CanvasCommand) {
        let chunk_fonts = Self::collect_command_web_fonts(&chunk);
        let prev_len = self.buffered_sender.len();
        if let Err(error) = self.buffered_sender.send(chunk) {
            debug!("Canvas command send failed (channel closed): {error}");
            return;
        }
        if self.buffered_sender.is_empty() {
            self.mark_buffered_fonts_flushed();
            if !chunk_fonts.is_empty() {
                self.sent_web_fonts.borrow_mut().extend(chunk_fonts);
            }
        } else if self.buffered_sender.len() <= prev_len {
            self.mark_buffered_fonts_flushed();
            if !chunk_fonts.is_empty() {
                self.buffered_web_fonts.borrow_mut().extend(chunk_fonts);
            }
        } else if !chunk_fonts.is_empty() {
            self.buffered_web_fonts.borrow_mut().extend(chunk_fonts);
        }
    }

    pub(super) fn send_canvas_command(&self, mut msg: CanvasCommand) {
        if !self.is_paintable() {
            return;
        }
        self.deduplicate_command_web_fonts(&mut msg);
        for chunk in msg.split_for_ipc_fd_budget(SAFE_MAX_IPC_FDS) {
            self.send_buffered_chunk(chunk);
        }
    }

    /// Send a canvas command immediately.
    /// If there are buffered commands, they are combined with this message
    /// into a single `ProcessBatchMessages` when doing so stays within
    /// `SAFE_MAX_IPC_FDS`; otherwise the buffer is flushed first to preserve
    /// ordering without exceeding the IPC file-descriptor budget.
    pub(super) fn send_canvas_command_immediate(&self, mut msg: CanvasCommand) {
        if !self.is_paintable() {
            self.flush_buffered_commands();
        } else {
            self.deduplicate_command_web_fonts(&mut msg);
            let chunks = msg.split_for_ipc_fd_budget(SAFE_MAX_IPC_FDS);
            let chunk_count = chunks.len();
            for (idx, chunk) in chunks.into_iter().enumerate() {
                if idx + 1 == chunk_count {
                    let chunk_fonts = Self::collect_command_web_fonts(&chunk);
                    if let Err(error) = self.buffered_sender.send_immediate(chunk) {
                        debug!("Canvas immediate command send failed (channel closed): {error}");
                        return;
                    }
                    self.mark_buffered_fonts_flushed();
                    if !chunk_fonts.is_empty() {
                        self.sent_web_fonts.borrow_mut().extend(chunk_fonts);
                    }
                } else {
                    self.send_buffered_chunk(chunk);
                }
            }
        }
    }

    /// Updates WR image and blocks on completion
    pub(super) fn update_rendering(&self, canvas_epoch: Option<Epoch>) -> bool {
        if !self.is_paintable() {
            return false;
        }

        self.send_canvas_command_immediate(CanvasCommand::UpdateImage(canvas_epoch));
        true
    }

    /// <https://html.spec.whatwg.org/multipage/#concept-canvas-set-bitmap-dimensions>
    pub(super) fn set_bitmap_dimensions(&self, size: Size2D<u64>) {
        // Step 1. Reset the rendering context to its default state.
        self.reset_to_initial_state();

        // Step 2. Resize the output bitmap to the new width and height.
        self.size.replace(adjust_canvas_size(size));
        // Discard buffered commands targeting the old canvas.
        self.discard_buffered_commands();
        // Flushing is not required for correctness, but optimization heuristics for heavy command.
        self.send_canvas_command_immediate(CanvasCommand::Recreate(Some(self.size.get())));
    }

    /// <https://html.spec.whatwg.org/multipage/#reset-the-rendering-context-to-its-default-state>
    pub(super) fn reset(&self) {
        self.reset_to_initial_state();

        if !self.is_paintable() {
            return;
        }

        // Step 1. Clear canvas's bitmap to transparent black.
        // Discard buffered commands targeting the old canvas.
        self.discard_buffered_commands();
        // Flushing is not required for correctness, but optimization heuristics for heavy command.
        self.send_canvas_command_immediate(CanvasCommand::Recreate(None));
    }

    /// <https://html.spec.whatwg.org/multipage/#reset-the-rendering-context-to-its-default-state>
    fn reset_to_initial_state(&self) {
        // Step 2. Empty the list of subpaths in context's current default path.
        *self.current_default_path.borrow_mut() = Path::new();

        // Step 3. Clear the context's drawing state stack.
        self.saved_states.borrow_mut().clear();

        // Step 4. Reset everything that drawing state consists of to their initial values.
        *self.state.borrow_mut() = CanvasContextState::new();

        // <https://html.spec.whatwg.org/multipage/#security-with-canvas-elements>
        // The flag can be reset in certain situations; for example, when changing the value of the
        // width or the height content attribute of the canvas element to which a
        // CanvasRenderingContext2D is bound, the bitmap is cleared and its origin-clean flag is
        // reset.
        self.set_origin_clean(true);
    }

    pub(super) fn reset_bitmap(&self) {
        if !self.is_paintable() {
            return;
        }

        self.send_canvas_command(CanvasCommand::ClearRect(
            self.size.get().to_f32().into(),
            Transform2D::identity(),
        ));
    }

    fn create_drawable_rect(&self, x: f64, y: f64, w: f64, h: f64) -> Option<Rect<f32>> {
        if !([x, y, w, h].iter().all(|val| val.is_finite())) {
            return None;
        }

        if w == 0.0 && h == 0.0 {
            return None;
        }

        Some(Rect::new(
            Point2D::new(x as f32, y as f32),
            Size2D::new(w as f32, h as f32),
        ))
    }

    pub(super) fn origin_is_clean(&self) -> bool {
        self.origin_clean.get()
    }

    fn set_origin_clean(&self, origin_clean: bool) {
        self.origin_clean.set(origin_clean);
    }

    /// <https://html.spec.whatwg.org/multipage/#the-image-argument-is-not-origin-clean>
    fn is_origin_clean(&self, source: CanvasImageSource) -> bool {
        match source {
            CanvasImageSource::HTMLImageElement(image) => {
                image.same_origin(&GlobalScope::entry().origin())
            },
            CanvasImageSource::HTMLVideoElement(video) => video.origin_is_clean(),
            CanvasImageSource::HTMLCanvasElement(canvas) => canvas.origin_is_clean(),
            CanvasImageSource::ImageBitmap(bitmap) => bitmap.origin_is_clean(),
            CanvasImageSource::OffscreenCanvas(canvas) => canvas.origin_is_clean(),
            CanvasImageSource::CSSStyleValue(_) => true,
        }
    }

    fn fetch_image_data(
        &self,
        url: ServoUrl,
        cors_setting: Option<CorsSettings>,
    ) -> Option<Snapshot> {
        let raster_image = match self.request_image_from_cache(url, cors_setting) {
            ImageResponse::Loaded(image, _) => {
                if let Some(image) = image.as_raster_image() {
                    image
                } else {
                    // TODO: https://html.spec.whatwg.org/multipage/#dom-context-2d-drawimage
                    warn!("Vector images are not supported as image source in canvas2d");
                    return None;
                }
            },
            ImageResponse::FailedToLoadOrDecode |
            ImageResponse::BlockedByFilter |
            ImageResponse::MetadataLoaded(_) => {
                return None;
            },
        };

        Some(raster_image.as_snapshot())
    }

    fn request_image_from_cache(
        &self,
        url: ServoUrl,
        cors_setting: Option<CorsSettings>,
    ) -> ImageResponse {
        match self
            .image_cache
            .get_image(url.clone(), self.origin.clone(), cors_setting)
        {
            Some(image) => ImageResponse::Loaded(image, url),
            None => {
                // Rather annoyingly, we get the same response back from
                // A load which really failed and from a load which hasn't started yet.
                self.missing_image_urls.borrow_mut().push(url);
                ImageResponse::FailedToLoadOrDecode
            },
        }
    }

    ///
    /// drawImage coordinates explained
    ///
    /// ```
    ///  Source Image      Destination Canvas
    /// +-------------+     +-------------+
    /// |             |     |             |
    /// |(sx,sy)      |     |(dx,dy)      |
    /// |   +----+    |     |   +----+    |
    /// |   |    |    |     |   |    |    |
    /// |   |    |sh  |---->|   |    |dh  |
    /// |   |    |    |     |   |    |    |
    /// |   +----+    |     |   +----+    |
    /// |     sw      |     |     dw      |
    /// |             |     |             |
    /// +-------------+     +-------------+
    /// ```
    ///
    /// The rectangle (sx, sy, sw, sh) from the source image
    /// is copied on the rectangle (dx, dy, dh, dw) of the destination canvas
    ///
    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-drawimage>
    #[expect(clippy::too_many_arguments)]
    fn draw_image_internal(
        &self,
        htmlcanvas: Option<&HTMLCanvasElement>,
        image: CanvasImageSource,
        sx: f64,
        sy: f64,
        sw: Option<f64>,
        sh: Option<f64>,
        dx: f64,
        dy: f64,
        dw: Option<f64>,
        dh: Option<f64>,
    ) -> ErrorResult {
        if !self.is_paintable() {
            return Ok(());
        }

        let result = match image {
            CanvasImageSource::HTMLImageElement(ref image) => {
                // https://html.spec.whatwg.org/multipage/#drawing-images
                // 2. Let usability be the result of checking the usability of image.
                // 3. If usability is bad, then return (without drawing anything).
                if !image.is_usable()? {
                    return Ok(());
                }

                self.draw_html_image_element(image, htmlcanvas, sx, sy, sw, sh, dx, dy, dw, dh);
                Ok(())
            },
            CanvasImageSource::HTMLVideoElement(ref video) => {
                // <https://html.spec.whatwg.org/multipage/#check-the-usability-of-the-image-argument>
                // Step 2. Let usability be the result of checking the usability of image.
                // Step 3. If usability is bad, then return (without drawing anything).
                if !video.is_usable() {
                    return Ok(());
                }

                self.draw_html_video_element(video, htmlcanvas, sx, sy, sw, sh, dx, dy, dw, dh);
                Ok(())
            },
            CanvasImageSource::HTMLCanvasElement(ref canvas) => {
                // <https://html.spec.whatwg.org/multipage/#check-the-usability-of-the-image-argument>
                if canvas.get_size().is_empty() {
                    return Err(Error::InvalidState(None));
                }

                self.draw_html_canvas_element(canvas, htmlcanvas, sx, sy, sw, sh, dx, dy, dw, dh)
            },
            CanvasImageSource::ImageBitmap(ref bitmap) => {
                // <https://html.spec.whatwg.org/multipage/#check-the-usability-of-the-image-argument>
                if bitmap.is_detached() {
                    return Err(Error::InvalidState(None));
                }

                self.draw_image_bitmap(bitmap, htmlcanvas, sx, sy, sw, sh, dx, dy, dw, dh);
                Ok(())
            },
            CanvasImageSource::OffscreenCanvas(ref canvas) => {
                // <https://html.spec.whatwg.org/multipage/#check-the-usability-of-the-image-argument>
                if canvas.get_size().is_empty() {
                    return Err(Error::InvalidState(None));
                }

                self.draw_offscreen_canvas(canvas, htmlcanvas, sx, sy, sw, sh, dx, dy, dw, dh)
            },
            CanvasImageSource::CSSStyleValue(ref value) => {
                let url = value
                    .get_url(self.base_url.clone())
                    .ok_or(Error::InvalidState(None))?;
                self.fetch_and_draw_image_data(
                    htmlcanvas, url, None, sx, sy, sw, sh, dx, dy, dw, dh,
                )
            },
        };

        if result.is_ok() && !self.is_origin_clean(image) {
            self.set_origin_clean(false);
        }
        result
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-drawimage>
    #[expect(clippy::too_many_arguments)]
    fn draw_html_image_element(
        &self,
        image: &HTMLImageElement,
        canvas: Option<&HTMLCanvasElement>,
        sx: f64,
        sy: f64,
        sw: Option<f64>,
        sh: Option<f64>,
        dx: f64,
        dy: f64,
        dw: Option<f64>,
        dh: Option<f64>,
    ) {
        let Some(mut snapshot) = image.get_raster_image_data() else {
            return;
        };

        // Step 4. Establish the source and destination rectangles.
        let image_size = snapshot.size();
        let dw = dw.unwrap_or(image_size.width as f64);
        let dh = dh.unwrap_or(image_size.height as f64);
        let sw = sw.unwrap_or(image_size.width as f64);
        let sh = sh.unwrap_or(image_size.height as f64);

        let (source_rect, dest_rect) =
            self.adjust_source_dest_rects(image_size, sx, sy, sw, sh, dx, dy, dw, dh);

        // Step 5. If one of the sw or sh arguments is zero, then return. Nothing is painted.
        if !is_rect_valid(source_rect) || !is_rect_valid(dest_rect) {
            return;
        }

        convert_snapshot_to_canvas_space(&mut snapshot, self.color_space);
        let smoothing_enabled = self.state.borrow().image_smoothing_enabled;

        self.send_canvas_command(CanvasCommand::DrawImage(
            snapshot.into_shared(),
            dest_rect,
            source_rect,
            smoothing_enabled,
            self.state.borrow().shadow_options(self.color_space),
            self.state.borrow().composition_options(),
            self.state.borrow().transform,
        ));

        self.mark_as_dirty(canvas);
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-drawimage>
    #[expect(clippy::too_many_arguments)]
    fn draw_html_video_element(
        &self,
        video: &HTMLVideoElement,
        canvas: Option<&HTMLCanvasElement>,
        sx: f64,
        sy: f64,
        sw: Option<f64>,
        sh: Option<f64>,
        dx: f64,
        dy: f64,
        dw: Option<f64>,
        dh: Option<f64>,
    ) {
        let Some(mut snapshot) = video.get_current_frame_data() else {
            return;
        };

        // Step 4. Establish the source and destination rectangles.
        let video_size = snapshot.size();
        let dw = dw.unwrap_or(video_size.width as f64);
        let dh = dh.unwrap_or(video_size.height as f64);
        let sw = sw.unwrap_or(video_size.width as f64);
        let sh = sh.unwrap_or(video_size.height as f64);

        let (source_rect, dest_rect) =
            self.adjust_source_dest_rects(video_size, sx, sy, sw, sh, dx, dy, dw, dh);

        // Step 5. If one of the sw or sh arguments is zero, then return. Nothing is painted.
        if !is_rect_valid(source_rect) || !is_rect_valid(dest_rect) {
            return;
        }

        convert_snapshot_to_canvas_space(&mut snapshot, self.color_space);
        let smoothing_enabled = self.state.borrow().image_smoothing_enabled;

        self.send_canvas_command(CanvasCommand::DrawImage(
            snapshot.into_shared(),
            dest_rect,
            source_rect,
            smoothing_enabled,
            self.state.borrow().shadow_options(self.color_space),
            self.state.borrow().composition_options(),
            self.state.borrow().transform,
        ));

        self.mark_as_dirty(canvas);
    }

    #[expect(clippy::too_many_arguments)]
    fn draw_offscreen_canvas(
        &self,
        canvas: &OffscreenCanvas,
        htmlcanvas: Option<&HTMLCanvasElement>,
        sx: f64,
        sy: f64,
        sw: Option<f64>,
        sh: Option<f64>,
        dx: f64,
        dy: f64,
        dw: Option<f64>,
        dh: Option<f64>,
    ) -> ErrorResult {
        let canvas_size = canvas
            .context()
            .map_or_else(|| canvas.get_size(), |context| context.size());

        let dw = dw.unwrap_or(canvas_size.width as f64);
        let dh = dh.unwrap_or(canvas_size.height as f64);
        let sw = sw.unwrap_or(canvas_size.width as f64);
        let sh = sh.unwrap_or(canvas_size.height as f64);

        let image_size = Size2D::new(canvas_size.width, canvas_size.height);
        // 2. Establish the source and destination rectangles
        let (source_rect, dest_rect) =
            self.adjust_source_dest_rects(image_size, sx, sy, sw, sh, dx, dy, dw, dh);

        if !is_rect_valid(source_rect) || !is_rect_valid(dest_rect) {
            return Ok(());
        }

        let smoothing_enabled = self.state.borrow().image_smoothing_enabled;

        if let Some(context) = canvas.context() {
            match *context {
                OffscreenRenderingContext::Context2d(ref context) => {
                    self.flush_buffered_commands();
                    let src_cs = context.color_space();
                    if src_cs != self.color_space {
                        let Some(mut snapshot) = context.get_image_data() else {
                            return Ok(());
                        };
                        convert_snapshot_color_space(&mut snapshot, src_cs, self.color_space);
                        self.send_canvas_command(CanvasCommand::DrawImage(
                            snapshot.into_shared(),
                            dest_rect,
                            source_rect,
                            smoothing_enabled,
                            self.state.borrow().shadow_options(self.color_space),
                            self.state.borrow().composition_options(),
                            self.state.borrow().transform,
                        ));
                    } else {
                        context.send_canvas_command_immediate(CanvasCommand::DrawImageInOther(
                            self.get_canvas_id(),
                            dest_rect,
                            source_rect,
                            smoothing_enabled,
                            self.state.borrow().shadow_options(self.color_space),
                            self.state.borrow().composition_options(),
                            self.state.borrow().transform,
                        ));
                    }
                },
                OffscreenRenderingContext::BitmapRenderer(ref context) => {
                    let Some(mut snapshot) = context.get_image_data() else {
                        return Ok(());
                    };
                    convert_snapshot_to_canvas_space(&mut snapshot, self.color_space);

                    self.send_canvas_command(CanvasCommand::DrawImage(
                        snapshot.into_shared(),
                        dest_rect,
                        source_rect,
                        smoothing_enabled,
                        self.state.borrow().shadow_options(self.color_space),
                        self.state.borrow().composition_options(),
                        self.state.borrow().transform,
                    ));
                },
                #[cfg(feature = "webgl")]
                OffscreenRenderingContext::WebGL(ref context) => {
                    let Some(mut snapshot) = context.get_image_data() else {
                        return Ok(());
                    };
                    convert_snapshot_to_canvas_space(&mut snapshot, self.color_space);

                    self.send_canvas_command(CanvasCommand::DrawImage(
                        snapshot.into_shared(),
                        dest_rect,
                        source_rect,
                        smoothing_enabled,
                        self.state.borrow().shadow_options(self.color_space),
                        self.state.borrow().composition_options(),
                        self.state.borrow().transform,
                    ));
                },
                #[cfg(feature = "webgl")]
                OffscreenRenderingContext::WebGL2(ref context) => {
                    let Some(mut snapshot) = context.get_image_data() else {
                        return Ok(());
                    };
                    convert_snapshot_to_canvas_space(&mut snapshot, self.color_space);

                    self.send_canvas_command(CanvasCommand::DrawImage(
                        snapshot.into_shared(),
                        dest_rect,
                        source_rect,
                        smoothing_enabled,
                        self.state.borrow().shadow_options(self.color_space),
                        self.state.borrow().composition_options(),
                        self.state.borrow().transform,
                    ));
                },
                OffscreenRenderingContext::Detached => return Err(Error::InvalidState(None)),
            }
        } else {
            self.send_canvas_command(CanvasCommand::DrawEmptyImage(
                image_size,
                dest_rect,
                source_rect,
                self.state.borrow().shadow_options(self.color_space),
                self.state.borrow().composition_options(),
                self.state.borrow().transform,
            ));
        }

        self.mark_as_dirty(htmlcanvas);
        Ok(())
    }

    #[expect(clippy::too_many_arguments)]
    fn draw_html_canvas_element(
        &self,
        canvas: &HTMLCanvasElement,             // source canvas
        htmlcanvas: Option<&HTMLCanvasElement>, // destination canvas
        sx: f64,
        sy: f64,
        sw: Option<f64>,
        sh: Option<f64>,
        dx: f64,
        dy: f64,
        dw: Option<f64>,
        dh: Option<f64>,
    ) -> ErrorResult {
        let canvas_size = canvas
            .context()
            .map_or_else(|| canvas.get_size(), |context| context.size());

        let dw = dw.unwrap_or(canvas_size.width as f64);
        let dh = dh.unwrap_or(canvas_size.height as f64);
        let sw = sw.unwrap_or(canvas_size.width as f64);
        let sh = sh.unwrap_or(canvas_size.height as f64);

        let image_size = Size2D::new(canvas_size.width, canvas_size.height);
        // 2. Establish the source and destination rectangles
        let (source_rect, dest_rect) =
            self.adjust_source_dest_rects(image_size, sx, sy, sw, sh, dx, dy, dw, dh);

        if !is_rect_valid(source_rect) || !is_rect_valid(dest_rect) {
            return Ok(());
        }

        let smoothing_enabled = self.state.borrow().image_smoothing_enabled;

        if let Some(context) = canvas.context() {
            match *context {
                RenderingContext::Context2d(ref context) => {
                    self.flush_buffered_commands();
                    let src_cs = context.color_space();
                    if src_cs != self.color_space {
                        let Some(mut snapshot) = context.get_image_data() else {
                            return Ok(());
                        };
                        convert_snapshot_color_space(&mut snapshot, src_cs, self.color_space);
                        self.send_canvas_command(CanvasCommand::DrawImage(
                            snapshot.into_shared(),
                            dest_rect,
                            source_rect,
                            smoothing_enabled,
                            self.state.borrow().shadow_options(self.color_space),
                            self.state.borrow().composition_options(),
                            self.state.borrow().transform,
                        ));
                    } else {
                        context.send_canvas_command_immediate(CanvasCommand::DrawImageInOther(
                            self.get_canvas_id(),
                            dest_rect,
                            source_rect,
                            smoothing_enabled,
                            self.state.borrow().shadow_options(self.color_space),
                            self.state.borrow().composition_options(),
                            self.state.borrow().transform,
                        ));
                    }
                },
                RenderingContext::BitmapRenderer(ref context) => {
                    let Some(mut snapshot) = context.get_image_data() else {
                        return Ok(());
                    };
                    convert_snapshot_to_canvas_space(&mut snapshot, self.color_space);

                    self.send_canvas_command(CanvasCommand::DrawImage(
                        snapshot.into_shared(),
                        dest_rect,
                        source_rect,
                        smoothing_enabled,
                        self.state.borrow().shadow_options(self.color_space),
                        self.state.borrow().composition_options(),
                        self.state.borrow().transform,
                    ));
                },
                RenderingContext::Placeholder(ref context) => {
                    let Some(context) = context.context() else {
                        return Err(Error::InvalidState(None));
                    };
                    match *context {
                        OffscreenRenderingContext::Context2d(ref context) => {
                            self.flush_buffered_commands();
                            let src_cs = context.color_space();
                            if src_cs != self.color_space {
                                let Some(mut snapshot) = context.get_image_data() else {
                                    return Ok(());
                                };
                                convert_snapshot_color_space(
                                    &mut snapshot,
                                    src_cs,
                                    self.color_space,
                                );
                                self.send_canvas_command(CanvasCommand::DrawImage(
                                    snapshot.into_shared(),
                                    dest_rect,
                                    source_rect,
                                    smoothing_enabled,
                                    self.state.borrow().shadow_options(self.color_space),
                                    self.state.borrow().composition_options(),
                                    self.state.borrow().transform,
                                ));
                            } else {
                                context.send_canvas_command_immediate(
                                    CanvasCommand::DrawImageInOther(
                                        self.get_canvas_id(),
                                        dest_rect,
                                        source_rect,
                                        smoothing_enabled,
                                        self.state.borrow().shadow_options(self.color_space),
                                        self.state.borrow().composition_options(),
                                        self.state.borrow().transform,
                                    ),
                                );
                            }
                        },
                        OffscreenRenderingContext::BitmapRenderer(ref context) => {
                            let Some(mut snapshot) = context.get_image_data() else {
                                return Ok(());
                            };
                            convert_snapshot_to_canvas_space(&mut snapshot, self.color_space);

                            self.send_canvas_command(CanvasCommand::DrawImage(
                                snapshot.into_shared(),
                                dest_rect,
                                source_rect,
                                smoothing_enabled,
                                self.state.borrow().shadow_options(self.color_space),
                                self.state.borrow().composition_options(),
                                self.state.borrow().transform,
                            ));
                        },
                        #[cfg(feature = "webgl")]
                        OffscreenRenderingContext::WebGL(ref context) => {
                            let Some(mut snapshot) = context.get_image_data() else {
                                return Ok(());
                            };
                            convert_snapshot_to_canvas_space(&mut snapshot, self.color_space);

                            self.send_canvas_command(CanvasCommand::DrawImage(
                                snapshot.into_shared(),
                                dest_rect,
                                source_rect,
                                smoothing_enabled,
                                self.state.borrow().shadow_options(self.color_space),
                                self.state.borrow().composition_options(),
                                self.state.borrow().transform,
                            ));
                        },

                        #[cfg(feature = "webgl")]
                        OffscreenRenderingContext::WebGL2(ref context) => {
                            let Some(mut snapshot) = context.get_image_data() else {
                                return Ok(());
                            };
                            convert_snapshot_to_canvas_space(&mut snapshot, self.color_space);

                            self.send_canvas_command(CanvasCommand::DrawImage(
                                snapshot.into_shared(),
                                dest_rect,
                                source_rect,
                                smoothing_enabled,
                                self.state.borrow().shadow_options(self.color_space),
                                self.state.borrow().composition_options(),
                                self.state.borrow().transform,
                            ));
                        },
                        OffscreenRenderingContext::Detached => {
                            return Err(Error::InvalidState(None));
                        },
                    }
                },
                _ => return Err(Error::InvalidState(None)),
            }
        } else {
            self.send_canvas_command(CanvasCommand::DrawEmptyImage(
                image_size,
                dest_rect,
                source_rect,
                self.state.borrow().shadow_options(self.color_space),
                self.state.borrow().composition_options(),
                self.state.borrow().transform,
            ));
        }

        self.mark_as_dirty(htmlcanvas);
        Ok(())
    }

    #[expect(clippy::too_many_arguments)]
    fn fetch_and_draw_image_data(
        &self,
        canvas: Option<&HTMLCanvasElement>,
        url: ServoUrl,
        cors_setting: Option<CorsSettings>,
        sx: f64,
        sy: f64,
        sw: Option<f64>,
        sh: Option<f64>,
        dx: f64,
        dy: f64,
        dw: Option<f64>,
        dh: Option<f64>,
    ) -> ErrorResult {
        debug!("Fetching image {}.", url);
        let mut snapshot = self
            .fetch_image_data(url, cors_setting)
            .ok_or(Error::InvalidState(None))?;
        let image_size = snapshot.size();

        let dw = dw.unwrap_or(image_size.width as f64);
        let dh = dh.unwrap_or(image_size.height as f64);
        let sw = sw.unwrap_or(image_size.width as f64);
        let sh = sh.unwrap_or(image_size.height as f64);

        // Establish the source and destination rectangles
        let (source_rect, dest_rect) =
            self.adjust_source_dest_rects(image_size, sx, sy, sw, sh, dx, dy, dw, dh);

        if !is_rect_valid(source_rect) || !is_rect_valid(dest_rect) {
            return Ok(());
        }

        convert_snapshot_to_canvas_space(&mut snapshot, self.color_space);
        let smoothing_enabled = self.state.borrow().image_smoothing_enabled;
        self.send_canvas_command(CanvasCommand::DrawImage(
            snapshot.into_shared(),
            dest_rect,
            source_rect,
            smoothing_enabled,
            self.state.borrow().shadow_options(self.color_space),
            self.state.borrow().composition_options(),
            self.state.borrow().transform,
        ));
        self.mark_as_dirty(canvas);
        Ok(())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-drawimage>
    #[expect(clippy::too_many_arguments)]
    fn draw_image_bitmap(
        &self,
        bitmap: &ImageBitmap,
        canvas: Option<&HTMLCanvasElement>,
        sx: f64,
        sy: f64,
        sw: Option<f64>,
        sh: Option<f64>,
        dx: f64,
        dy: f64,
        dw: Option<f64>,
        dh: Option<f64>,
    ) {
        let Some(mut snapshot) = bitmap.bitmap_data().clone() else {
            return;
        };

        // Step 4. Establish the source and destination rectangles.
        let bitmap_size = snapshot.size();
        let dw = dw.unwrap_or(bitmap_size.width as f64);
        let dh = dh.unwrap_or(bitmap_size.height as f64);
        let sw = sw.unwrap_or(bitmap_size.width as f64);
        let sh = sh.unwrap_or(bitmap_size.height as f64);

        let (source_rect, dest_rect) =
            self.adjust_source_dest_rects(bitmap_size, sx, sy, sw, sh, dx, dy, dw, dh);

        // Step 5. If one of the sw or sh arguments is zero, then return. Nothing is painted.
        if !is_rect_valid(source_rect) || !is_rect_valid(dest_rect) {
            return;
        }

        convert_snapshot_to_canvas_space(&mut snapshot, self.color_space);
        let smoothing_enabled = self.state.borrow().image_smoothing_enabled;

        self.send_canvas_command(CanvasCommand::DrawImage(
            snapshot.into_shared(),
            dest_rect,
            source_rect,
            smoothing_enabled,
            self.state.borrow().shadow_options(self.color_space),
            self.state.borrow().composition_options(),
            self.state.borrow().transform,
        ));

        self.mark_as_dirty(canvas);
    }

    pub(super) fn mark_as_dirty(&self, canvas: Option<&HTMLCanvasElement>) {
        if let Some(canvas) = canvas {
            canvas.mark_as_dirty();
        }
    }

    /// It is used by DrawImage to calculate the size of the source and destination rectangles based
    /// on the drawImage call arguments
    /// source rectangle = area of the original image to be copied
    /// destination rectangle = area of the destination canvas where the source image is going to be drawn
    #[expect(clippy::too_many_arguments)]
    fn adjust_source_dest_rects(
        &self,
        image_size: Size2D<u32>,
        sx: f64,
        sy: f64,
        sw: f64,
        sh: f64,
        dx: f64,
        dy: f64,
        dw: f64,
        dh: f64,
    ) -> (Rect<f64>, Rect<f64>) {
        let image_rect = Rect::new(
            Point2D::zero(),
            Size2D::new(image_size.width, image_size.height),
        );

        // The source rectangle is the rectangle whose corners are the four points (sx, sy),
        // (sx+sw, sy), (sx+sw, sy+sh), (sx, sy+sh).
        let source_rect = Rect::new(
            Point2D::new(sx.min(sx + sw), sy.min(sy + sh)),
            Size2D::new(sw.abs(), sh.abs()),
        );

        // When the source rectangle is outside the source image,
        // the source rectangle must be clipped to the source image
        let source_rect_clipped = source_rect
            .intersection(&image_rect.to_f64())
            .unwrap_or(Rect::zero());

        // Width and height ratios between the non clipped and clipped source rectangles
        let width_ratio: f64 = source_rect_clipped.size.width / source_rect.size.width;
        let height_ratio: f64 = source_rect_clipped.size.height / source_rect.size.height;

        // When the source rectangle is outside the source image,
        // the destination rectangle must be clipped in the same proportion.
        let dest_rect_width_scaled: f64 = dw * width_ratio;
        let dest_rect_height_scaled: f64 = dh * height_ratio;

        // The destination rectangle is the rectangle whose corners are the four points (dx, dy),
        // (dx+dw, dy), (dx+dw, dy+dh), (dx, dy+dh).
        let dest_rect = Rect::new(
            Point2D::new(
                dx.min(dx + dest_rect_width_scaled),
                dy.min(dy + dest_rect_height_scaled),
            ),
            Size2D::new(dest_rect_width_scaled.abs(), dest_rect_height_scaled.abs()),
        );

        let source_rect = Rect::new(
            Point2D::new(source_rect_clipped.origin.x, source_rect_clipped.origin.y),
            Size2D::new(
                source_rect_clipped.size.width,
                source_rect_clipped.size.height,
            ),
        );

        (source_rect, dest_rect)
    }

    fn update_transform(&self, transform: Transform2D<f64>) {
        let mut state = self.state.borrow_mut();
        self.current_default_path
            .borrow_mut()
            .transform(state.transform.cast());
        state.transform = transform;
        if let Some(inverse) = transform.inverse() {
            self.current_default_path
                .borrow_mut()
                .transform(inverse.cast());
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-fillrect>
    pub(super) fn fill_rect(&self, x: f64, y: f64, width: f64, height: f64) {
        if let Some(rect) = self.create_drawable_rect(x, y, width, height) {
            let style = self
                .state
                .borrow()
                .fill_style
                .to_fill_or_stroke_style(self.color_space);
            self.send_canvas_command(CanvasCommand::FillRect(
                rect,
                style,
                self.state.borrow().shadow_options(self.color_space),
                self.state.borrow().composition_options(),
                self.state.borrow().transform,
            ));
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-clearrect>
    pub(super) fn clear_rect(&self, x: f64, y: f64, width: f64, height: f64) {
        if let Some(rect) = self.create_drawable_rect(x, y, width, height) {
            self.send_canvas_command(CanvasCommand::ClearRect(
                rect,
                self.state.borrow().transform,
            ));
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-strokerect>
    pub(super) fn stroke_rect(&self, x: f64, y: f64, width: f64, height: f64) {
        if let Some(rect) = self.create_drawable_rect(x, y, width, height) {
            let style = self
                .state
                .borrow()
                .stroke_style
                .to_fill_or_stroke_style(self.color_space);
            self.send_canvas_command(CanvasCommand::StrokeRect(
                rect,
                style,
                self.state.borrow().line_options(),
                self.state.borrow().shadow_options(self.color_space),
                self.state.borrow().composition_options(),
                self.state.borrow().transform,
            ));
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-shadowoffsetx>
    pub(super) fn shadow_offset_x(&self) -> f64 {
        self.state.borrow().shadow_offset_x
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-shadowoffsetx>
    pub(super) fn set_shadow_offset_x(&self, value: f64) {
        if !value.is_finite() || value == self.state.borrow().shadow_offset_x {
            return;
        }
        self.state.borrow_mut().shadow_offset_x = value;
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-shadowoffsety>
    pub(super) fn shadow_offset_y(&self) -> f64 {
        self.state.borrow().shadow_offset_y
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-shadowoffsety>
    pub(super) fn set_shadow_offset_y(&self, value: f64) {
        if !value.is_finite() || value == self.state.borrow().shadow_offset_y {
            return;
        }
        self.state.borrow_mut().shadow_offset_y = value;
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-shadowblur>
    pub(super) fn shadow_blur(&self) -> f64 {
        self.state.borrow().shadow_blur
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-shadowblur>
    pub(super) fn set_shadow_blur(&self, value: f64) {
        if !value.is_finite() || value < 0f64 || value == self.state.borrow().shadow_blur {
            return;
        }
        self.state.borrow_mut().shadow_blur = value;
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-shadowcolor>
    pub(super) fn shadow_color(&self) -> DOMString {
        let mut result = String::new();
        serialize(&self.state.borrow().shadow_color, &mut result).unwrap();
        DOMString::from(result)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-shadowcolor>
    pub(super) fn set_shadow_color(&self, canvas: Option<&HTMLCanvasElement>, value: DOMString) {
        if let Ok(rgba) = parse_color(canvas, &value) {
            self.state.borrow_mut().shadow_color = rgba;
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-filter>
    pub(super) fn filter(&self) -> DOMString {
        DOMString::from(self.state.borrow().filter_str.as_str())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-filter>
    pub(super) fn set_filter(&self, canvas: Option<&HTMLCanvasElement>, value: DOMString) {
        let Some((normalized, ops)) = parse_canvas_filter(canvas, &value.str()) else {
            return;
        };
        let changed = {
            let mut state = self.state.borrow_mut();
            let changed = state.filter_ops != ops;
            state.filter_str = normalized;
            state.filter_ops = ops.clone();
            changed
        };
        if changed {
            self.send_canvas_command(CanvasCommand::SetFilter(ops));
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-strokestyle>
    pub(super) fn stroke_style(&self) -> StringOrCanvasGradientOrCanvasPattern {
        match self.state.borrow().stroke_style {
            CanvasFillOrStrokeStyle::Color(ref rgba) => {
                let mut result = String::new();
                serialize(rgba, &mut result).unwrap();
                StringOrCanvasGradientOrCanvasPattern::String(DOMString::from(result))
            },
            CanvasFillOrStrokeStyle::Gradient(ref gradient) => {
                StringOrCanvasGradientOrCanvasPattern::CanvasGradient(DomRoot::from_ref(gradient))
            },
            CanvasFillOrStrokeStyle::Pattern(ref pattern) => {
                StringOrCanvasGradientOrCanvasPattern::CanvasPattern(DomRoot::from_ref(pattern))
            },
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-strokestyle>
    pub(super) fn set_stroke_style(
        &self,
        canvas: Option<&HTMLCanvasElement>,
        value: StringOrCanvasGradientOrCanvasPattern,
    ) {
        match value {
            StringOrCanvasGradientOrCanvasPattern::String(string) => {
                if let Ok(rgba) = parse_color(canvas, &string) {
                    self.state.borrow_mut().stroke_style = CanvasFillOrStrokeStyle::Color(rgba);
                }
            },
            StringOrCanvasGradientOrCanvasPattern::CanvasGradient(gradient) => {
                self.state.borrow_mut().stroke_style =
                    CanvasFillOrStrokeStyle::Gradient(Dom::from_ref(&*gradient));
            },
            StringOrCanvasGradientOrCanvasPattern::CanvasPattern(pattern) => {
                self.state.borrow_mut().stroke_style =
                    CanvasFillOrStrokeStyle::Pattern(Dom::from_ref(&*pattern));
                if !pattern.origin_is_clean() {
                    self.set_origin_clean(false);
                }
            },
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-strokestyle>
    pub(super) fn fill_style(&self) -> StringOrCanvasGradientOrCanvasPattern {
        match self.state.borrow().fill_style {
            CanvasFillOrStrokeStyle::Color(ref rgba) => {
                let mut result = String::new();
                serialize(rgba, &mut result).unwrap();
                StringOrCanvasGradientOrCanvasPattern::String(DOMString::from(result))
            },
            CanvasFillOrStrokeStyle::Gradient(ref gradient) => {
                StringOrCanvasGradientOrCanvasPattern::CanvasGradient(DomRoot::from_ref(gradient))
            },
            CanvasFillOrStrokeStyle::Pattern(ref pattern) => {
                StringOrCanvasGradientOrCanvasPattern::CanvasPattern(DomRoot::from_ref(pattern))
            },
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-strokestyle>
    pub(super) fn set_fill_style(
        &self,
        canvas: Option<&HTMLCanvasElement>,
        value: StringOrCanvasGradientOrCanvasPattern,
    ) {
        match value {
            StringOrCanvasGradientOrCanvasPattern::String(string) => {
                if let Ok(rgba) = parse_color(canvas, &string) {
                    self.state.borrow_mut().fill_style = CanvasFillOrStrokeStyle::Color(rgba);
                }
            },
            StringOrCanvasGradientOrCanvasPattern::CanvasGradient(gradient) => {
                self.state.borrow_mut().fill_style =
                    CanvasFillOrStrokeStyle::Gradient(Dom::from_ref(&*gradient));
            },
            StringOrCanvasGradientOrCanvasPattern::CanvasPattern(pattern) => {
                self.state.borrow_mut().fill_style =
                    CanvasFillOrStrokeStyle::Pattern(Dom::from_ref(&*pattern));
                if !pattern.origin_is_clean() {
                    self.set_origin_clean(false);
                }
            },
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-createlineargradient>
    pub(super) fn create_linear_gradient(
        &self,
        global: &GlobalScope,
        cx: &mut JSContext,
        x0: Finite<f64>,
        y0: Finite<f64>,
        x1: Finite<f64>,
        y1: Finite<f64>,
    ) -> DomRoot<CanvasGradient> {
        CanvasGradient::new(
            global,
            cx,
            CanvasGradientStyle::Linear(LinearGradientStyle::new(*x0, *y0, *x1, *y1, Vec::new())),
        )
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-createradialgradient>
    #[expect(clippy::too_many_arguments)]
    pub(super) fn create_radial_gradient(
        &self,
        global: &GlobalScope,
        cx: &mut JSContext,
        x0: Finite<f64>,
        y0: Finite<f64>,
        r0: Finite<f64>,
        x1: Finite<f64>,
        y1: Finite<f64>,
        r1: Finite<f64>,
    ) -> Fallible<DomRoot<CanvasGradient>> {
        if *r0 < 0. || *r1 < 0. {
            return Err(Error::IndexSize(None));
        }

        Ok(CanvasGradient::new(
            global,
            cx,
            CanvasGradientStyle::Radial(RadialGradientStyle::new(
                *x0,
                *y0,
                *r0,
                *x1,
                *y1,
                *r1,
                Vec::new(),
            )),
        ))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-createpattern>
    pub(super) fn create_pattern(
        &self,
        global: &GlobalScope,
        cx: &mut JSContext,
        image: CanvasImageSource,
        mut repetition: DOMString,
    ) -> Fallible<Option<DomRoot<CanvasPattern>>> {
        let snapshot = match image {
            CanvasImageSource::HTMLImageElement(ref image) => {
                // <https://html.spec.whatwg.org/multipage/#check-the-usability-of-the-image-argument>
                if !image.is_usable()? {
                    return Ok(None);
                }

                let mut snapshot = image
                    .get_raster_image_data()
                    .ok_or(Error::InvalidState(None))?;
                convert_snapshot_to_canvas_space(&mut snapshot, self.color_space);
                snapshot
            },
            CanvasImageSource::HTMLVideoElement(ref video) => {
                // <https://html.spec.whatwg.org/multipage/#check-the-usability-of-the-image-argument>
                if !video.is_usable() {
                    return Ok(None);
                }

                let mut snapshot = video
                    .get_current_frame_data()
                    .ok_or(Error::InvalidState(None))?;
                convert_snapshot_to_canvas_space(&mut snapshot, self.color_space);
                snapshot
            },
            CanvasImageSource::HTMLCanvasElement(ref canvas) => {
                // <https://html.spec.whatwg.org/multipage/#check-the-usability-of-the-image-argument>
                if canvas.get_size().is_empty() {
                    return Err(Error::InvalidState(None));
                }

                let mut snapshot = canvas.get_image_data().ok_or(Error::InvalidState(None))?;
                let src_cs = canvas.context().and_then(|context| match *context {
                    RenderingContext::Context2d(ref ctx) => Some(ctx.color_space()),
                    RenderingContext::Placeholder(ref ctx) => {
                        ctx.context().and_then(|c| match *c {
                            OffscreenRenderingContext::Context2d(ref ctx) => {
                                Some(ctx.color_space())
                            },
                            _ => None,
                        })
                    },
                    _ => None,
                });
                if let Some(src_cs) = src_cs {
                    convert_snapshot_color_space(&mut snapshot, src_cs, self.color_space);
                } else {
                    convert_snapshot_to_canvas_space(&mut snapshot, self.color_space);
                }
                snapshot
            },
            CanvasImageSource::ImageBitmap(ref bitmap) => {
                // <https://html.spec.whatwg.org/multipage/#check-the-usability-of-the-image-argument>
                if bitmap.is_detached() {
                    return Err(Error::InvalidState(None));
                }

                let mut snapshot = bitmap
                    .bitmap_data()
                    .clone()
                    .ok_or(Error::InvalidState(None))?;
                convert_snapshot_to_canvas_space(&mut snapshot, self.color_space);
                snapshot
            },
            CanvasImageSource::OffscreenCanvas(ref canvas) => {
                // <https://html.spec.whatwg.org/multipage/#check-the-usability-of-the-image-argument>
                if canvas.get_size().is_empty() {
                    return Err(Error::InvalidState(None));
                }

                let mut snapshot = canvas.get_image_data().ok_or(Error::InvalidState(None))?;
                let src_cs = canvas.context().and_then(|context| match *context {
                    OffscreenRenderingContext::Context2d(ref ctx) => Some(ctx.color_space()),
                    _ => None,
                });
                if let Some(src_cs) = src_cs {
                    convert_snapshot_color_space(&mut snapshot, src_cs, self.color_space);
                } else {
                    convert_snapshot_to_canvas_space(&mut snapshot, self.color_space);
                }
                snapshot
            },
            CanvasImageSource::CSSStyleValue(ref value) => {
                let mut snapshot = value
                    .get_url(self.base_url.clone())
                    .and_then(|url| self.fetch_image_data(url, None))
                    .ok_or(Error::InvalidState(None))?;
                convert_snapshot_to_canvas_space(&mut snapshot, self.color_space);
                snapshot
            },
        };

        if repetition.is_empty() {
            repetition.push_str("repeat");
        }

        if let Ok(rep) = RepetitionStyle::from_str(&repetition.str()) {
            let size = snapshot.size();
            Ok(Some(CanvasPattern::new(
                global,
                cx,
                snapshot,
                size.cast(),
                rep,
                self.is_origin_clean(image),
            )))
        } else {
            Err(Error::Syntax(None))
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-save>
    pub(super) fn save(&self) {
        self.saved_states
            .borrow_mut()
            .push(self.state.borrow().clone());
    }

    #[cfg_attr(crown, expect(crown::unrooted_must_root))]
    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-restore>
    pub(super) fn restore(&self) {
        let mut saved_states = self.saved_states.borrow_mut();
        if let Some(state) = saved_states.pop() {
            let clips_to_pop = self.state.borrow().clips_pushed;
            if clips_to_pop != 0 {
                self.send_canvas_command(CanvasCommand::PopClips(clips_to_pop));
            }
            let filter_changed = self.state.borrow().filter_ops != state.filter_ops;
            self.state.borrow_mut().clone_from(&state);
            if filter_changed {
                let ops = self.state.borrow().filter_ops.clone();
                self.send_canvas_command(CanvasCommand::SetFilter(ops));
            }
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-globalalpha>
    pub(super) fn global_alpha(&self) -> f64 {
        self.state.borrow().global_alpha
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-globalalpha>
    pub(super) fn set_global_alpha(&self, alpha: f64) {
        if !alpha.is_finite() || !(0.0..=1.0).contains(&alpha) {
            return;
        }

        self.state.borrow_mut().global_alpha = alpha;
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-globalcompositeoperation>
    pub(super) fn global_composite_operation(&self) -> DOMString {
        match self.state.borrow().global_composition {
            CompositionOrBlending::Composition(op) => DOMString::from(op.to_string()),
            CompositionOrBlending::Blending(op) => DOMString::from(op.to_string()),
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-globalcompositeoperation>
    pub(super) fn set_global_composite_operation(&self, op_str: DOMString) {
        if let Ok(op) = CompositionOrBlending::from_str(&op_str.str()) {
            self.state.borrow_mut().global_composition = op;
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-imagesmoothingenabled>
    pub(super) fn image_smoothing_enabled(&self) -> bool {
        self.state.borrow().image_smoothing_enabled
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-imagesmoothingenabled>
    pub(super) fn set_image_smoothing_enabled(&self, value: bool) {
        self.state.borrow_mut().image_smoothing_enabled = value;
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-filltext>
    #[expect(clippy::too_many_arguments)]
    pub(super) fn fill_text(
        &self,
        cx: &mut JSContext,
        global_scope: &GlobalScope,
        canvas: Option<&HTMLCanvasElement>,
        text: DOMString,
        x: f64,
        y: f64,
        max_width: Option<f64>,
    ) {
        // Step 1: If any of the arguments are infinite or NaN, then return.
        if !x.is_finite() ||
            !y.is_finite() ||
            max_width.is_some_and(|max_width| !max_width.is_finite())
        {
            return;
        }

        if self.state.borrow().font_style.is_none() {
            self.set_font(cx, canvas, CanvasContextState::DEFAULT_FONT_STYLE.into())
        }
        // This may be `None` if if this is offscreen canvas, in which case just use
        // the initial values for the text style.
        let size = self.font_style().font_size.computed_size().px() as f64;

        let Some((bounds, text_run)) = self.text_with_size(
            global_scope,
            canvas,
            &text.str(),
            Point2D::new(x, y),
            size,
            max_width,
        ) else {
            return;
        };
        self.send_canvas_command(CanvasCommand::FillText(
            bounds,
            text_run,
            self.state
                .borrow()
                .fill_style
                .to_fill_or_stroke_style(self.color_space),
            self.state.borrow().shadow_options(self.color_space),
            self.state.borrow().composition_options(),
            self.state.borrow().transform,
        ));
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-stroketext>
    #[expect(clippy::too_many_arguments)]
    pub(super) fn stroke_text(
        &self,
        cx: &mut JSContext,
        global_scope: &GlobalScope,
        canvas: Option<&HTMLCanvasElement>,
        text: DOMString,
        x: f64,
        y: f64,
        max_width: Option<f64>,
    ) {
        // Step 1: If any of the arguments are infinite or NaN, then return.
        if !x.is_finite() ||
            !y.is_finite() ||
            max_width.is_some_and(|max_width| !max_width.is_finite())
        {
            return;
        }

        if self.state.borrow().font_style.is_none() {
            self.set_font(cx, canvas, CanvasContextState::DEFAULT_FONT_STYLE.into())
        }
        // This may be `None` if if this is offscreen canvas, in which case just use
        // the initial values for the text style.
        let size = self.font_style().font_size.computed_size().px() as f64;

        let Some((bounds, text_run)) = self.text_with_size(
            global_scope,
            canvas,
            &text.str(),
            Point2D::new(x, y),
            size,
            max_width,
        ) else {
            return;
        };
        self.send_canvas_command(CanvasCommand::StrokeText(
            bounds,
            text_run,
            self.state
                .borrow()
                .stroke_style
                .to_fill_or_stroke_style(self.color_space),
            self.state.borrow().line_options(),
            self.state.borrow().shadow_options(self.color_space),
            self.state.borrow().composition_options(),
            self.state.borrow().transform,
        ));
    }

    /// <https://html.spec.whatwg.org/multipage/#text-preparation-algorithm>
    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-measuretext>
    /// <https://html.spec.whatwg.org/multipage/#textmetrics>
    pub(super) fn measure_text(
        &self,
        global: &GlobalScope,
        canvas: Option<&HTMLCanvasElement>,
        text: DOMString,
        cx: &mut JSContext,
    ) -> DomRoot<TextMetrics> {
        // > Step 1: If maxWidth was provided but is less than or equal to zero or equal to NaN, then return an empty array.0
        // Max width is not provided for `measureText()`.

        // > Step 2: Replace all ASCII whitespace in text with U+0020 SPACE characters.
        let text = replace_ascii_whitespace(&text.str());

        // > Step 3: Let font be the current font of target, as given by that object's font
        // > attribute.
        if self.state.borrow().font_style.is_none() {
            self.set_font(cx, canvas, CanvasContextState::DEFAULT_FONT_STYLE.into());
        }

        let font_context = &global.font_context();
        let font_style = self.font_style();
        let font_group = font_context.font_group(font_style);
        let Some(font) = font_group.first(font_context) else {
            warn!("Could not measure canvas text, because there was no first font.");
            return TextMetrics::new(global, cx, 0., 0., 0., 0., 0., 0., 0., 0., 0., 0., 0., 0.);
        };
        let ascent = font.metrics().ascent.to_f64_px();
        let descent = font.metrics().descent.to_f64_px();
        let runs = self.build_unshaped_text_runs(font_context, &text, &font_group);

        let mut total_advance = 0.0;
        let shaped_runs: Vec<_> = runs
            .into_iter()
            .filter_map(|unshaped_text_run| {
                let text_run = unshaped_text_run.into_shaped_text_run(total_advance)?;
                total_advance += text_run.advance;
                Some(text_run)
            })
            .collect();

        let bounding_box = shaped_runs
            .iter()
            .map(|text_run| text_run.bounds)
            .reduce(|a, b| a.union(&b))
            .unwrap_or_default();

        let baseline = font.baseline().unwrap_or_else(|| FontBaseline {
            hanging_baseline: (ascent * HANGING_BASELINE_DEFAULT) as f32,
            ideographic_baseline: (-descent * IDEOGRAPHIC_BASELINE_DEFAULT) as f32,
            alphabetic_baseline: 0.,
        });
        let ideographic_baseline = baseline.ideographic_baseline as f64;
        let alphabetic_baseline = baseline.alphabetic_baseline as f64;
        let hanging_baseline = baseline.hanging_baseline as f64;

        let anchor_x = match self.resolved_text_align(canvas) {
            CanvasTextAlign::Right => total_advance,
            CanvasTextAlign::Center => total_advance / 2.,
            _ => 0.,
        } as f64;
        let state = self.state.borrow();
        let anchor_y = match state.text_baseline {
            CanvasTextBaseline::Top => ascent,
            CanvasTextBaseline::Hanging => hanging_baseline,
            CanvasTextBaseline::Ideographic => ideographic_baseline,
            CanvasTextBaseline::Middle => (ascent - descent) / 2.,
            CanvasTextBaseline::Alphabetic => alphabetic_baseline,
            CanvasTextBaseline::Bottom => -descent,
        };

        TextMetrics::new(
            global,
            cx,
            total_advance as f64,
            anchor_x - bounding_box.min_x(),
            bounding_box.max_x() - anchor_x,
            bounding_box.max_y() - anchor_y,
            anchor_y - bounding_box.min_y(),
            ascent - anchor_y,
            descent + anchor_y,
            ascent - anchor_y,
            descent + anchor_y,
            hanging_baseline - anchor_y,
            alphabetic_baseline - anchor_y,
            ideographic_baseline - anchor_y,
        )
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-font>
    pub(super) fn set_font(
        &self,
        cx: &mut JSContext,
        canvas: Option<&HTMLCanvasElement>,
        value: DOMString,
    ) {
        let resolved_font_style = match canvas {
            Some(element) => {
                let node = element.upcast::<Node>();
                let window = element.owner_window();
                window.resolved_font_style_query(cx, node, String::from(value))
            },
            None => resolve_offscreen_font(&value.str()),
        };
        let Some(resolved_font_style) = resolved_font_style else {
            // This will happen when there is a syntax error.
            return;
        };
        self.state.borrow_mut().font_style = Some(resolved_font_style);
    }

    fn font_style(&self) -> ServoArc<Font> {
        self.state
            .borrow()
            .font_style
            .clone()
            .unwrap_or_else(|| ServoArc::new(default_canvas_font()))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-font>
    pub(super) fn font(&self) -> DOMString {
        self.state.borrow().font_style.as_ref().map_or_else(
            || CanvasContextState::DEFAULT_FONT_STYLE.into(),
            |style| {
                let mut result = String::new();
                serialize_font(style, &mut result).unwrap();
                DOMString::from(result)
            },
        )
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-textalign>
    pub(super) fn text_align(&self) -> CanvasTextAlign {
        self.state.borrow().text_align
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-textalign>
    pub(super) fn set_text_align(&self, value: CanvasTextAlign) {
        self.state.borrow_mut().text_align = value;
    }

    pub(super) fn text_baseline(&self) -> CanvasTextBaseline {
        self.state.borrow().text_baseline
    }

    pub(super) fn set_text_baseline(&self, value: CanvasTextBaseline) {
        self.state.borrow_mut().text_baseline = value;
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-direction>
    pub(super) fn direction(&self) -> CanvasDirection {
        self.state.borrow().direction
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-direction>
    pub(super) fn set_direction(&self, value: CanvasDirection) {
        self.state.borrow_mut().direction = value;
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-linewidth>
    pub(super) fn line_width(&self) -> f64 {
        self.state.borrow().line_width
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-linewidth>
    pub(super) fn set_line_width(&self, width: f64) {
        if !width.is_finite() || width <= 0.0 {
            return;
        }

        self.state.borrow_mut().line_width = width;
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-linecap>
    pub(super) fn line_cap(&self) -> CanvasLineCap {
        match self.state.borrow().line_cap {
            LineCapStyle::Butt => CanvasLineCap::Butt,
            LineCapStyle::Round => CanvasLineCap::Round,
            LineCapStyle::Square => CanvasLineCap::Square,
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-linecap>
    pub(super) fn set_line_cap(&self, cap: CanvasLineCap) {
        let line_cap = match cap {
            CanvasLineCap::Butt => LineCapStyle::Butt,
            CanvasLineCap::Round => LineCapStyle::Round,
            CanvasLineCap::Square => LineCapStyle::Square,
        };
        self.state.borrow_mut().line_cap = line_cap;
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-linejoin>
    pub(super) fn line_join(&self) -> CanvasLineJoin {
        match self.state.borrow().line_join {
            LineJoinStyle::Round => CanvasLineJoin::Round,
            LineJoinStyle::Bevel => CanvasLineJoin::Bevel,
            LineJoinStyle::Miter => CanvasLineJoin::Miter,
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-linejoin>
    pub(super) fn set_line_join(&self, join: CanvasLineJoin) {
        let line_join = match join {
            CanvasLineJoin::Round => LineJoinStyle::Round,
            CanvasLineJoin::Bevel => LineJoinStyle::Bevel,
            CanvasLineJoin::Miter => LineJoinStyle::Miter,
        };
        self.state.borrow_mut().line_join = line_join;
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-miterlimit>
    pub(super) fn miter_limit(&self) -> f64 {
        self.state.borrow().miter_limit
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-miterlimit>
    pub(super) fn set_miter_limit(&self, limit: f64) {
        if !limit.is_finite() || limit <= 0.0 {
            return;
        }

        self.state.borrow_mut().miter_limit = limit;
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-getlinedash>
    pub(super) fn line_dash(&self) -> Vec<f64> {
        // > return a sequence whose values are the values of
        // > the object's dash list, in the same order.
        self.state.borrow().line_dash.clone()
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-setlinedash>
    pub(super) fn set_line_dash(&self, segments: Vec<f64>) {
        // > If any value in segments is not finite (e.g. an Infinity or a NaN value),
        // > or if any value is negative (less than zero), then return (without throwing
        // > an exception; user agents could show a message on a developer console,
        // > though, as that would be helpful for debugging).
        if segments
            .iter()
            .any(|segment| !segment.is_finite() || *segment < 0.0)
        {
            return;
        }

        // > If the number of elements in segments is odd, then let segments
        // > be the concatenation of two copies of segments.
        let mut line_dash: Vec<_> = segments.clone();
        if segments.len() & 1 == 1 {
            line_dash.extend(line_dash.clone());
        }

        // > Let the object's dash list be segments.
        self.state.borrow_mut().line_dash = line_dash.clone();
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-linedashoffset>
    pub(super) fn line_dash_offset(&self) -> f64 {
        // > On getting, it must return the current value.
        self.state.borrow().line_dash_offset
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-linedashoffset?
    pub(super) fn set_line_dash_offset(&self, offset: f64) {
        // > On setting, infinite and NaN values must be ignored,
        // > leaving the value unchanged;
        if !offset.is_finite() {
            return;
        }

        // > other values must change the current value to the new value.
        self.state.borrow_mut().line_dash_offset = offset;
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-createimagedata>
    pub(super) fn create_image_data(
        &self,
        cx: &mut JSContext,
        global: &GlobalScope,
        sw: i32,
        sh: i32,
        settings: &ImageDataSettings,
    ) -> Fallible<DomRoot<ImageData>> {
        if sw == 0 || sh == 0 {
            return Err(Error::IndexSize(None));
        }
        let target_cs = settings.colorSpace.unwrap_or(self.color_space);
        ImageData::new_with_color_space(
            cx,
            global,
            sw.unsigned_abs(),
            sh.unsigned_abs(),
            None,
            target_cs,
        )
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-createimagedata>
    pub(super) fn create_image_data_(
        &self,
        cx: &mut JSContext,
        global: &GlobalScope,
        imagedata: &ImageData,
    ) -> Fallible<DomRoot<ImageData>> {
        ImageData::new_with_color_space(
            cx,
            global,
            imagedata.Width(),
            imagedata.Height(),
            None,
            imagedata.ColorSpace(),
        )
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-getimagedata>
    #[expect(clippy::too_many_arguments)]
    pub(super) fn get_image_data(
        &self,
        cx: &mut JSContext,
        canvas_size: Size2D<u32>,
        global: &GlobalScope,
        sx: i32,
        sy: i32,
        sw: i32,
        sh: i32,
        settings: &ImageDataSettings,
    ) -> Fallible<DomRoot<ImageData>> {
        // FIXME(nox): There are many arithmetic operations here that can
        // overflow or underflow, this should probably be audited.

        if sw == 0 || sh == 0 {
            return Err(Error::IndexSize(None));
        }

        if !self.origin_is_clean() {
            return Err(Error::Security(None));
        }

        let target_cs = settings.colorSpace.unwrap_or(self.color_space);
        let (origin, size) = adjust_size_sign(Point2D::new(sx, sy), Size2D::new(sw, sh));
        let read_rect = match pixels::clip(origin, size.to_u32(), canvas_size) {
            Some(rect) => rect,
            None => {
                // All the pixels are outside the canvas surface.
                return ImageData::new_with_color_space(
                    cx,
                    global,
                    size.width,
                    size.height,
                    None,
                    target_cs,
                );
            },
        };

        let data = if self.is_paintable() {
            let (sender, receiver) = generic_channel::channel().unwrap();
            self.send_canvas_command_immediate(CanvasCommand::GetImageData(
                Some(read_rect),
                sender,
            ));

            let Ok(shared) = receiver.recv() else {
                return ImageData::new_with_color_space(
                    cx,
                    global,
                    size.width,
                    size.height,
                    None,
                    target_cs,
                );
            };
            let mut snapshot = shared.to_owned();
            snapshot.transform(
                SnapshotAlphaMode::Transparent {
                    premultiplied: false,
                },
                SnapshotPixelFormat::RGBA,
            );
            if self.color_type == CanvasColorType::Unorm8 {
                convert_snapshot_style_color_space(
                    &mut snapshot,
                    storage_color_space(self.color_space),
                    predefined_to_style_color_space(target_cs),
                );
            }
            Some(snapshot.into())
        } else {
            None
        };

        ImageData::new_with_color_space(cx, global, size.width, size.height, data, target_cs)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-putimagedata>
    pub(super) fn put_image_data(
        &self,
        no_gc: &NoGC,
        canvas_size: Size2D<u32>,
        imagedata: &ImageData,
        dx: i32,
        dy: i32,
    ) {
        self.put_image_data_(
            no_gc,
            canvas_size,
            imagedata,
            dx,
            dy,
            0,
            0,
            imagedata.Width() as i32,
            imagedata.Height() as i32,
        )
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-putimagedata>
    #[expect(clippy::too_many_arguments)]
    pub(super) fn put_image_data_(
        &self,
        no_gc: &NoGC,
        canvas_size: Size2D<u32>,
        imagedata: &ImageData,
        dx: i32,
        dy: i32,
        dirty_x: i32,
        dirty_y: i32,
        dirty_width: i32,
        dirty_height: i32,
    ) {
        if !self.is_paintable() {
            return;
        }

        // FIXME(nox): There are many arithmetic operations here that can
        // overflow or underflow, this should probably be audited.

        let imagedata_size = Size2D::new(imagedata.Width(), imagedata.Height());
        if imagedata_size.area() == 0 {
            return;
        }

        // Step 1.
        // Done later.

        // Step 2.
        // TODO: throw InvalidState if buffer is detached.

        // Steps 3-6.
        let (src_origin, src_size) = adjust_size_sign(
            Point2D::new(dirty_x, dirty_y),
            Size2D::new(dirty_width, dirty_height),
        );
        let src_rect = match pixels::clip(src_origin, src_size.to_u32(), imagedata_size.to_u32()) {
            Some(rect) => rect,
            None => return,
        };
        let (dst_origin, _) = adjust_size_sign(
            Point2D::new(dirty_x.saturating_add(dx), dirty_y.saturating_add(dy)),
            Size2D::new(dirty_width, dirty_height),
        );
        // By clipping to the canvas surface, we avoid sending any pixel
        // that would fall outside it.
        let dst_rect = match pixels::clip(dst_origin, src_rect.size, canvas_size) {
            Some(rect) => rect,
            None => return,
        };

        // Step 7.
        let mut snapshot =
            imagedata.get_snapshot_rect(no_gc, Rect::new(src_rect.origin, dst_rect.size));
        if self.color_type == CanvasColorType::Unorm8 {
            convert_snapshot_style_color_space(
                &mut snapshot,
                predefined_to_style_color_space(imagedata.ColorSpace()),
                storage_color_space(self.color_space),
            );
        }
        // Flushing is not required for correctness, but optimization heuristics for heavy command.
        self.send_canvas_command_immediate(CanvasCommand::PutImageData(
            dst_rect,
            snapshot.into_shared(),
        ));
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-drawimage>
    pub(super) fn draw_image(
        &self,
        canvas: Option<&HTMLCanvasElement>,
        image: CanvasImageSource,
        dx: f64,
        dy: f64,
    ) -> ErrorResult {
        if !(dx.is_finite() && dy.is_finite()) {
            return Ok(());
        }

        self.draw_image_internal(canvas, image, 0f64, 0f64, None, None, dx, dy, None, None)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-drawimage>
    pub(super) fn draw_image_(
        &self,
        canvas: Option<&HTMLCanvasElement>,
        image: CanvasImageSource,
        dx: f64,
        dy: f64,
        dw: f64,
        dh: f64,
    ) -> ErrorResult {
        if !(dx.is_finite() && dy.is_finite() && dw.is_finite() && dh.is_finite()) {
            return Ok(());
        }

        self.draw_image_internal(
            canvas,
            image,
            0f64,
            0f64,
            None,
            None,
            dx,
            dy,
            Some(dw),
            Some(dh),
        )
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-drawimage>
    #[expect(clippy::too_many_arguments)]
    pub(super) fn draw_image__(
        &self,
        canvas: Option<&HTMLCanvasElement>,
        image: CanvasImageSource,
        sx: f64,
        sy: f64,
        sw: f64,
        sh: f64,
        dx: f64,
        dy: f64,
        dw: f64,
        dh: f64,
    ) -> ErrorResult {
        if !(sx.is_finite() &&
            sy.is_finite() &&
            sw.is_finite() &&
            sh.is_finite() &&
            dx.is_finite() &&
            dy.is_finite() &&
            dw.is_finite() &&
            dh.is_finite())
        {
            return Ok(());
        }

        self.draw_image_internal(
            canvas,
            image,
            sx,
            sy,
            Some(sw),
            Some(sh),
            dx,
            dy,
            Some(dw),
            Some(dh),
        )
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-beginpath>
    pub(super) fn begin_path(&self) {
        *self.current_default_path.borrow_mut() = Path::new();
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-fill>
    pub(super) fn fill(&self, fill_rule: CanvasFillRule) {
        let path = self.current_default_path.borrow().clone();
        self.fill_(path, fill_rule);
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-fill>
    pub(super) fn fill_(&self, path: Path, fill_rule: CanvasFillRule) {
        let style = self
            .state
            .borrow()
            .fill_style
            .to_fill_or_stroke_style(self.color_space);
        self.send_canvas_command(CanvasCommand::FillPath(
            style,
            path,
            fill_rule.convert(),
            self.state.borrow().shadow_options(self.color_space),
            self.state.borrow().composition_options(),
            self.state.borrow().transform,
        ));
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-stroke>
    pub(super) fn stroke(&self) {
        let path = self.current_default_path.borrow().clone();
        self.stroke_(path);
    }

    pub(super) fn stroke_(&self, path: Path) {
        let style = self
            .state
            .borrow()
            .stroke_style
            .to_fill_or_stroke_style(self.color_space);
        self.send_canvas_command(CanvasCommand::StrokePath(
            path,
            style,
            self.state.borrow().line_options(),
            self.state.borrow().shadow_options(self.color_space),
            self.state.borrow().composition_options(),
            self.state.borrow().transform,
        ));
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-clip>
    pub(super) fn clip(&self, fill_rule: CanvasFillRule) {
        let path = self.current_default_path.borrow().clone();
        self.clip_(path, fill_rule);
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-clip>
    pub(super) fn clip_(&self, path: Path, fill_rule: CanvasFillRule) {
        self.state.borrow_mut().clips_pushed += 1;
        self.send_canvas_command(CanvasCommand::ClipPath(
            path,
            fill_rule.convert(),
            self.state.borrow().transform,
        ));
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-ispointinpath>
    pub(super) fn is_point_in_path(
        &self,
        global: &GlobalScope,
        x: f64,
        y: f64,
        fill_rule: CanvasFillRule,
    ) -> bool {
        let mut path = self.current_default_path.borrow().clone();
        path.transform(self.state.borrow().transform.cast());
        self.is_point_in_path_(global, path, x, y, fill_rule)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-ispointinpath>
    pub(super) fn is_point_in_path_(
        &self,
        _global: &GlobalScope,
        path: Path,
        x: f64,
        y: f64,
        fill_rule: CanvasFillRule,
    ) -> bool {
        let fill_rule = match fill_rule {
            CanvasFillRule::Nonzero => FillRule::Nonzero,
            CanvasFillRule::Evenodd => FillRule::Evenodd,
        };
        path.is_point_in_path(x, y, fill_rule)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-scale>
    pub(super) fn scale(&self, x: f64, y: f64) {
        if !(x.is_finite() && y.is_finite()) {
            return;
        }

        let transform = self.state.borrow().transform;
        self.update_transform(transform.pre_scale(x, y))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-rotate>
    pub(super) fn rotate(&self, angle: f64) {
        if angle == 0.0 || !angle.is_finite() {
            return;
        }

        let (sin, cos) = (angle.sin(), angle.cos());
        let transform = self.state.borrow().transform;
        self.update_transform(Transform2D::new(cos, sin, -sin, cos, 0.0, 0.0).then(&transform))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-translate>
    pub(super) fn translate(&self, x: f64, y: f64) {
        if !(x.is_finite() && y.is_finite()) {
            return;
        }

        let transform = self.state.borrow().transform;
        self.update_transform(transform.pre_translate(vec2(x, y)))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-transform>
    pub(super) fn transform(&self, a: f64, b: f64, c: f64, d: f64, e: f64, f: f64) {
        if !(a.is_finite() &&
            b.is_finite() &&
            c.is_finite() &&
            d.is_finite() &&
            e.is_finite() &&
            f.is_finite())
        {
            return;
        }

        let transform = self.state.borrow().transform;
        self.update_transform(Transform2D::new(a, b, c, d, e, f).then(&transform))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-gettransform>
    pub(super) fn get_transform(
        &self,
        global: &GlobalScope,
        cx: &mut JSContext,
    ) -> DomRoot<DOMMatrix> {
        let transform = self.state.safe_borrow_mut(cx.no_gc()).transform;
        DOMMatrix::new(cx, global, true, transform.to_3d())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-settransform>
    pub(super) fn set_transform(&self, a: f64, b: f64, c: f64, d: f64, e: f64, f: f64) {
        // Step 1. If any of the arguments are infinite or NaN, then return.
        if !a.is_finite() ||
            !b.is_finite() ||
            !c.is_finite() ||
            !d.is_finite() ||
            !e.is_finite() ||
            !f.is_finite()
        {
            return;
        }

        // Step 2. Reset the current transformation matrix to the matrix described by:
        self.update_transform(Transform2D::new(a, b, c, d, e, f))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-settransform-matrix>
    pub(super) fn set_transform_(&self, transform: &DOMMatrix2DInit) -> ErrorResult {
        // Step 1. Let matrix be the result of creating a DOMMatrix from the 2D
        // dictionary transform.
        let matrix = dommatrix2dinit_to_matrix(transform)?;

        // Step 2. If one or more of matrix's m11 element, m12 element, m21
        // element, m22 element, m41 element, or m42 element are infinite or
        // NaN, then return.
        if !matrix.m11.is_finite() ||
            !matrix.m12.is_finite() ||
            !matrix.m21.is_finite() ||
            !matrix.m22.is_finite() ||
            !matrix.m31.is_finite() ||
            !matrix.m32.is_finite()
        {
            return Ok(());
        }

        // Step 3. Reset the current transformation matrix to matrix.
        self.update_transform(matrix.cast());
        Ok(())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-resettransform>
    pub(super) fn reset_transform(&self) {
        self.update_transform(Transform2D::identity())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-closepath>
    pub(super) fn close_path(&self) {
        self.current_default_path.borrow_mut().close_path();
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-moveto>
    pub(super) fn move_to(&self, x: f64, y: f64) {
        self.current_default_path.borrow_mut().move_to(x, y);
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-lineto>
    pub(super) fn line_to(&self, x: f64, y: f64) {
        self.current_default_path.borrow_mut().line_to(x, y);
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-rect>
    pub(super) fn rect(&self, x: f64, y: f64, width: f64, height: f64) {
        self.current_default_path
            .borrow_mut()
            .rect(x, y, width, height);
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-roundrect>
    pub(super) fn round_rect(
        &self,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        radii: UnrestrictedDoubleOrDOMPointInitOrUnrestrictedDoubleOrDOMPointInitSequence,
    ) -> ErrorResult {
        let radii = round_rect_radii(&radii);
        self.current_default_path
            .borrow_mut()
            .round_rect(x, y, width, height, &radii)
            .map_err(round_rect_error)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-quadraticcurveto>
    pub(super) fn quadratic_curve_to(&self, cpx: f64, cpy: f64, x: f64, y: f64) {
        self.current_default_path
            .borrow_mut()
            .quadratic_curve_to(cpx, cpy, x, y);
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-beziercurveto>
    pub(super) fn bezier_curve_to(
        &self,
        cp1x: f64,
        cp1y: f64,
        cp2x: f64,
        cp2y: f64,
        x: f64,
        y: f64,
    ) {
        self.current_default_path
            .borrow_mut()
            .bezier_curve_to(cp1x, cp1y, cp2x, cp2y, x, y);
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-arc>
    pub(super) fn arc(
        &self,
        x: f64,
        y: f64,
        r: f64,
        start: f64,
        end: f64,
        ccw: bool,
    ) -> ErrorResult {
        self.current_default_path
            .borrow_mut()
            .arc(x, y, r, start, end, ccw)
            .map_err(|_| Error::IndexSize(None))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-arcto>
    pub(super) fn arc_to(&self, cp1x: f64, cp1y: f64, cp2x: f64, cp2y: f64, r: f64) -> ErrorResult {
        self.current_default_path
            .borrow_mut()
            .arc_to(cp1x, cp1y, cp2x, cp2y, r)
            .map_err(|_| Error::IndexSize(None))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-context-2d-ellipse>
    #[expect(clippy::too_many_arguments)]
    pub(super) fn ellipse(
        &self,
        x: f64,
        y: f64,
        rx: f64,
        ry: f64,
        rotation: f64,
        start: f64,
        end: f64,
        ccw: bool,
    ) -> ErrorResult {
        self.current_default_path
            .borrow_mut()
            .ellipse(x, y, rx, ry, rotation, start, end, ccw)
            .map_err(|_| Error::IndexSize(None))
    }

    fn text_with_size(
        &self,
        global_scope: &GlobalScope,
        canvas: Option<&HTMLCanvasElement>,
        text: &str,
        origin: Point2D<f64>,
        size: f64,
        max_width: Option<f64>,
    ) -> Option<(Rect<f64>, Vec<TextRun>)> {
        let font_context = &global_scope.font_context();

        // Step 1: If maxWidth was provided but is less than or equal to zero or equal to NaN, then return an empty array.
        if max_width.is_some_and(|max_width| max_width.is_nan() || max_width <= 0.) {
            return None;
        }

        // > Step 2: Replace all ASCII whitespace in text with U+0020 SPACE characters.
        let text = replace_ascii_whitespace(text);

        // > Step 3: Let font be the current font of target, as given by that object's font
        // > attribute.
        let font_style = self.font_style();
        let font_group = font_context.font_group_with_size(font_style, Au::from_f64_px(size));
        let Some(first_font) = font_group.first(font_context) else {
            warn!("Could not render canvas text, because there was no first font.");
            return None;
        };

        let runs = self.build_unshaped_text_runs(font_context, &text, &font_group);

        // TODO: This doesn't do any kind of line layout at all. In particular, there needs
        // to be some alignment along a baseline and also support for bidi text.
        let mut total_advance = 0.0;
        let mut shaped_runs: Vec<_> = runs
            .into_iter()
            .filter_map(|unshaped_text_run| {
                let text_run = unshaped_text_run.into_shaped_text_run(total_advance)?;
                total_advance += text_run.advance;
                Some(text_run)
            })
            .collect();

        // > Step 6: If maxWidth was provided and the hypothetical width of the inline box in the
        // > hypothetical line box is greater than maxWidth CSS pixels, then change font to have a
        // > more condensed font (if one is available or if a reasonably readable one can be
        // > synthesized by applying a horizontal scale factor to the font) or a smaller font, and
        // > return to the previous step.
        //
        // TODO: We only try decreasing the font size here. Eventually it would make sense to use
        // other methods to try to decrease the size, such as finding a narrower font or decreasing
        // spacing.
        let total_advance = total_advance as f64;
        if let Some(max_width) = max_width {
            let new_size = (max_width / total_advance * size).floor().max(5.);
            if total_advance > max_width && new_size != size {
                return self.text_with_size(
                    global_scope,
                    canvas,
                    &text,
                    origin,
                    new_size,
                    Some(max_width),
                );
            }
        }

        // > Step 7: Find the anchor point for the line of text.
        let start = self.find_anchor_point_for_line_of_text(
            canvas,
            origin,
            first_font.metrics(),
            total_advance,
        );

        // > Step 8: Let result be an array constructed by iterating over each glyph in the inline box
        // > from left to right (if any), adding to the array, for each glyph, the shape of the glyph
        // > as it is in the inline box, positioned on a coordinate space using CSS pixels with its
        // > origin is at the anchor point.
        let mut bounds = None;
        for text_run in shaped_runs.iter_mut() {
            for glyph_and_position in text_run.glyphs_and_positions.iter_mut() {
                glyph_and_position.point += Vector2D::new(start.x as f32, start.y as f32);
            }
            bounds = Some(bounds.map_or(text_run.bounds, |b: Rect<f64>| b.union(&text_run.bounds)));
        }

        Some((
            bounds
                .unwrap_or_default()
                .translate(start.to_vector().cast_unit()),
            shaped_runs,
        ))
    }

    fn build_unshaped_text_runs<'text>(
        &self,
        font_context: &FontContext,
        text: &'text str,
        font_group: &FontGroup,
    ) -> Vec<UnshapedTextRun<'text>> {
        let mut runs = Vec::new();
        // TODO: canvas also has experimental `lang` attribute (https://developer.mozilla.org/en-US/docs/Web/API/CanvasRenderingContext2D/lang),
        // which Servo doesn't support yet. When this attribute is supported, some changes may be needed here.
        let x_language = self.font_style()._x_lang.clone();
        let language = x_language.0.parse().unwrap_or(Language::UNKNOWN);
        let mut current_text_run = UnshapedTextRun::new(language);
        let mut current_text_run_start_index = 0;

        // Variation Selectors (U+FE00–U+FE0F) and Variation Selectors Supplement (U+E0100–U+E01EF)
        // are used to select specific glyph variants (e.g., text vs. emoji presentation).
        // They must be attached to the preceding base character and do not start new runs.
        // - VS1–VS16 (U+FE00..U+FE0F) in the Variation Selectors block.
        // - VS17–VS256 (U+E0100..U+E01EF) in the Variation Selectors Supplement block.
        fn is_variation_selector(c: char) -> bool {
            matches!(c as u32, 0xFE00..=0xFE0F | 0xE0100..=0xE01EF)
        }

        for (index, character) in text.char_indices() {
            let next_char = text[index + character.len_utf8()..].chars().next();

            let script = Script::from(character);

            let font = font_group.find_by_codepoint(font_context, character, next_char, language);

            if !is_variation_selector(character) &&
                !current_text_run.script_and_font_compatible(script, &font)
            {
                let previous_text_run = std::mem::replace(
                    &mut current_text_run,
                    UnshapedTextRun {
                        font: font.clone(),
                        script,
                        string: Default::default(),
                        language,
                    },
                );
                current_text_run_start_index = index;
                if !previous_text_run.string.is_empty() && previous_text_run.font.is_some() {
                    runs.push(previous_text_run);
                }
            }

            current_text_run.string =
                &text[current_text_run_start_index..index + character.len_utf8()];
        }

        if !current_text_run.string.is_empty() && current_text_run.font.is_some() {
            runs.push(current_text_run);
        }
        runs
    }

    fn is_rtl(&self, canvas: Option<&HTMLCanvasElement>) -> bool {
        match self.state.borrow().direction {
            CanvasDirection::Ltr => false,
            CanvasDirection::Rtl => true,
            CanvasDirection::Inherit => canvas.is_some_and(element_direction_is_rtl),
        }
    }

    fn resolved_text_align(&self, canvas: Option<&HTMLCanvasElement>) -> CanvasTextAlign {
        let is_rtl = self.is_rtl(canvas);
        match self.text_align() {
            CanvasTextAlign::Start if is_rtl => CanvasTextAlign::Right,
            CanvasTextAlign::Start => CanvasTextAlign::Left,
            CanvasTextAlign::End if is_rtl => CanvasTextAlign::Left,
            CanvasTextAlign::End => CanvasTextAlign::Right,
            text_align => text_align,
        }
    }

    /// Find the *anchor_point* for the given parameters of a line of text.
    /// See <https://html.spec.whatwg.org/multipage/#text-preparation-algorithm>.
    fn find_anchor_point_for_line_of_text(
        &self,
        canvas: Option<&HTMLCanvasElement>,
        origin: Point2D<f64>,
        metrics: &FontMetrics,
        width: f64,
    ) -> Point2D<f64> {
        let anchor_x = match self.resolved_text_align(canvas) {
            CanvasTextAlign::Center => -width / 2.,
            CanvasTextAlign::Right => -width,
            _ => 0.,
        };

        let ascent = metrics.ascent.to_f64_px();
        let descent = metrics.descent.to_f64_px();
        let anchor_y = match self.text_baseline() {
            CanvasTextBaseline::Top => ascent,
            CanvasTextBaseline::Hanging => ascent * HANGING_BASELINE_DEFAULT,
            CanvasTextBaseline::Ideographic => -descent * IDEOGRAPHIC_BASELINE_DEFAULT,
            CanvasTextBaseline::Middle => (ascent - descent) / 2.,
            CanvasTextBaseline::Alphabetic => 0.,
            CanvasTextBaseline::Bottom => -descent,
        };

        origin + Vector2D::new(anchor_x, anchor_y)
    }
}

fn predefined_to_style_color_space(color_space: PredefinedColorSpace) -> ColorSpace {
    match color_space {
        PredefinedColorSpace::Srgb => ColorSpace::Srgb,
        PredefinedColorSpace::Srgb_linear => ColorSpace::SrgbLinear,
        PredefinedColorSpace::Display_p3 => ColorSpace::DisplayP3,
        PredefinedColorSpace::Display_p3_linear => ColorSpace::DisplayP3Linear,
    }
}

/// Backing-store color space for 8-bit canvas framebuffers: linear wide-gamut
/// contexts store transfer-encoded sRGB/Display P3 pixels to avoid linear 8-bit
/// quantization while keeping logical `colorSpace` metadata unchanged.
fn storage_color_space(color_space: PredefinedColorSpace) -> ColorSpace {
    match color_space {
        PredefinedColorSpace::Srgb | PredefinedColorSpace::Srgb_linear => ColorSpace::Srgb,
        PredefinedColorSpace::Display_p3 | PredefinedColorSpace::Display_p3_linear => {
            ColorSpace::DisplayP3
        },
    }
}

pub(super) fn color_in_canvas_space(
    color: AbsoluteColor,
    color_space: PredefinedColorSpace,
) -> AbsoluteColor {
    let target_space = storage_color_space(color_space);
    let converted = color.to_color_space(target_space);
    let c0 = if converted.flags.contains(ColorFlags::C0_IS_NONE) {
        0.0
    } else {
        converted.components.0
    }
    .clamp(0.0, 1.0);
    let c1 = if converted.flags.contains(ColorFlags::C1_IS_NONE) {
        0.0
    } else {
        converted.components.1
    }
    .clamp(0.0, 1.0);
    let c2 = if converted.flags.contains(ColorFlags::C2_IS_NONE) {
        0.0
    } else {
        converted.components.2
    }
    .clamp(0.0, 1.0);
    let alpha = if converted.flags.contains(ColorFlags::ALPHA_IS_NONE) {
        0.0
    } else {
        converted.alpha
    }
    .clamp(0.0, 1.0);
    let mut packed = AbsoluteColor::new(ColorSpace::Srgb, c0, c1, c2, alpha);
    packed.flags = ColorFlags::IS_LEGACY_SRGB;
    packed
}

fn convert_snapshot_style_color_space(
    snapshot: &mut Snapshot,
    src_cs: ColorSpace,
    dst_cs: ColorSpace,
) {
    if src_cs == dst_cs {
        return;
    }
    snapshot.transform(
        SnapshotAlphaMode::Transparent {
            premultiplied: false,
        },
        SnapshotPixelFormat::RGBA,
    );
    for px in snapshot.as_raw_bytes_mut().chunks_exact_mut(4) {
        if px[3] == 0 {
            continue;
        }
        let converted = AbsoluteColor::new(
            src_cs,
            px[0] as f32 / 255.0,
            px[1] as f32 / 255.0,
            px[2] as f32 / 255.0,
            px[3] as f32 / 255.0,
        )
        .to_color_space(dst_cs);
        px[0] = (converted.components.0.clamp(0.0, 1.0) * 255.0).round() as u8;
        px[1] = (converted.components.1.clamp(0.0, 1.0) * 255.0).round() as u8;
        px[2] = (converted.components.2.clamp(0.0, 1.0) * 255.0).round() as u8;
    }
}

fn convert_snapshot_color_space(
    snapshot: &mut Snapshot,
    src: PredefinedColorSpace,
    dst: PredefinedColorSpace,
) {
    convert_snapshot_style_color_space(
        snapshot,
        storage_color_space(src),
        storage_color_space(dst),
    );
}

fn snapshot_color_space_to_style(cs: SnapshotColorSpace) -> ColorSpace {
    match cs {
        SnapshotColorSpace::Srgb => ColorSpace::Srgb,
        SnapshotColorSpace::DisplayP3 => ColorSpace::DisplayP3,
        SnapshotColorSpace::A98Rgb => ColorSpace::A98Rgb,
        SnapshotColorSpace::Rec2020 => ColorSpace::Rec2020,
    }
}

fn convert_snapshot_to_canvas_space(snapshot: &mut Snapshot, dst: PredefinedColorSpace) {
    let src_cs = snapshot_color_space_to_style(snapshot.color_space());
    let dst_cs = storage_color_space(dst);
    if src_cs == dst_cs {
        return;
    }
    convert_snapshot_style_color_space(snapshot, src_cs, dst_cs);
    let target_snapshot_cs = match dst_cs {
        ColorSpace::DisplayP3 => SnapshotColorSpace::DisplayP3,
        _ => SnapshotColorSpace::Srgb,
    };
    snapshot.set_color_space(target_snapshot_cs);
}

fn element_direction_is_rtl(canvas: &HTMLCanvasElement) -> bool {
    let element = canvas.upcast::<Element>();
    if element.has_css_layout_box() {
        if let Some(style) = element.style() {
            return style.get_inherited_box().direction == StyleDirection::Rtl;
        }
    }
    for ancestor in canvas
        .upcast::<Node>()
        .inclusive_ancestors(ShadowIncluding::No)
    {
        if let Some(html_element) = ancestor.downcast::<HTMLElement>() {
            if let Some(direction) = html_element.directionality() {
                return direction == "rtl";
            }
        }
    }
    false
}

#[derive(Debug)]
struct OffscreenFontMetricsProvider;

impl FontMetricsProvider for OffscreenFontMetricsProvider {
    fn query_font_metrics(
        &self,
        _vertical: bool,
        _font: &Font,
        base_size: CSSPixelLength,
        _flags: QueryFontMetricsFlags,
    ) -> StyleFontMetrics {
        StyleFontMetrics {
            x_height: Some(base_size * 0.5),
            zero_advance_measure: Some(base_size * 0.5),
            cap_height: Some(base_size),
            ic_width: Some(base_size),
            ascent: base_size,
            ..Default::default()
        }
    }

    fn base_size_for_generic(&self, _generic: GenericFontFamily) -> Length {
        Length::new(16.0)
    }
}

fn default_canvas_font() -> Font {
    let mut font = Font::initial_values();
    font.font_family = computed_font::FontFamily::generic(GenericFontFamily::SansSerif).clone();
    font.font_size = FontSize {
        computed_size: NonNegativeLength::new(10.0),
        used_size: NonNegativeLength::new(10.0),
        keyword_info: KeywordInfo::none(),
    };
    font.compute_font_hash();
    font
}

fn resolve_offscreen_font(value: &str) -> Option<ServoArc<Font>> {
    thread_local! {
        static OFFSCREEN_FONT_DEVICE: Device = Device::new(
            ComputedValues::initial_values_with_font_override(default_canvas_font()),
            Box::new(OffscreenFontMetricsProvider),
            MediaData {
                media_type: MediaType::screen(),
                quirks_mode: QuirksMode::NoQuirks,
                viewport_size: euclid::Size2D::new(300.0, 150.0),
                device_size: euclid::Size2D::new(300.0, 150.0),
                device_pixel_ratio: Scale::new(1.0),
                prefers_color_scheme: PrefersColorScheme::Light,
                primary_pointer_capabilities: PointerCapabilities::default(),
                all_pointer_capabilities: PointerCapabilities::default(),
            },
        );
    }

    let parser_context = parser_context_for_anonymous_content(
        CssRuleType::Style,
        ParsingMode::DEFAULT,
        &ANONYMOUS_CONTENT_URL_DATA,
    );
    let mut parser = Parser::new(value);
    let parsed = parser
        .parse_entirely(|parser| css_font_shorthand::parse_value(&parser_context, parser))
        .ok()?;
    if matches!(parsed.font_family, specified_font::FontFamily::System(_)) ||
        matches!(parsed.font_size, SpecifiedFontSize::System(_))
    {
        return None;
    }

    let mut font = default_canvas_font();
    OFFSCREEN_FONT_DEVICE.with(|device| {
        ComputedContext::for_media_query_evaluation(device, QuirksMode::NoQuirks, |ctx| {
            font.font_style = parsed.font_style.to_computed_value(ctx);
            font.font_weight = parsed.font_weight.to_computed_value(ctx);
            font.font_width = parsed.font_width.to_computed_value(ctx);
            font.font_variant_caps = parsed.font_variant_caps;
            font.font_size = parsed.font_size.to_computed_value(ctx);
            font.line_height = parsed.line_height.to_computed_value(ctx);
            font.font_family = parsed.font_family.to_computed_value(ctx);
            font.compute_font_hash();
        });
    });
    Some(ServoArc::new(font))
}

impl Drop for CanvasState {
    fn drop(&mut self) {
        // Discard buffered commands before closing the canvas.
        self.discard_buffered_commands();
        if let Err(err) = self.buffered_sender.send_immediate(CanvasCommand::Destroy) {
            warn!("Could not close canvas: {}", err)
        }
    }
}

struct UnshapedTextRun<'a> {
    font: Option<FontRef>,
    script: Script,
    string: &'a str,
    language: Language,
}

impl UnshapedTextRun<'_> {
    fn new(language: Language) -> Self {
        Self {
            font: Default::default(),
            script: Default::default(),
            string: Default::default(),
            language,
        }
    }

    fn script_and_font_compatible(&self, script: Script, other_font: &Option<FontRef>) -> bool {
        if self.script != script {
            return false;
        }

        match (&self.font, other_font) {
            (Some(font_a), Some(font_b)) => *font_a.identifier() == *font_b.identifier(),
            (None, None) => true,
            _ => false,
        }
    }

    fn into_shaped_text_run(self, previous_advance: f32) -> Option<TextRun> {
        debug_assert!(!self.string.is_empty() && self.font.is_some());
        let font = self.font?;

        let options = ShapingOptions {
            letter_spacing: Au::zero(),
            word_spacing: Au::zero(),
            script: self.script,
            language: self.language,
            flags: ShapingFlags::empty(),
            ligatures: FontVariantLigatures::NORMAL,
            numeric: FontVariantNumeric::NORMAL,
            east_asian: FontVariantEastAsian::NORMAL,
            feature_settings: FontFeatureSettings::normal(),
            position: FontVariantPosition::Normal,
            alternates: Default::default(),
        };

        let glyphs = font.shape_text(self.string, &options);

        let mut advance = 0.0;
        let mut bounds = None;
        let glyphs_and_positions = glyphs
            .glyphs()
            .map(|glyph| {
                let glyph_offset = glyph.offset().unwrap_or(Point2D::zero());
                let glyph_and_position = GlyphAndPosition {
                    id: glyph.id(),
                    point: Point2D::new(previous_advance + advance, glyph_offset.y.to_f32_px()),
                };

                let glyph_bounds = font
                    .typographic_bounds(glyph.id())
                    .translate(Vector2D::new(advance + previous_advance, 0.0));
                bounds = Some(bounds.get_or_insert(glyph_bounds).union(&glyph_bounds));

                advance += glyph.advance().to_f32_px();

                glyph_and_position
            })
            .collect();

        let identifier = font.identifier();
        let font_data = match &*identifier {
            FontIdentifier::Local(_) => None,
            FontIdentifier::Web(_) | FontIdentifier::ArrayBuffer(_) => {
                Some(font.font_data_and_index().ok()?)
            },
        }
        .cloned();
        let canvas_font = CanvasFont {
            identifier: identifier.to_owned(),
            data: font_data,
        };

        Some(TextRun {
            font: canvas_font,
            pt_size: font.descriptor.pt_size.to_f32_px(),
            glyphs_and_positions,
            advance,
            bounds: bounds.unwrap_or_default().cast(),
        })
    }
}

/// <https://drafts.csswg.org/css-color/#parse-a-css-color-value>
pub(super) fn parse_color(
    canvas: Option<&HTMLCanvasElement>,
    string: &DOMString,
) -> Result<AbsoluteColor, ()> {
    let string = string.str();
    let mut parser = Parser::new(&string);
    let context = parser_context_for_anonymous_content(
        CssRuleType::Style,
        ParsingMode::DEFAULT,
        &ANONYMOUS_CONTENT_URL_DATA,
    );

    // Step 1. Parse input as a <color>. If the result is failure, return failure;
    // otherwise, let color be the result.
    Color::parse_and_compute(&context, &mut parser, None).map(|color| {
        // Step 2. Let used color be the result of resolving color to a used color.
        // If the value of other properties on the element a <color> is on is required to do the
        // resolution (such as resolving a currentcolor or system color), use element if it was
        // passed, or the initial values of the properties if not.
        //
        // Fast path: if the parsed color is already absolute we can return immediately.
        if let ComputedColor::Absolute(color) = color {
            return color;
        }

        // TODO: https://github.com/whatwg/html/issues/1099
        // Reconsider how to calculate currentColor in a display:none canvas

        // TODO: will need to check that the context bitmap mode is fixed
        // once we implement CanvasProxy
        let current_color = match canvas {
            // https://drafts.css-houdini.org/css-paint-api/#2d-rendering-context
            // Whenever "currentColor" is used as a color in the PaintRenderingContext2D API,
            // it is treated as opaque black.
            None => AbsoluteColor::BLACK,
            Some(canvas) => {
                let canvas_element = canvas.upcast::<Element>();
                match canvas_element.style() {
                    Some(ref s) if canvas_element.has_css_layout_box() => {
                        s.get_inherited_text().color
                    },
                    _ => AbsoluteColor::BLACK,
                }
            },
        };

        color.resolve_to_absolute(&current_color)
    })
}

// Used by drawImage to determine if a source or destination rectangle is valid
// Origin coordinates and size cannot be negative. Size has to be greater than zero
pub(super) fn is_rect_valid(rect: Rect<f64>) -> bool {
    rect.size.width > 0.0 && rect.size.height > 0.0
}

/// <https://html.spec.whatwg.org/multipage/#serialisation-of-a-color>
pub(super) fn serialize<W>(color: &AbsoluteColor, dest: &mut W) -> fmt::Result
where
    W: fmt::Write,
{
    let srgb = match color.color_space {
        ColorSpace::Srgb if color.flags.contains(ColorFlags::IS_LEGACY_SRGB) => *color,
        ColorSpace::Hsl | ColorSpace::Hwb => color.into_srgb_legacy(),
        _ => return color.to_css(&mut CssWriter::new(dest)),
    };
    debug_assert!(srgb.flags.contains(ColorFlags::IS_LEGACY_SRGB));
    let red = clamp_unit_f32(srgb.components.0);
    let green = clamp_unit_f32(srgb.components.1);
    let blue = clamp_unit_f32(srgb.components.2);
    let alpha = srgb.alpha;
    if alpha == 1.0 {
        write!(
            dest,
            "#{:x}{:x}{:x}{:x}{:x}{:x}",
            red >> 4,
            red & 0xF,
            green >> 4,
            green & 0xF,
            blue >> 4,
            blue & 0xF
        )
    } else {
        write!(dest, "rgba({}, {}, {}, {})", red, green, blue, alpha)
    }
}

fn parse_css_length_px(token: &str) -> Option<f32> {
    let t = token.trim();
    if t.is_empty() {
        return None;
    }
    if t == "0" || t == "+0" || t == "-0" || t == "0.0" {
        return Some(0.0);
    }
    let lower = t.to_ascii_lowercase();
    let (num_str, factor) = if let Some(s) = lower.strip_suffix("px") {
        (s, 1.0_f32)
    } else if let Some(s) = lower.strip_suffix("rem") {
        (s, 16.0_f32)
    } else if let Some(s) = lower.strip_suffix("em") {
        (s, 16.0_f32)
    } else if let Some(s) = lower.strip_suffix("pt") {
        (s, 96.0_f32 / 72.0)
    } else if let Some(s) = lower.strip_suffix("pc") {
        (s, 16.0_f32)
    } else if let Some(s) = lower.strip_suffix("cm") {
        (s, 96.0_f32 / 2.54)
    } else if let Some(s) = lower.strip_suffix("mm") {
        (s, 96.0_f32 / 25.4)
    } else if let Some(s) = lower.strip_suffix("in") {
        (s, 96.0_f32)
    } else {
        return None;
    };
    let val = num_str.trim().parse::<f32>().ok()?;
    val.is_finite().then_some(val * factor)
}

fn parse_css_number_or_percentage(token: &str) -> Option<f32> {
    let t = token.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(pct) = t.strip_suffix('%') {
        let val = pct.trim().parse::<f32>().ok()?;
        return val.is_finite().then_some(val / 100.0);
    }
    let val = t.parse::<f32>().ok()?;
    val.is_finite().then_some(val)
}

fn parse_css_angle_radians(token: &str) -> Option<f32> {
    let t = token.trim();
    if t.is_empty() {
        return None;
    }
    if t == "0" || t == "+0" || t == "-0" {
        return Some(0.0);
    }
    let lower = t.to_ascii_lowercase();
    let (num_str, factor) = if let Some(s) = lower.strip_suffix("deg") {
        (s, std::f32::consts::PI / 180.0)
    } else if let Some(s) = lower.strip_suffix("grad") {
        (s, std::f32::consts::PI / 200.0)
    } else if let Some(s) = lower.strip_suffix("turn") {
        (s, std::f32::consts::TAU)
    } else if let Some(s) = lower.strip_suffix("rad") {
        (s, 1.0_f32)
    } else {
        return None;
    };
    let val = num_str.trim().parse::<f32>().ok()?;
    val.is_finite().then_some(val * factor)
}

fn split_top_level_whitespace(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start: Option<usize> = None;
    for (idx, ch) in input.char_indices() {
        match ch {
            '(' => {
                if start.is_none() {
                    start = Some(idx);
                }
                depth += 1;
            },
            ')' => {
                depth = depth.saturating_sub(1);
            },
            c if c.is_ascii_whitespace() && depth == 0 => {
                if let Some(s) = start.take() {
                    parts.push(&input[s..idx]);
                }
            },
            _ => {
                if start.is_none() {
                    start = Some(idx);
                }
            },
        }
    }
    if let Some(s) = start {
        parts.push(&input[s..]);
    }
    parts
}

fn parse_canvas_filter(
    canvas: Option<&HTMLCanvasElement>,
    raw: &str,
) -> Option<(String, Vec<CanvasFilterOp>)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.eq_ignore_ascii_case("none") {
        return Some((String::from("none"), Vec::new()));
    }

    let bytes = trimmed.as_bytes();
    let mut idx = 0usize;
    let mut ops = Vec::new();

    while idx < bytes.len() {
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx >= bytes.len() {
            break;
        }
        let name_start = idx;
        while idx < bytes.len() && (bytes[idx].is_ascii_alphanumeric() || bytes[idx] == b'-') {
            idx += 1;
        }
        if idx >= bytes.len() || bytes[idx] != b'(' {
            return None;
        }
        let func_name = trimmed[name_start..idx].to_ascii_lowercase();
        idx += 1; // skip '('
        let args_start = idx;
        let mut depth = 1usize;
        while idx < bytes.len() && depth > 0 {
            match bytes[idx] {
                b'(' => depth += 1,
                b')' => depth -= 1,
                _ => {},
            }
            if depth > 0 {
                idx += 1;
            }
        }
        if depth != 0 {
            return None;
        }
        let args = trimmed[args_start..idx].trim();
        idx += 1; // skip ')'

        let op = match func_name.as_str() {
            "blur" => {
                let px = if args.is_empty() {
                    0.0
                } else {
                    let v = parse_css_length_px(args)?;
                    if v < 0.0 {
                        return None;
                    }
                    v
                };
                CanvasFilterOp::Blur(px)
            },
            "brightness" => {
                let v = if args.is_empty() {
                    1.0
                } else {
                    let v = parse_css_number_or_percentage(args)?;
                    if v < 0.0 {
                        return None;
                    }
                    v
                };
                CanvasFilterOp::Brightness(v)
            },
            "contrast" => {
                let v = if args.is_empty() {
                    1.0
                } else {
                    let v = parse_css_number_or_percentage(args)?;
                    if v < 0.0 {
                        return None;
                    }
                    v
                };
                CanvasFilterOp::Contrast(v)
            },
            "grayscale" => {
                let v = if args.is_empty() {
                    1.0
                } else {
                    let v = parse_css_number_or_percentage(args)?;
                    if v < 0.0 {
                        return None;
                    }
                    v.min(1.0)
                };
                CanvasFilterOp::Grayscale(v)
            },
            "hue-rotate" => {
                let rad = if args.is_empty() {
                    0.0
                } else {
                    parse_css_angle_radians(args)?
                };
                CanvasFilterOp::HueRotate(rad)
            },
            "invert" => {
                let v = if args.is_empty() {
                    1.0
                } else {
                    let v = parse_css_number_or_percentage(args)?;
                    if v < 0.0 {
                        return None;
                    }
                    v.min(1.0)
                };
                CanvasFilterOp::Invert(v)
            },
            "opacity" => {
                let v = if args.is_empty() {
                    1.0
                } else {
                    let v = parse_css_number_or_percentage(args)?;
                    if v < 0.0 {
                        return None;
                    }
                    v.min(1.0)
                };
                CanvasFilterOp::Opacity(v)
            },
            "saturate" => {
                let v = if args.is_empty() {
                    1.0
                } else {
                    let v = parse_css_number_or_percentage(args)?;
                    if v < 0.0 {
                        return None;
                    }
                    v
                };
                CanvasFilterOp::Saturate(v)
            },
            "sepia" => {
                let v = if args.is_empty() {
                    1.0
                } else {
                    let v = parse_css_number_or_percentage(args)?;
                    if v < 0.0 {
                        return None;
                    }
                    v.min(1.0)
                };
                CanvasFilterOp::Sepia(v)
            },
            "drop-shadow" => {
                let tokens = split_top_level_whitespace(args);
                if tokens.len() < 2 || tokens.len() > 4 {
                    return None;
                }
                let mut lengths = Vec::new();
                let mut color: Option<AbsoluteColor> = None;
                for tok in tokens {
                    if let Some(len) = parse_css_length_px(tok) {
                        lengths.push(len);
                    } else if color.is_none() {
                        let parsed = parse_color(canvas, &DOMString::from(tok)).ok()?;
                        color = Some(parsed);
                    } else {
                        return None;
                    }
                }
                if lengths.len() < 2 || lengths.len() > 3 {
                    return None;
                }
                let blur = lengths.get(2).copied().unwrap_or(0.0);
                if blur < 0.0 {
                    return None;
                }
                CanvasFilterOp::DropShadow {
                    offset_x: lengths[0],
                    offset_y: lengths[1],
                    blur,
                    color: color.unwrap_or(AbsoluteColor::BLACK),
                }
            },
            _ => return None,
        };
        ops.push(op);
    }

    if ops.is_empty() {
        return None;
    }
    Some((trimmed.to_owned(), ops))
}

pub(super) fn adjust_size_sign(
    mut origin: Point2D<i32>,
    mut size: Size2D<i32>,
) -> (Point2D<i32>, Size2D<u32>) {
    if size.width < 0 {
        size.width = -size.width;
        origin.x = origin.x.saturating_sub(size.width);
    }
    if size.height < 0 {
        size.height = -size.height;
        origin.y = origin.y.saturating_sub(size.height);
    }
    (origin, size.to_u32())
}

fn serialize_font<W>(style: &Font, dest: &mut W) -> fmt::Result
where
    W: fmt::Write,
{
    if style.font_style == FontStyle::ITALIC {
        write!(dest, "{} ", style.font_style.to_css_string())?;
    }
    if style.font_weight.is_bold() {
        write!(dest, "{} ", style.font_weight.to_css_string())?;
    }
    if style.font_variant_caps == FontVariantCaps::SmallCaps {
        write!(dest, "{} ", style.font_variant_caps.to_css_string())?;
    }
    write!(
        dest,
        "{} {}",
        style.font_size.to_css_string(),
        style.font_family.to_css_string()
    )
}

fn adjust_canvas_size(size: Size2D<u64>) -> Size2D<u64> {
    // Firefox limits width/height to 32767 pixels and Chromium to 65535 pixels,
    // but slows down dramatically before it reaches that limit.
    // We limit by area instead, giving us larger maximum dimensions,
    // in exchange for a smaller maximum canvas size.
    const MAX_CANVAS_AREA: u64 = 32768 * 8192;
    // Max width/height to 65535 in CSS pixels.
    const MAX_CANVAS_SIZE: u64 = 65535;

    if !size.is_empty() &&
        size.greater_than(Size2D::new(MAX_CANVAS_SIZE, MAX_CANVAS_SIZE))
            .none() &&
        size.area() < MAX_CANVAS_AREA
    {
        size
    } else {
        Size2D::zero()
    }
}

impl Convert<FillRule> for CanvasFillRule {
    fn convert(self) -> FillRule {
        match self {
            CanvasFillRule::Nonzero => FillRule::Nonzero,
            CanvasFillRule::Evenodd => FillRule::Evenodd,
        }
    }
}

fn replace_ascii_whitespace(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            ' ' | '\t' | '\n' | '\r' | '\x0C' => '\x20',
            _ => c,
        })
        .collect()
}
