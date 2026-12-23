/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, OnceCell};
use std::cmp::min;
use std::collections::hash_map::Entry::{Occupied, Vacant};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Cursor;
use std::panic::AssertUnwindSafe;
use std::pin::pin;
use std::sync::{Arc, LazyLock, Weak};
use std::task::{Context, Poll, Waker};
use std::{mem, thread_local};

use async_compression::tokio::bufread::GzipDecoder;
use data_url::DataUrl;
use imsz::imsz_from_reader;
use log::{debug, error, warn};
use malloc_size_of::{MallocConditionalSizeOf, MallocSizeOf as MallocSizeOfTrait, MallocSizeOfOps};
use malloc_size_of_derive::MallocSizeOf;
use mime::Mime;
use net_traits::image_cache::{
    FontResolver, Image, ImageCache, ImageCacheFactory, ImageCacheResponseCallback,
    ImageCacheResponseMessage, ImageCacheResult, ImageLoadListener, ImageOrMetadataAvailable,
    ImageResponse, MaskImageMode, PendingImageId, RasterImageResizedResponse,
    RasterizationCompleteResponse, RasterizationResult, VectorImage, VectorIntrinsicSize,
};
use net_traits::request::CorsSettings;
use net_traits::{FetchResponseMsg, Metadata, NetworkError};
use paint_api::{CrossProcessPaintApi, ImageUpdate, SerializableImageData};
use parking_lot::Mutex;
use pixels::{
    CorsStatus, FilterQuality, ImageFrame, ImageMetadata, PixelFormat, RasterImage,
    SnapshotColorSpace, load_from_memory, scale_rgba8_image_wh,
};
use profile_traits::mem::{Report, ReportKind};
use profile_traits::path;
use resvg::tiny_skia;
use resvg::usvg::{self, fontdb};
use rustc_hash::{FxHashMap, FxHashSet};
use servo_base::cross_process_instant::CrossProcessInstant;
use servo_base::id::{PipelineId, WebViewId};
use servo_base::threadpool::ThreadPool;
use servo_url::{ImmutableOrigin, ServoUrl};
use uuid::Uuid;
use webrender_api::ImageKey as WebRenderImageKey;
use webrender_api::units::DeviceIntSize;

use crate::image_cache::KeyCacheState::PipelineClosed;

thread_local! {
    pub static SUPPRESS_ABORT_IN_PANIC_HOOK: Cell<bool> = const { Cell::new(false) };
}

/// Returns `true` if embedder's custom panic hook handler should *not* treat the panic
/// as a fatal error that requires termination of the engine.
///
/// This is needed to catch and silence panics in `resvg` crate. `servoshell
/// registers a custom panic hook that aborts the process in `hard_fail` mode
/// even when using `catch_unwind`.
pub fn should_panic_hook_suppress_termination() -> bool {
    SUPPRESS_ABORT_IN_PANIC_HOOK.get()
}

// We bake in rippy.png as a fallback, in case the embedder does not provide a broken
// image icon resource. This version is 229 bytes, so don't exchange it against
// something of higher resolution.
const FALLBACK_RIPPY: &[u8] = include_bytes!("resources/rippy.png");

/// The current SVG stack relies on `resvg` to provide the natural dimensions of
/// the SVG, which it automatically infers from the width/height/viewBox properties
/// of the SVG. Since these can be arbitrarily large, this can cause us to allocate
/// a pixmap with very large dimensions leading to the process being killed due to
/// memory exhaustion. For example, the `/css/css-transforms/perspective-svg-001.html`
/// test uses very large values for viewBox. Hence, we just clamp the maximum
/// width/height of the pixmap allocated for rasterization.
const MAX_SVG_PIXMAP_DIMENSION: u32 = 5000;

/// Maximum total decoded bitmap bytes retained per [`ImageCacheStore`] before LRU eviction.
const MAX_DECODED_IMAGE_CACHE_BYTES: usize = 256 * 1024 * 1024;

/// Maximum number of synthetic `R8` mask textures retained per [`ImageCacheStore`].
const MAX_SYNTHETIC_R8_MASK_CACHE_ENTRIES: usize = 512;

//
// TODO(gw): Remaining work on image cache:
//     * Make use of the prefetch support in various parts of the code.
//     * Profile time in GetImageIfAvailable - might be worth caching these
//       results per paint / layout.
//
// MAYBE(Yoric):
//     * For faster lookups, it might be useful to store the LoadKey in the
//       DOM once we have performed a first load.

// ======================================================================
// Helper functions.
// ======================================================================

fn split_svg_number_and_unit(s: &str) -> Option<(&str, &str)> {
    let bytes = s.as_bytes();
    let mut i = 0;
    if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
        i += 1;
    }
    let mut saw_digit = false;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        saw_digit = true;
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            saw_digit = true;
            i += 1;
        }
    }
    if !saw_digit {
        return None;
    }
    if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
        let exp_start = i;
        let mut j = i + 1;
        if j < bytes.len() && matches!(bytes[j], b'+' | b'-') {
            j += 1;
        }
        if j < bytes.len() && bytes[j].is_ascii_digit() {
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            i = j;
        } else {
            i = exp_start;
        }
    }
    Some(s.split_at(i))
}

fn parse_svg_length_px(raw: &str) -> Option<f32> {
    let s = raw.trim();
    if s.is_empty() || s.ends_with('%') {
        return None;
    }
    let (num_str, unit) = split_svg_number_and_unit(s)?;
    let val: f32 = num_str.parse().ok()?;
    if !val.is_finite() || val < 0.0 {
        return None;
    }
    let factor = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "px" => 1.0,
        "in" => 96.0,
        "cm" => 96.0 / 2.54,
        "mm" => 96.0 / 25.4,
        "q" => 96.0 / 101.6,
        "pt" => 96.0 / 72.0,
        "pc" => 16.0,
        _ => return None,
    };
    Some(val * factor)
}

fn parse_svg_view_box_ratio(raw: &str) -> Option<f32> {
    let mut nums = raw
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|s| !s.is_empty());
    let _min_x: f32 = nums.next()?.parse().ok()?;
    let _min_y: f32 = nums.next()?.parse().ok()?;
    let w: f32 = nums.next()?.parse().ok()?;
    let h: f32 = nums.next()?.parse().ok()?;
    if nums.next().is_some() || !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 {
        return None;
    }
    Some(w / h)
}

fn extract_svg_intrinsic_size(root: &usvg::roxmltree::Node<'_, '_>) -> VectorIntrinsicSize {
    let width = root.attribute("width").and_then(parse_svg_length_px);
    let height = root.attribute("height").and_then(parse_svg_length_px);
    let view_box_ratio = root.attribute("viewBox").and_then(parse_svg_view_box_ratio);
    let aspect_ratio = match (width, height) {
        (Some(w), Some(h)) if w > 0.0 && h > 0.0 => Some(w / h),
        _ => view_box_ratio,
    };
    VectorIntrinsicSize {
        width,
        height,
        aspect_ratio,
    }
}

fn decompress_gzip_svg(bytes: &[u8]) -> Option<Vec<u8>> {
    use tokio::io::{AsyncRead, ReadBuf};

    let mut decoder = pin!(GzipDecoder::new(Cursor::new(bytes)));
    let mut cx = Context::from_waker(Waker::noop());
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let mut read_buf = ReadBuf::new(&mut chunk);
        match decoder.as_mut().poll_read(&mut cx, &mut read_buf) {
            Poll::Ready(Ok(())) => {
                let filled = read_buf.filled();
                if filled.is_empty() {
                    return Some(out);
                }
                out.extend_from_slice(filled);
            },
            Poll::Ready(Err(_)) | Poll::Pending => return None,
        }
    }
}

fn parse_svg_document_in_memory(
    bytes: &[u8],
    usvg_options: Arc<usvg::Options>,
) -> Result<(Option<Arc<usvg::Tree>>, VectorIntrinsicSize), &'static str> {
    let decompressed;
    let xml_bytes = if bytes.starts_with(&[0x1f, 0x8b]) {
        decompressed = decompress_gzip_svg(bytes).ok_or("Not a valid SVG document")?;
        decompressed.as_slice()
    } else {
        bytes
    };
    let Ok(text) = std::str::from_utf8(xml_bytes) else {
        return Err("Not a valid SVG document");
    };
    let xml_opt = usvg::roxmltree::ParsingOptions {
        allow_dtd: true,
        ..Default::default()
    };
    let doc = usvg::roxmltree::Document::parse_with_options(text, xml_opt).map_err(|error| {
        warn!("Error when parsing SVG XML: {error}");
        "Not a valid SVG document"
    })?;
    let root = doc.root_element();
    if !root.tag_name().name().eq_ignore_ascii_case("svg") {
        return Err("Not a valid SVG document");
    }
    let intrinsic_size = extract_svg_intrinsic_size(&root);
    let sanitized_xml = sanitize_cyclic_svg_templates(text, &doc);
    let doc_for_usvg;
    let usvg_doc = if let Some(ref sanitized) = sanitized_xml {
        doc_for_usvg = usvg::roxmltree::Document::parse_with_options(
            sanitized,
            usvg::roxmltree::ParsingOptions {
                allow_dtd: true,
                ..Default::default()
            },
        )
        .map_err(|error| {
            warn!("Error when parsing sanitized SVG XML: {error}");
            "Not a valid SVG document"
        })?;
        &doc_for_usvg
    } else {
        &doc
    };
    match usvg::Tree::from_xmltree(usvg_doc, &usvg_options) {
        Ok(tree) => Ok((Some(Arc::new(tree)), intrinsic_size)),
        Err(usvg::Error::InvalidSize) => Ok((None, intrinsic_size)),
        Err(error) => {
            warn!("Error when parsing SVG data: {error}");
            Err("Not a valid SVG document")
        },
    }
}

/// Computes aspect-ratio-preserving target dimensions when an image's intrinsic pixel
/// area is at least `2.0x` larger than the hinted display-pixel target area.
fn compute_downscaled_dimensions(
    intrinsic_width: u32,
    intrinsic_height: u32,
    target_size: DeviceIntSize,
) -> Option<(u32, u32)> {
    if intrinsic_width == 0 ||
        intrinsic_height == 0 ||
        target_size.width <= 0 ||
        target_size.height <= 0
    {
        return None;
    }
    let iw = intrinsic_width as f64;
    let ih = intrinsic_height as f64;
    let tw = target_size.width as f64;
    let th = target_size.height as f64;

    // Cover both target axes so neither axis is under-sampled (e.g. `object-fit: cover`).
    let scale = (tw / iw).max(th / ih);
    if !scale.is_finite() || scale <= 0.0 || scale >= 1.0 {
        return None;
    }

    let dst_w = (iw * scale).round().clamp(1.0, iw) as u32;
    let dst_h = (ih * scale).round().clamp(1.0, ih) as u32;
    if dst_w >= intrinsic_width && dst_h >= intrinsic_height {
        return None;
    }

    let intrinsic_area = (intrinsic_width as u64).saturating_mul(intrinsic_height as u64);
    let target_area = (dst_w as u64).saturating_mul(dst_h as u64);
    if target_area == 0 || intrinsic_area < target_area.saturating_mul(2) {
        return None;
    }

    Some((dst_w, dst_h))
}

/// Downscales a non-animated [`RasterImage`] in-place to fit `target_size` using a high-quality
/// Lanczos3 filter while preserving exact aspect ratio and keeping `image.metadata` at full
/// intrinsic (`naturalWidth`/`naturalHeight`) dimensions.
fn downscale_raster_image(mut image: RasterImage, target_size: DeviceIntSize) -> RasterImage {
    if image.should_animate() || image.frames.len() != 1 {
        return image;
    }
    let Some((dst_w, dst_h)) =
        compute_downscaled_dimensions(image.metadata.width, image.metadata.height, target_size)
    else {
        return image;
    };
    let frame = &image.frames[0];
    if frame.width != image.metadata.width || frame.height != image.metadata.height {
        return image;
    }
    let Some(src_bytes) = image.bytes.get(frame.byte_range.clone()) else {
        return image;
    };

    let (scaled_bytes, new_format) = match image.format {
        PixelFormat::RGBA8 | PixelFormat::BGRA8 => {
            let Some(scaled) = scale_rgba8_image_wh(
                frame.width,
                frame.height,
                src_bytes,
                dst_w,
                dst_h,
                FilterQuality::High,
            ) else {
                return image;
            };
            (scaled, image.format)
        },
        PixelFormat::RGB8 => {
            let pixel_count = (frame.width as usize).saturating_mul(frame.height as usize);
            if src_bytes.len() < pixel_count.saturating_mul(3) {
                return image;
            }
            let mut rgba = Vec::with_capacity(pixel_count.saturating_mul(4));
            for rgb in src_bytes[..pixel_count * 3].chunks_exact(3) {
                rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
            let Some(scaled) = scale_rgba8_image_wh(
                frame.width,
                frame.height,
                &rgba,
                dst_w,
                dst_h,
                FilterQuality::High,
            ) else {
                return image;
            };
            image.is_opaque = true;
            (scaled, PixelFormat::RGBA8)
        },
        PixelFormat::K8 | PixelFormat::KA8 => return image,
    };

    let delay = frame.delay;
    image.format = new_format;
    image.frames = vec![ImageFrame {
        delay,
        byte_range: 0..scaled_bytes.len(),
        width: dst_w,
        height: dst_h,
    }];
    image.bytes = Arc::new(scaled_bytes);
    image
}

fn decode_bytes_sync(
    key: LoadKey,
    bytes: &[u8],
    cors: CorsStatus,
    content_type: Option<Mime>,
    usvg_options: Arc<usvg::Options>,
    display_size_hint: Option<DeviceIntSize>,
) -> DecoderMsg {
    let is_svg_document = content_type.is_some_and(|content_type| {
        content_type.type_() == mime::IMAGE &&
            content_type.subtype() == mime::SVG &&
            matches!(content_type.suffix(), Some(mime::XML) | None)
    });

    let image = if is_svg_document {
        parse_svg_document_in_memory(bytes, usvg_options)
            .ok()
            .map(|(svg_tree, intrinsic_size)| {
                DecodedImage::Vector(VectorImageData {
                    svg_tree,
                    intrinsic_size,
                    cors_status: cors,
                })
            })
    } else {
        load_from_memory(bytes, cors).map(|raster| {
            let raster = if bytes.len() <= MAX_RETAINED_COMPRESSED_SOURCE_BYTES {
                if let Some(target_size) = display_size_hint {
                    downscale_raster_image(raster, target_size)
                } else {
                    raster
                }
            } else {
                raster
            };
            DecodedImage::Raster(raster)
        })
    };

    DecoderMsg { key, image }
}

fn set_webrender_image_key(
    paint_api: &CrossProcessPaintApi,
    image: &mut RasterImage,
    image_key: WebRenderImageKey,
) {
    if image.id.is_some() {
        return;
    }

    let (descriptor, ipc_shared_memory, should_be_cached) =
        image.webrender_image_descriptor_and_data_for_frame(0);
    let data = SerializableImageData::Raw(ipc_shared_memory);

    paint_api.add_image(image_key, descriptor, data, should_be_cached);
    image.id = Some(image_key);
}

fn raster_image_decoded_bytes(image: &RasterImage) -> usize {
    image.bytes.len()
}

/// Convert frame 0 of a decoded/rasterized image into tightly packed single-channel `R8` bytes
/// for WebRender `ImageMaskClip` (`ps_quad` samples `.rrrr` from the mask texture).
fn extract_r8_mask_bytes(image: &RasterImage, mode: MaskImageMode) -> Option<Vec<u8>> {
    let frame = image.frame_data(0)?;
    let bytes = image.bytes.get(frame.byte_range.clone())?;
    let (decoded_w, decoded_h) = image.decoded_dimensions();
    let width = decoded_w as usize;
    let height = decoded_h as usize;
    if width == 0 || height == 0 {
        return None;
    }
    let pixel_count = width.checked_mul(height)?;

    match mode {
        MaskImageMode::Alpha => match image.format {
            PixelFormat::RGBA8 | PixelFormat::BGRA8 => {
                if bytes.len() < pixel_count.checked_mul(4)? {
                    return None;
                }
                let mut out = Vec::with_capacity(pixel_count);
                for px in bytes[..pixel_count * 4].chunks_exact(4) {
                    out.push(px[3]);
                }
                Some(out)
            },
            PixelFormat::RGB8 => {
                if bytes.len() < pixel_count.checked_mul(3)? {
                    return None;
                }
                Some(vec![255u8; pixel_count])
            },
            PixelFormat::K8 => {
                if bytes.len() < pixel_count {
                    return None;
                }
                Some(vec![255u8; pixel_count])
            },
            PixelFormat::KA8 => {
                if bytes.len() < pixel_count.checked_mul(2)? {
                    return None;
                }
                let mut out = Vec::with_capacity(pixel_count);
                for px in bytes[..pixel_count * 2].chunks_exact(2) {
                    out.push(px[1]);
                }
                Some(out)
            },
        },
        MaskImageMode::Luminance => match image.format {
            PixelFormat::RGBA8 => {
                if bytes.len() < pixel_count.checked_mul(4)? {
                    return None;
                }
                let mut out = Vec::with_capacity(pixel_count);
                for px in bytes[..pixel_count * 4].chunks_exact(4) {
                    // Stored pixels are already premultiplied by alpha, matching CSS Masking 1 §7.7.
                    let lum =
                        (54 * px[0] as u32 + 183 * px[1] as u32 + 19 * px[2] as u32 + 128) >> 8;
                    out.push(lum.min(255) as u8);
                }
                Some(out)
            },
            PixelFormat::BGRA8 => {
                if bytes.len() < pixel_count.checked_mul(4)? {
                    return None;
                }
                let mut out = Vec::with_capacity(pixel_count);
                for px in bytes[..pixel_count * 4].chunks_exact(4) {
                    let lum =
                        (54 * px[2] as u32 + 183 * px[1] as u32 + 19 * px[0] as u32 + 128) >> 8;
                    out.push(lum.min(255) as u8);
                }
                Some(out)
            },
            PixelFormat::RGB8 => {
                if bytes.len() < pixel_count.checked_mul(3)? {
                    return None;
                }
                let mut out = Vec::with_capacity(pixel_count);
                for px in bytes[..pixel_count * 3].chunks_exact(3) {
                    let lum =
                        (54 * px[0] as u32 + 183 * px[1] as u32 + 19 * px[2] as u32 + 128) >> 8;
                    out.push(lum.min(255) as u8);
                }
                Some(out)
            },
            PixelFormat::K8 => {
                if bytes.len() < pixel_count {
                    return None;
                }
                Some(bytes[..pixel_count].to_vec())
            },
            PixelFormat::KA8 => {
                if bytes.len() < pixel_count.checked_mul(2)? {
                    return None;
                }
                let mut out = Vec::with_capacity(pixel_count);
                for px in bytes[..pixel_count * 2].chunks_exact(2) {
                    out.push(pixels::multiply_u8_color(px[0], px[1]));
                }
                Some(out)
            },
        },
    }
}

fn completed_load_decoded_bytes(image_response: &ImageResponse) -> usize {
    match image_response {
        ImageResponse::Loaded(Image::Raster(image), _) => raster_image_decoded_bytes(image),
        _ => 0,
    }
}

// ======================================================================
// Aux structs and enums.
// ======================================================================

/// <https://html.spec.whatwg.org/multipage/#list-of-available-images>
type ImageKey = (ServoUrl, ImmutableOrigin, Option<CorsSettings>);

// Represents all the currently pending loads/decodings. For
// performance reasons, loads are indexed by a dedicated load key.
#[derive(Default, MallocSizeOf)]
struct AllPendingLoads {
    // The loads, indexed by a load key. Used during most operations,
    // for performance reasons.
    loads: FxHashMap<LoadKey, PendingLoad>,

    // Get a load key from its url and requesting origin. Used ony when starting and
    // finishing a load or when adding a new listener.
    url_to_load_key: HashMap<ImageKey, LoadKey>,

    // A counter used to generate instances of LoadKey
    keygen: LoadKeyGenerator,
}

impl AllPendingLoads {
    fn new() -> AllPendingLoads {
        AllPendingLoads {
            loads: FxHashMap::default(),
            url_to_load_key: HashMap::default(),
            keygen: LoadKeyGenerator::new(),
        }
    }

    // get a PendingLoad from its LoadKey.
    fn get_by_key_mut(&mut self, key: &LoadKey) -> Option<&mut PendingLoad> {
        self.loads.get_mut(key)
    }

    fn remove(&mut self, key: &LoadKey) -> Option<PendingLoad> {
        self.loads.remove(key).inspect(|pending_load| {
            self.url_to_load_key
                .remove(&(
                    pending_load.url.clone(),
                    pending_load.load_origin.clone(),
                    pending_load.cors_setting,
                ))
                .unwrap();
        })
    }

    fn remove_by_url(
        &mut self,
        url: &ServoUrl,
        origin: &ImmutableOrigin,
        cors_setting: &Option<CorsSettings>,
    ) -> Option<PendingLoad> {
        let key = self
            .url_to_load_key
            .remove(&(url.clone(), origin.clone(), *cors_setting))?;
        self.loads.remove(&key)
    }

    fn get_cached(
        &mut self,
        url: ServoUrl,
        origin: &ImmutableOrigin,
        cors_status: Option<CorsSettings>,
    ) -> CacheResult<'_> {
        match self
            .url_to_load_key
            .entry((url.clone(), origin.clone(), cors_status))
        {
            Occupied(url_entry) => {
                let load_key = url_entry.get();
                CacheResult::Hit(*load_key, self.loads.get_mut(load_key).unwrap())
            },
            Vacant(url_entry) => {
                let load_key = self.keygen.next();
                url_entry.insert(load_key);

                let pending_load = PendingLoad::new(url, origin.clone(), cors_status);
                match self.loads.entry(load_key) {
                    Occupied(_) => unreachable!(),
                    Vacant(load_entry) => {
                        let mut_load = load_entry.insert(pending_load);
                        CacheResult::Miss(Some((load_key, mut_load)))
                    },
                }
            },
        }
    }
}

type RasterizationListeners = Vec<(PipelineId, ImageCacheResponseCallback)>;

fn notify_rasterization_complete_listeners(
    image_id: PendingImageId,
    requested_size: DeviceIntSize,
    listeners: RasterizationListeners,
) {
    for (pipeline_id, callback) in listeners {
        callback(ImageCacheResponseMessage::VectorImageRasterizationComplete(
            RasterizationCompleteResponse {
                pipeline_id,
                image_id,
                requested_size,
            },
        ));
    }
}

fn notify_evicted_listeners(
    pending_raster: Vec<(PendingImageId, DeviceIntSize, RasterizationListeners)>,
    pending_load_listeners: Vec<ImageLoadListener>,
) {
    for (image_id, requested_size, listeners) in pending_raster {
        notify_rasterization_complete_listeners(image_id, requested_size, listeners);
    }
    for listener in pending_load_listeners {
        listener.respond(ImageResponse::FailedToLoadOrDecode);
    }
}

/// Result of accessing a cache.
enum CacheResult<'a> {
    /// The value was in the cache.
    Hit(LoadKey, &'a mut PendingLoad),
    /// The value was not in the cache and needed to be regenerated.
    Miss(Option<(LoadKey, &'a mut PendingLoad)>),
}

/// Compressed image source retained across viewport-driven RGBA bitmap eviction so
/// re-entering the bidirectional preload band re-decodes asynchronously without network fetch.
#[derive(Clone, MallocSizeOf)]
struct CompressedImageSource {
    #[conditional_malloc_size_of]
    bytes: Arc<Vec<u8>>,
    cors_status: CorsStatus,
    #[ignore_malloc_size_of = "Mime is small heap string"]
    content_type: Option<Mime>,
    final_url: ServoUrl,
    response_end: Option<CrossProcessInstant>,
    metadata: ImageMetadata,
}

/// Maximum compressed source size retained per image for zero-network viewport re-decoding.
const MAX_RETAINED_COMPRESSED_SOURCE_BYTES: usize = 16 * 1024 * 1024;

/// Represents an image that has completed loading.
/// Images that fail to load (due to network or decode
/// failure) are still stored here, so that they aren't
/// fetched again.
#[derive(MallocSizeOf)]
struct CompletedLoad {
    image_response: ImageResponse,
    id: PendingImageId,
    decoded_bytes: usize,
    last_used_seq: u64,
    compressed_source: Option<CompressedImageSource>,
}

impl CompletedLoad {
    fn new(
        image_response: ImageResponse,
        id: PendingImageId,
        decoded_bytes: usize,
        last_used_seq: u64,
        compressed_source: Option<CompressedImageSource>,
    ) -> CompletedLoad {
        CompletedLoad {
            image_response,
            id,
            decoded_bytes,
            last_used_seq,
            compressed_source,
        }
    }
}

#[derive(Clone, MallocSizeOf)]
struct VectorImageData {
    #[conditional_malloc_size_of]
    svg_tree: Option<Arc<usvg::Tree>>,
    intrinsic_size: VectorIntrinsicSize,
    cors_status: CorsStatus,
}

impl std::fmt::Debug for VectorImageData {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VectorImageData").finish()
    }
}

enum DecodedImage {
    Raster(RasterImage),
    Vector(VectorImageData),
}

/// Message that the decoder worker threads send to the image cache.
struct DecoderMsg {
    key: LoadKey,
    image: Option<DecodedImage>,
}

#[derive(MallocSizeOf)]
enum ImageBytes {
    InProgress(Vec<u8>),
    Complete(#[conditional_malloc_size_of] Arc<Vec<u8>>),
}

impl ImageBytes {
    fn extend_from_slice(&mut self, data: &[u8]) {
        match *self {
            ImageBytes::InProgress(ref mut bytes) => bytes.extend_from_slice(data),
            ImageBytes::Complete(_) => panic!("attempted modification of complete image bytes"),
        }
    }

    fn mark_complete(&mut self) -> Arc<Vec<u8>> {
        let mut bytes = {
            let own_bytes = match *self {
                ImageBytes::InProgress(ref mut bytes) => bytes,
                ImageBytes::Complete(_) => panic!("attempted modification of complete image bytes"),
            };
            mem::take(own_bytes)
        };
        bytes.shrink_to_fit();
        let bytes = Arc::new(bytes);
        *self = ImageBytes::Complete(bytes.clone());
        bytes
    }

    fn as_slice(&self) -> &[u8] {
        match *self {
            ImageBytes::InProgress(ref bytes) => bytes,
            ImageBytes::Complete(ref bytes) => bytes,
        }
    }

    fn set_capacity(&mut self, size: usize) {
        match self {
            ImageBytes::InProgress(items) => items.reserve(size.saturating_sub(items.len())),
            ImageBytes::Complete(_) => error!("Want to set capacity on already completed image."),
        }
    }
}

// A key used to communicate during loading.
type LoadKey = PendingImageId;

#[derive(Default, MallocSizeOf)]
struct LoadKeyGenerator {
    counter: u64,
}

impl LoadKeyGenerator {
    fn new() -> LoadKeyGenerator {
        LoadKeyGenerator { counter: 0 }
    }
    fn next(&mut self) -> PendingImageId {
        self.counter += 1;
        PendingImageId(self.counter)
    }
}

#[derive(Debug)]
enum LoadResult {
    LoadedRasterImage(RasterImage),
    LoadedVectorImage(VectorImageData),
    FailedToLoadOrDecode,
    BlockedByFilter,
}

/// Represents an image that is either being loaded
/// by the resource thread, or decoded by a worker thread.
#[derive(MallocSizeOf)]
struct PendingLoad {
    /// The bytes loaded so far. Reset to an empty vector once loading
    /// is complete and the buffer has been transmitted to the decoder.
    bytes: ImageBytes,

    /// Image metadata, if available.
    metadata: Option<ImageMetadata>,

    /// Once loading is complete, the result of the operation.
    result: Option<Result<(), NetworkError>>,

    /// The time when the response finished loading.
    response_end: Option<CrossProcessInstant>,

    /// The listeners that are waiting for this response to complete.
    listeners: Vec<ImageLoadListener>,

    /// The url being loaded. Do not forget that this may be several Mb
    /// if we are loading a data: url.
    url: ServoUrl,

    /// The origin that requested this load.
    load_origin: ImmutableOrigin,

    /// The CORS attribute setting for the requesting
    cors_setting: Option<CorsSettings>,

    /// The CORS status of this image response.
    cors_status: CorsStatus,

    /// The URL of the final response that contains a body.
    final_url: Option<ServoUrl>,

    /// The MIME type from the `Content-type` header of the HTTP response, if any.
    content_type: Option<Mime>,
}

impl PendingLoad {
    fn new(
        url: ServoUrl,
        load_origin: ImmutableOrigin,
        cors_setting: Option<CorsSettings>,
    ) -> PendingLoad {
        PendingLoad {
            bytes: ImageBytes::InProgress(vec![]),
            metadata: None,
            result: None,
            response_end: None,
            listeners: vec![],
            url,
            load_origin,
            final_url: None,
            cors_setting,
            cors_status: CorsStatus::Unsafe,
            content_type: None,
        }
    }

    fn add_listener(&mut self, listener: ImageLoadListener) {
        self.listeners.push(listener);
    }
}

#[derive(Default, MallocSizeOf)]
struct RasterizationTask {
    #[ignore_malloc_size_of = "Fn is difficult to measure"]
    listeners: Vec<(PipelineId, ImageCacheResponseCallback)>,
    result: Option<RasterImage>,
    decoded_bytes: usize,
    last_used_seq: u64,
}

enum ProtectedLruEntry<'a> {
    Completed(&'a ImageKey),
    RasterizedSvg(PendingImageId, DeviceIntSize),
}

enum LruEvictionCandidate {
    Completed(ImageKey),
    RasterizedSvg(PendingImageId, DeviceIntSize),
}

/// Used for storing images that do not have a `WebRenderImageKey` yet.
#[derive(Debug, MallocSizeOf)]
enum PendingKey {
    RasterImage((LoadKey, RasterImage)),
    Svg((LoadKey, RasterImage, DeviceIntSize)),
}

/// The state of the `WebRenderImageKey`` cache
#[derive(Debug, Default, MallocSizeOf)]
enum KeyCacheState {
    /// We already requested a batch of keys.
    PendingBatch,
    /// We have some keys in the cache.
    Ready(Vec<WebRenderImageKey>),
    /// Currently filling images from the KeyCache. No new keys will be requested.
    Processing,
    /// We will not process any images anymore because the pipeline is shut down.
    #[default]
    PipelineClosed,
}

impl KeyCacheState {
    fn size(&self) -> usize {
        match self {
            KeyCacheState::PendingBatch |
            KeyCacheState::Processing |
            KeyCacheState::PipelineClosed => 0,
            KeyCacheState::Ready(items) => items.len(),
        }
    }
}

/// As getting new keys takes a round trip over the constellation, we keep a small cache of them.
/// Additionally, this cache will store image resources that do not have a key yet because those
/// are needed to complete the load.
#[derive(Default, MallocSizeOf)]
struct KeyCache {
    /// A cache of `WebRenderImageKey`.
    cache: KeyCacheState,
    /// These images are loaded but have no key assigned to yet.
    images_pending_keys: VecDeque<PendingKey>,
    /// A set of `LoadKey` and image size pairs which have been evicted
    /// but are either being rasterized or are in images_pending_key
    evicted_images: HashSet<(LoadKey, DeviceIntSize)>,
}

impl KeyCache {
    fn new() -> Self {
        KeyCache {
            cache: KeyCacheState::Ready(Vec::new()),
            images_pending_keys: VecDeque::new(),
            evicted_images: HashSet::new(),
        }
    }
}

#[derive(Debug, Default, MallocSizeOf)]
/// A structure that stores if a current SVG element with a PendingImageId and a DeviceIntSize is already being rasterized.
struct SvgRasterizationTaskStore(FxHashSet<(PendingImageId, DeviceIntSize)>);

impl SvgRasterizationTaskStore {
    /// Returns true if it is already being rasterized, otherwise false and sets it.
    fn is_or_set_being_rasterized(
        &mut self,
        pending_image_id: PendingImageId,
        size: DeviceIntSize,
    ) -> bool {
        !self.0.insert((pending_image_id, size))
    }

    /// Removes the task
    fn remove_being_rasterized(&mut self, pending_image_id: PendingImageId, size: DeviceIntSize) {
        self.0.remove(&(pending_image_id, size));
    }

    fn remove_all_for_id(&mut self, pending_image_id: PendingImageId) {
        self.0.retain(|(id, _size)| *id != pending_image_id);
    }

    fn has_pending_for_id(&self, pending_image_id: PendingImageId) -> bool {
        self.0.iter().any(|(id, _size)| *id == pending_image_id)
    }
}

#[derive(Clone, Copy, MallocSizeOf)]
struct SyntheticR8MaskEntry {
    image_key: WebRenderImageKey,
    last_used_seq: u64,
}

/// ## Image cache implementation.
#[derive(MallocSizeOf)]
struct ImageCacheStore {
    /// Images that are loading over network, or decoding.
    pending_loads: AllPendingLoads,

    /// Images that have finished loading (successful or not)
    completed_loads: HashMap<ImageKey, CompletedLoad>,

    /// Vector (e.g. SVG) images that have been sucessfully loaded and parsed
    /// but are yet to be rasterized. Since the same SVG data can be used for
    /// rasterizing at different sizes, we use this hasmap to share the data.
    vector_images: FxHashMap<PendingImageId, VectorImageData>,

    /// Vector images for which rasterization at a particular size has started
    /// or completed. If completed, the `result` member of `RasterizationTask`
    /// contains the rasterized image.
    rasterized_vector_images: FxHashMap<(PendingImageId, DeviceIntSize), RasterizationTask>,

    /// Maps a pending image id to a set of sizes for which that image was requested
    svg_rasterization_task_store: SvgRasterizationTaskStore,

    /// Maps an `SVGSVGElement` uuid to its latest completed `PendingImageId`
    svg_id_image_id_map: FxHashMap<Uuid, PendingImageId>,

    /// Maps in-flight SVG rasterization `PendingImageId`s back to `(svg_id, seq)`
    pending_svg_ids: FxHashMap<PendingImageId, (Uuid, u64)>,

    /// Monotonic sequence numbers allocated per `SVGSVGElement` uuid for SVG rasterizations
    svg_next_seq: FxHashMap<Uuid, u64>,

    /// Highest queued sequence number per `SVGSVGElement` uuid (used to coalesce stale queued jobs)
    svg_latest_queued_seq: FxHashMap<Uuid, u64>,

    /// Highest completed sequence number per `SVGSVGElement` uuid (used to ignore out-of-order jobs)
    svg_latest_completed_seq: FxHashMap<Uuid, u64>,

    /// Rasterization tasks skipped due to supersession before a listener was attached
    superseded_rasterization_tasks: FxHashSet<(PendingImageId, DeviceIntSize)>,

    /// Maps `(source_image_key, mask_mode)` to its cached single-channel `R8` WebRender mask key.
    mask_image_keys: FxHashMap<(WebRenderImageKey, MaskImageMode), WebRenderImageKey>,

    /// Bounded LRU cache mapping synthetic mask hashes to single-channel `R8` WebRender keys.
    r8_mask_image_keys: FxHashMap<u64, SyntheticR8MaskEntry>,

    /// The [`RasterImage`] used for the broken image icon, initialized lazily, only when necessary.
    #[conditional_malloc_size_of]
    broken_image_icon_image: OnceCell<Option<Arc<RasterImage>>>,

    /// Cross-process `Paint` API instance.
    paint_api: CrossProcessPaintApi,

    /// The [`WebView`] of the `Webview` associated with this [`ImageCache`].
    webview_id: WebViewId,

    /// The [`PipelineId`] of the `Pipeline` associated with this [`ImageCache`].
    pipeline_id: PipelineId,

    /// Main struct to handle the cache of `WebRenderImageKey` and
    /// images that do not have a key yet.
    key_cache: KeyCache,

    /// Maximum decoded bitmap bytes allowed in this store before LRU eviction.
    max_decoded_bytes: usize,

    /// Total decoded bitmap bytes currently retained across `completed_loads`
    /// and `rasterized_vector_images`.
    total_decoded_bytes: usize,

    /// Monotonic counter used to track least-recently-used access ordering.
    lru_seq_counter: u64,

    /// Reverse index from active WebRender image keys back to their completed cache keys
    /// for Decode-to-Display-Size hinting from Layout.
    wr_key_to_image_key: FxHashMap<WebRenderImageKey, ImageKey>,

    /// Hinted maximum rendered device-pixel size (including 1.25x headroom) per image key.
    display_size_hints: HashMap<ImageKey, DeviceIntSize>,

    /// Image keys currently undergoing an async Decode-to-Display-Size downscale/upscale.
    in_flight_raster_resizes: HashSet<ImageKey>,

    /// Pipeline-level callback notified when an async raster resize completes so live DOM
    /// elements can replace their `Arc<RasterImage>` and drop superseded CPU pixel buffers.
    #[ignore_malloc_size_of = "Fn is difficult to measure"]
    raster_resize_callback: Option<Arc<Mutex<ImageCacheResponseCallback>>>,
}

impl ImageCacheStore {
    #[cfg(feature = "test-util")]
    fn number_of_rasterize_tasks(&self) -> usize {
        self.svg_rasterization_task_store.0.len()
    }

    /// Finishes loading the image by setting the WebRenderImageKey and calling `compete_load` or `complete_load_svg`.
    fn set_key_and_finish_load(&mut self, pending_image: PendingKey, image_key: WebRenderImageKey) {
        match pending_image {
            PendingKey::RasterImage((pending_id, mut raster_image)) => {
                // We can have concurrent sync and async loads for the same image, so if it's
                // not pending anymore we early return since the async result will be ignored in that case.
                if self.pending_loads.get_by_key_mut(&pending_id).is_none() {
                    return;
                }
                set_webrender_image_key(&self.paint_api, &mut raster_image, image_key);
                self.complete_load(pending_id, LoadResult::LoadedRasterImage(raster_image));
            },
            PendingKey::Svg((pending_id, mut raster_image, requested_size)) => {
                // We can have concurrent sync and async loads for the same image, so if it's
                // not pending anymore we early return since the async result will be ignored in that case.
                if !self
                    .rasterized_vector_images
                    .contains_key(&(pending_id, requested_size))
                {
                    return;
                }
                set_webrender_image_key(&self.paint_api, &mut raster_image, image_key);
                self.svg_rasterization_task_store
                    .remove_being_rasterized(pending_id, requested_size);
                self.complete_load_svg(raster_image, pending_id, requested_size);
            },
        }
    }

    /// If a key is available the image will be immediately loaded, otherwise it will load then the next batch of
    /// keys is received. Only call this if the image does not have a `LoadKey` yet.
    fn load_image_with_keycache(&mut self, pending_image: PendingKey) {
        if let PendingKey::Svg((pending_id, ref _raster_image, requested_size)) = pending_image &&
            self.key_cache
                .evicted_images
                .remove(&(pending_id, requested_size))
        {
            self.svg_rasterization_task_store
                .remove_being_rasterized(pending_id, requested_size);
            return;
        }
        match self.key_cache.cache {
            KeyCacheState::PendingBatch | KeyCacheState::Processing => {
                self.key_cache.images_pending_keys.push_back(pending_image);
            },
            KeyCacheState::Ready(ref mut cache) => match cache.pop() {
                Some(image_key) => {
                    self.set_key_and_finish_load(pending_image, image_key);
                },
                None => {
                    self.key_cache.images_pending_keys.push_back(pending_image);
                    self.fetch_more_image_keys();
                },
            },
            KeyCacheState::PipelineClosed => {},
        }
    }

    fn evict_image_from_keycache(
        &mut self,
        image_id: &PendingImageId,
        requested_size: &DeviceIntSize,
    ) {
        self.key_cache
            .evicted_images
            .insert((*image_id, *requested_size));
    }

    fn fetch_more_image_keys(&mut self) {
        self.key_cache.cache = KeyCacheState::PendingBatch;
        self.paint_api
            .generate_image_key_async(self.webview_id, self.pipeline_id);
    }

    /// Insert received keys into the cache and complete the loading of images.
    fn insert_keys_and_load_images(&mut self, image_keys: Vec<WebRenderImageKey>) {
        match &mut self.key_cache.cache {
            KeyCacheState::Processing => {
                // We can set this now to ready as we have the exclusive write access.
                self.key_cache.cache = KeyCacheState::Ready(image_keys);
                let len = min(
                    self.key_cache.cache.size(),
                    self.key_cache.images_pending_keys.len(),
                );
                let images = self
                    .key_cache
                    .images_pending_keys
                    .drain(0..len)
                    .collect::<Vec<PendingKey>>();
                for key in images {
                    self.load_image_with_keycache(key);
                }
                // It is important to fetch new image keys as we might have missed previous returns.
                if !self.key_cache.images_pending_keys.is_empty() {
                    self.paint_api
                        .generate_image_key_async(self.webview_id, self.pipeline_id);
                    self.key_cache.cache = KeyCacheState::PendingBatch
                }
            },
            KeyCacheState::PendingBatch | KeyCacheState::Ready(_) => {
                unreachable!("A batch was received while we didn't request one")
            },
            PipelineClosed => {},
        }
    }

    fn next_lru_seq(&mut self) -> u64 {
        self.lru_seq_counter = self.lru_seq_counter.wrapping_add(1);
        self.lru_seq_counter
    }

    fn evict_lru_if_needed(&mut self, protected: Option<ProtectedLruEntry<'_>>) {
        if self.total_decoded_bytes <= self.max_decoded_bytes {
            return;
        }

        let mut candidates: Vec<(u64, LruEvictionCandidate)> = self
            .completed_loads
            .iter()
            .filter_map(|(key, load)| {
                if load.decoded_bytes == 0 {
                    return None;
                }
                if matches!(protected, Some(ProtectedLruEntry::Completed(p)) if p == key) {
                    return None;
                }
                match &load.image_response {
                    ImageResponse::Loaded(Image::Raster(image), _)
                        if !image.should_animate() && Arc::strong_count(image) <= 1 =>
                    {
                        Some((
                            load.last_used_seq,
                            LruEvictionCandidate::Completed(key.clone()),
                        ))
                    },
                    _ => None,
                }
            })
            .chain(
                self.rasterized_vector_images
                    .iter()
                    .filter_map(|(&(image_id, size), task)| {
                        if task.decoded_bytes == 0 {
                            return None;
                        }
                        if matches!(
                            protected,
                            Some(ProtectedLruEntry::RasterizedSvg(pid, psize))
                                if pid == image_id && psize == size
                        ) {
                            return None;
                        }
                        if task.result.as_ref().is_some_and(|image| {
                            !image.should_animate() && Arc::strong_count(&image.bytes) <= 1
                        }) {
                            Some((
                                task.last_used_seq,
                                LruEvictionCandidate::RasterizedSvg(image_id, size),
                            ))
                        } else {
                            None
                        }
                    }),
            )
            .collect();

        candidates.sort_unstable_by_key(|(seq, _)| *seq);

        for (_, candidate) in candidates {
            if self.total_decoded_bytes <= self.max_decoded_bytes {
                break;
            }
            match candidate {
                LruEvictionCandidate::Completed((url, origin, cors_setting)) => {
                    for (image_id, size, listeners) in
                        self.remove_loaded_image(&url, &origin, &cors_setting)
                    {
                        notify_rasterization_complete_listeners(image_id, size, listeners);
                    }
                },
                LruEvictionCandidate::RasterizedSvg(image_id, size) => {
                    let listeners = self.remove_rasterized_vector_image(&image_id, &size);
                    notify_rasterization_complete_listeners(image_id, size, listeners);
                },
            }
        }
    }

    /// Complete the loading the of the rasterized svg image. This needs the `RasterImage` to
    /// already have a `WebRenderImageKey`.
    fn complete_load_svg(
        &mut self,
        rasterized_image: RasterImage,
        pending_image_id: PendingImageId,
        requested_size: DeviceIntSize,
    ) {
        let decoded_bytes = raster_image_decoded_bytes(&rasterized_image);
        let seq = self.next_lru_seq();
        let mut added_bytes = 0usize;
        let mut replaced_bytes = 0usize;
        let mut replaced_wr_key = None;
        let listeners = if let Some(task) = self
            .rasterized_vector_images
            .get_mut(&(pending_image_id, requested_size))
        {
            if let Some(prev) = task.result.replace(rasterized_image) {
                replaced_bytes = task.decoded_bytes;
                replaced_wr_key = prev.id;
            }
            task.decoded_bytes = decoded_bytes;
            task.last_used_seq = seq;
            added_bytes = decoded_bytes;
            std::mem::take(&mut task.listeners)
        } else {
            Vec::new()
        };
        self.total_decoded_bytes = self
            .total_decoded_bytes
            .saturating_sub(replaced_bytes)
            .saturating_add(added_bytes);
        if let Some(wr_key) = replaced_wr_key {
            self.paint_api.update_images(
                self.webview_id.into(),
                vec![ImageUpdate::DeleteImage(wr_key)].into(),
            );
            self.delete_mask_images_for_source(wr_key);
        }

        notify_rasterization_complete_listeners(pending_image_id, requested_size, listeners);

        if let Some((svg_id, seq)) = self.pending_svg_ids.remove(&pending_image_id) {
            let latest_completed = self
                .svg_latest_completed_seq
                .get(&svg_id)
                .copied()
                .unwrap_or(0);
            if seq >= latest_completed {
                self.svg_latest_completed_seq.insert(svg_id, seq);
                self.svg_id_image_id_map.insert(svg_id, pending_image_id);
            } else {
                let listeners =
                    self.remove_rasterized_vector_image(&pending_image_id, &requested_size);
                notify_rasterization_complete_listeners(
                    pending_image_id,
                    requested_size,
                    listeners,
                );
                self.svg_rasterization_task_store
                    .remove_being_rasterized(pending_image_id, requested_size);
            }
        }

        self.evict_lru_if_needed(Some(ProtectedLruEntry::RasterizedSvg(
            pending_image_id,
            requested_size,
        )));
    }

    /// The rest of complete load. This requires that images have a valid `WebRenderImageKey`.
    fn complete_load(&mut self, key: LoadKey, load_result: LoadResult) {
        debug!("Completed decoding for {:?}", load_result);
        let pending_load = match self.pending_loads.remove(&key) {
            Some(load) => load,
            None => return,
        };
        let compressed_source = match (&load_result, &pending_load.bytes, &pending_load.final_url) {
            (
                LoadResult::LoadedRasterImage(raster_image),
                ImageBytes::Complete(bytes),
                Some(final_url),
            ) if !raster_image.should_animate() &&
                bytes.len() <= MAX_RETAINED_COMPRESSED_SOURCE_BYTES =>
            {
                Some(CompressedImageSource {
                    bytes: bytes.clone(),
                    cors_status: pending_load.cors_status,
                    content_type: pending_load.content_type.clone(),
                    final_url: final_url.clone(),
                    response_end: pending_load.response_end,
                    metadata: raster_image.metadata,
                })
            },
            _ => None,
        };
        let url = pending_load.final_url;
        let image_response = match load_result {
            LoadResult::LoadedRasterImage(mut raster_image) => {
                assert!(raster_image.id.is_some());
                raster_image.load_time = pending_load.response_end;
                ImageResponse::Loaded(Image::Raster(Arc::new(raster_image)), url.unwrap())
            },
            LoadResult::LoadedVectorImage(vector_image) => {
                self.vector_images.insert(key, vector_image.clone());
                let metadata = if let Some(ref svg_tree) = vector_image.svg_tree {
                    let natural_dimensions = svg_tree.size().to_int_size();
                    ImageMetadata {
                        width: natural_dimensions.width(),
                        height: natural_dimensions.height(),
                    }
                } else {
                    ImageMetadata {
                        width: vector_image
                            .intrinsic_size
                            .width
                            .unwrap_or(0.0)
                            .round()
                            .clamp(0.0, u32::MAX as f32) as u32,
                        height: vector_image
                            .intrinsic_size
                            .height
                            .unwrap_or(0.0)
                            .round()
                            .clamp(0.0, u32::MAX as f32) as u32,
                    }
                };

                let vector_image = VectorImage {
                    id: key,
                    svg_id: None,
                    metadata,
                    intrinsic_size: vector_image.intrinsic_size,
                    cors_status: vector_image.cors_status,
                    load_time: pending_load.response_end,
                };
                ImageResponse::Loaded(Image::Vector(vector_image), url.unwrap())
            },
            LoadResult::FailedToLoadOrDecode => ImageResponse::FailedToLoadOrDecode,
            LoadResult::BlockedByFilter => ImageResponse::BlockedByFilter,
        };

        let decoded_bytes = completed_load_decoded_bytes(&image_response);
        let seq = self.next_lru_seq();
        let completed_load =
            CompletedLoad::new(image_response.clone(), key, decoded_bytes, seq, compressed_source);
        let cache_key = (
            pending_load.url,
            pending_load.load_origin,
            pending_load.cors_setting,
        );
        let new_wr_key = match &image_response {
            ImageResponse::Loaded(Image::Raster(image), _) => image.id,
            _ => None,
        };
        if let Some(previous) = self
            .completed_loads
            .insert(cache_key.clone(), completed_load)
        {
            self.total_decoded_bytes = self
                .total_decoded_bytes
                .saturating_sub(previous.decoded_bytes);
            if let ImageResponse::Loaded(Image::Raster(image), _) = previous.image_response &&
                let Some(id) = image.id
            {
                self.wr_key_to_image_key.remove(&id);
                self.paint_api.update_images(
                    self.webview_id.into(),
                    vec![ImageUpdate::DeleteImage(id)].into(),
                );
            }
        }
        if let Some(id) = new_wr_key {
            self.wr_key_to_image_key.insert(id, cache_key.clone());
        }
        self.total_decoded_bytes = self.total_decoded_bytes.saturating_add(decoded_bytes);

        for listener in pending_load.listeners {
            listener.respond(image_response.clone());
        }

        self.evict_lru_if_needed(Some(ProtectedLruEntry::Completed(&cache_key)));
    }

    fn delete_mask_images_for_source(&mut self, source_key: WebRenderImageKey) {
        let mut deletions = smallvec::SmallVec::<[ImageUpdate; 1]>::new();
        for mode in [MaskImageMode::Alpha, MaskImageMode::Luminance] {
            if let Some(mask_key) = self.mask_image_keys.remove(&(source_key, mode)) {
                deletions.push(ImageUpdate::DeleteImage(mask_key));
            }
        }
        if !deletions.is_empty() {
            self.paint_api
                .update_images(self.webview_id.into(), deletions);
        }
    }

    fn remove_loaded_image(
        &mut self,
        url: &ServoUrl,
        origin: &ImmutableOrigin,
        cors_setting: &Option<CorsSettings>,
    ) -> Vec<(PendingImageId, DeviceIntSize, RasterizationListeners)> {
        let mut pending_raster = Vec::new();
        if let Some(loaded_image) =
            self.completed_loads
                .remove(&(url.clone(), origin.clone(), *cors_setting))
        {
            self.total_decoded_bytes = self
                .total_decoded_bytes
                .saturating_sub(loaded_image.decoded_bytes);
            match loaded_image.image_response {
                ImageResponse::Loaded(Image::Raster(image), _) => {
                    if let Some(id) = image.id {
                        self.wr_key_to_image_key.remove(&id);
                        self.paint_api.update_images(
                            self.webview_id.into(),
                            vec![ImageUpdate::DeleteImage(id)].into(),
                        );
                        self.delete_mask_images_for_source(id);
                    }
                },
                ImageResponse::Loaded(Image::Vector(vector_image), _) => {
                    let still_referenced = self.completed_loads.values().any(|load| {
                        matches!(
                            &load.image_response,
                            ImageResponse::Loaded(Image::Vector(v), _) if v.id == vector_image.id
                        )
                    });
                    if !still_referenced {
                        self.vector_images.remove(&vector_image.id);
                        self.superseded_rasterization_tasks
                            .retain(|(id, _)| *id != vector_image.id);
                        let is_active_fallback = self
                            .svg_id_image_id_map
                            .values()
                            .any(|&mapped| mapped == vector_image.id);
                        if !is_active_fallback {
                            let old_sizes: Vec<DeviceIntSize> = self
                                .rasterized_vector_images
                                .keys()
                                .filter_map(|(id, size)| (*id == vector_image.id).then_some(*size))
                                .collect();
                            for size in old_sizes {
                                let listeners =
                                    self.remove_rasterized_vector_image(&vector_image.id, &size);
                                if !listeners.is_empty() {
                                    pending_raster.push((vector_image.id, size, listeners));
                                }
                            }
                            self.svg_rasterization_task_store
                                .remove_all_for_id(vector_image.id);
                        }
                    }
                },
                _ => {},
            }
        }
        pending_raster
    }

    fn remove_rasterized_vector_image(
        &mut self,
        image_id: &PendingImageId,
        device_size: &DeviceIntSize,
    ) -> RasterizationListeners {
        if let Some(entry) = self
            .rasterized_vector_images
            .remove(&(*image_id, *device_size))
        {
            self.total_decoded_bytes = self.total_decoded_bytes.saturating_sub(entry.decoded_bytes);
            if let Some(result) = entry.result {
                if let Some(image_id) = result.id {
                    self.paint_api.update_images(
                        self.webview_id.into(),
                        vec![ImageUpdate::DeleteImage(image_id)].into(),
                    );
                    self.delete_mask_images_for_source(image_id);
                }
                Vec::new()
            } else {
                // If there is no corresponding rasterized_vector_image result,
                // then the vector image is either being rasterized or is in
                // self.store.key_cache.pending_image_keys. Either way, we need to notify the
                // KeyCache that it was evicted.
                self.evict_image_from_keycache(image_id, device_size);
                entry.listeners
            }
        } else {
            // If there is no corresponding rasterized_vector_image result,
            // then the vector image is either being rasterized or is in
            // self.store.key_cache.pending_image_keys. Either way, we need to notify the
            // KeyCache that it was evicted.
            self.evict_image_from_keycache(image_id, device_size);
            Vec::new()
        }
    }

    /// Return a completed image if it exists, or None if there is no complete load
    /// or the complete load is not fully decoded or is unavailable.
    fn get_completed_image_if_available(
        &mut self,
        url: ServoUrl,
        origin: ImmutableOrigin,
        cors_setting: Option<CorsSettings>,
    ) -> Option<Result<(Image, ServoUrl), bool>> {
        let completed_load = self.completed_loads.get_mut(&(url, origin, cors_setting))?;
        if matches!(completed_load.image_response, ImageResponse::MetadataLoaded(_)) &&
            completed_load.compressed_source.is_some()
        {
            return None;
        }
        self.lru_seq_counter = self.lru_seq_counter.wrapping_add(1);
        completed_load.last_used_seq = self.lru_seq_counter;
        Some(match &completed_load.image_response {
            ImageResponse::Loaded(image, url) => Ok((image.clone(), url.clone())),
            ImageResponse::BlockedByFilter => Err(true),
            ImageResponse::FailedToLoadOrDecode | ImageResponse::MetadataLoaded(_) => Err(false),
        })
    }

    fn take_evicted_compressed_source(
        &mut self,
        url: &ServoUrl,
        origin: &ImmutableOrigin,
        cors_setting: Option<CorsSettings>,
    ) -> Option<CompressedImageSource> {
        let key = (url.clone(), origin.clone(), cors_setting);
        let is_evicted = self.completed_loads.get(&key).is_some_and(|load| {
            matches!(load.image_response, ImageResponse::MetadataLoaded(_)) &&
                load.compressed_source.is_some()
        });
        if !is_evicted {
            return None;
        }
        self.completed_loads
            .remove(&key)
            .and_then(|load| load.compressed_source)
    }

    fn evict_decoded_bitmap_for_viewport(
        &mut self,
        url: &ServoUrl,
        origin: &ImmutableOrigin,
        cors_setting: &Option<CorsSettings>,
    ) -> u64 {
        let key = (url.clone(), origin.clone(), *cors_setting);
        let Some(load) = self.completed_loads.get_mut(&key) else {
            return 0;
        };
        if load.compressed_source.is_none() {
            return 0;
        }
        let (wr_key, metadata) = match &load.image_response {
            ImageResponse::Loaded(Image::Raster(image), _) if !image.should_animate() => {
                (image.id, image.metadata)
            },
            _ => return 0,
        };
        let reclaimed = load.decoded_bytes;
        load.image_response = ImageResponse::MetadataLoaded(metadata);
        load.decoded_bytes = 0;
        self.total_decoded_bytes = self.total_decoded_bytes.saturating_sub(reclaimed);
        if let Some(wr_key) = wr_key {
            self.wr_key_to_image_key.remove(&wr_key);
            self.paint_api.update_images(
                self.webview_id.into(),
                vec![ImageUpdate::DeleteImage(wr_key)].into(),
            );
            self.delete_mask_images_for_source(wr_key);
        }
        reclaimed as u64
    }

    /// Handle a message from one of the decoder worker threads or from a sync
    /// decoding operation.
    fn handle_decoder(&mut self, msg: DecoderMsg) {
        let image = match msg.image {
            None => LoadResult::FailedToLoadOrDecode,
            Some(DecodedImage::Raster(raster_image)) => {
                self.load_image_with_keycache(PendingKey::RasterImage((msg.key, raster_image)));
                return;
            },
            Some(DecodedImage::Vector(vector_image_data)) => {
                LoadResult::LoadedVectorImage(vector_image_data)
            },
        };
        self.complete_load(msg.key, image);
    }
}

type SharedFontDb = Arc<Mutex<Arc<fontdb::Database>>>;
type SharedFontDbEntry = (Weak<dyn FontResolver>, SharedFontDb);

static SHARED_SVG_FONTDBS: LazyLock<Mutex<Vec<SharedFontDbEntry>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

fn shared_fontdb_for_resolver(font_resolver: &Arc<dyn FontResolver>) -> SharedFontDb {
    let mut registry = SHARED_SVG_FONTDBS.lock();
    registry.retain(|(weak, _)| weak.strong_count() > 0);
    let target_ptr = Arc::as_ptr(font_resolver).cast::<()>();
    if let Some((_, db)) = registry
        .iter()
        .find(|(weak, _)| std::ptr::eq(weak.as_ptr().cast::<()>(), target_ptr))
    {
        return db.clone();
    }
    let db = Arc::new(Mutex::new(Arc::new(fontdb::Database::new())));
    registry.push((Arc::downgrade(font_resolver), db.clone()));
    db
}

fn sniff_svg_embedded_image_mime(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if data.starts_with(b"\xff\xd8\xff") {
        return Some("image/jpeg");
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    let trimmed = data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(data);
    let trimmed = trimmed.trim_ascii_start();
    if trimmed
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"<svg")) ||
        trimmed.starts_with(b"<?xml") ||
        trimmed
            .get(..9)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"<!doctype"))
    {
        return Some("image/svg+xml");
    }
    None
}

pub struct ImageCacheFactoryImpl {
    /// The data to use for the broken image icon used when images cannot load.
    broken_image_icon_data: Arc<Vec<u8>>,
    /// Thread pool for image decoding
    thread_pool: Arc<ThreadPool>,
    /// Maximum decoded bitmap bytes per created `ImageCacheStore`.
    max_decoded_bytes: usize,
}

impl ImageCacheFactoryImpl {
    pub fn new(broken_image_icon_data: Vec<u8>) -> Self {
        debug!("Creating new ImageCacheFactoryImpl");

        Self {
            broken_image_icon_data: Arc::new(broken_image_icon_data),
            thread_pool: ThreadPool::global(),
            max_decoded_bytes: MAX_DECODED_IMAGE_CACHE_BYTES,
        }
    }

    #[cfg(feature = "test-util")]
    pub fn with_max_decoded_bytes(mut self, max_decoded_bytes: usize) -> Self {
        self.max_decoded_bytes = max_decoded_bytes;
        self
    }

    #[cfg(feature = "test-util")]
    pub fn create_store_cache_for_test(
        &self,
        webview_id: WebViewId,
        pipeline_id: PipelineId,
        paint_api: &CrossProcessPaintApi,
        font_resolver: Arc<dyn FontResolver>,
    ) -> Arc<ImageCacheImpl> {
        self.create_impl(webview_id, pipeline_id, paint_api, font_resolver)
    }

    fn create_impl(
        &self,
        webview_id: WebViewId,
        pipeline_id: PipelineId,
        paint_api: &CrossProcessPaintApi,
        font_resolver: Arc<dyn FontResolver>,
    ) -> Arc<ImageCacheImpl> {
        let shared_fontdb = shared_fontdb_for_resolver(&font_resolver);
        let default_data_resolver = usvg::ImageHrefResolver::default_data_resolver();
        let resolve_data =
            Box::new(move |mime: &str, data: Arc<Vec<u8>>, opts: &usvg::Options| {
                let mime_lower = mime.to_ascii_lowercase();
                if let Some(kind) = default_data_resolver(mime_lower.as_str(), data.clone(), opts)
                {
                    return Some(kind);
                }
                match mime_lower.as_str() {
                    "image/x-png" => Some(usvg::ImageKind::PNG(data)),
                    "image/svg" | "application/svg+xml" | "text/xml" | "application/xml" => {
                        default_data_resolver("image/svg+xml", data, opts)
                    },
                    "application/octet-stream" => sniff_svg_embedded_image_mime(&data)
                        .and_then(|sniffed| default_data_resolver(sniffed, data, opts)),
                    _ => None,
                }
            });
        let image_string_href_resolver = Box::new(move |href: &str, opts: &usvg::Options| {
            // Do not try to load `href` in <image> as local file path, but handle
            // whitespace-padded `data:` URIs that `usvg` routed to `resolve_string`.
            let trimmed = href.trim();
            if trimmed != href &&
                trimmed
                    .get(..5)
                    .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
            {
                if let Ok(url) = DataUrl::process(trimmed) {
                    if let Ok((data, _)) = url.decode_to_vec() {
                        let mime = format!(
                            "{}/{}",
                            url.mime_type().type_.as_str(),
                            url.mime_type().subtype.as_str()
                        );
                        return (opts.image_href_resolver.resolve_data)(
                            &mime,
                            Arc::new(data),
                            opts,
                        );
                    }
                }
            }
            None
        });
        let font_resolver2 = font_resolver.clone();
        let font_resolver3 = font_resolver.clone();
        let shared_fontdb_select = shared_fontdb.clone();
        let shared_fontdb_fallback = shared_fontdb.clone();
        let usvg_font_resolver = usvg::FontResolver {
            select_font: Box::new(move |font, database| {
                let mut guard = shared_fontdb_select.lock();
                let id = font_resolver2.resolve(font, &mut *guard).or_else(|| {
                    // `usvg` skips the entire span when `select_font` returns `None`
                    // (e.g. default `"Times New Roman"` on Linux). Seed a Latin fallback
                    // face so layout proceeds and `select_fallback` runs per character.
                    font_resolver2.resolve_fallback('A', &[], &mut *guard)
                });
                *database = Arc::clone(&*guard);
                id
            }),
            select_fallback: Box::new(move |char, ids, database| {
                let mut guard = shared_fontdb_fallback.lock();
                let id = font_resolver3.resolve_fallback(char, ids, &mut *guard);
                *database = Arc::clone(&*guard);
                id
            }),
        };

        let opt = usvg::Options {
            image_href_resolver: usvg::ImageHrefResolver {
                resolve_data,
                resolve_string: image_string_href_resolver,
            },
            font_resolver: usvg_font_resolver,
            fontdb: Arc::clone(&*shared_fontdb.lock()),
            ..usvg::Options::default()
        };

        Arc::new(ImageCacheImpl {
            store: Arc::new(Mutex::new(ImageCacheStore {
                pending_loads: AllPendingLoads::new(),
                completed_loads: HashMap::new(),
                vector_images: FxHashMap::default(),
                rasterized_vector_images: FxHashMap::default(),
                broken_image_icon_image: OnceCell::new(),
                paint_api: paint_api.clone(),
                pipeline_id,
                webview_id,
                key_cache: KeyCache::new(),
                svg_rasterization_task_store: SvgRasterizationTaskStore::default(),
                svg_id_image_id_map: FxHashMap::default(),
                pending_svg_ids: FxHashMap::default(),
                svg_next_seq: FxHashMap::default(),
                svg_latest_queued_seq: FxHashMap::default(),
                svg_latest_completed_seq: FxHashMap::default(),
                superseded_rasterization_tasks: FxHashSet::default(),
                mask_image_keys: FxHashMap::default(),
                r8_mask_image_keys: FxHashMap::default(),
                max_decoded_bytes: self.max_decoded_bytes,
                total_decoded_bytes: 0,
                lru_seq_counter: 0,
                wr_key_to_image_key: FxHashMap::default(),
                display_size_hints: HashMap::new(),
                in_flight_raster_resizes: HashSet::new(),
                raster_resize_callback: None,
            })),
            broken_image_icon_data: self.broken_image_icon_data.clone(),
            thread_pool: self.thread_pool.clone(),
            usvg_options: Arc::new(opt),
            usvg_font_resolver: font_resolver.clone(),
        })
    }
}

impl ImageCacheFactory for ImageCacheFactoryImpl {
    fn create(
        &self,
        webview_id: WebViewId,
        pipeline_id: PipelineId,
        paint_api: &CrossProcessPaintApi,
        font_resolver: Arc<dyn FontResolver>,
    ) -> Arc<dyn ImageCache> {
        self.create_impl(webview_id, pipeline_id, paint_api, font_resolver)
    }
}

pub struct ImageCacheImpl {
    /// Per-[`ImageCache`] data.
    store: Arc<Mutex<ImageCacheStore>>,
    /// The data to use for the broken image icon used when images cannot load.
    broken_image_icon_data: Arc<Vec<u8>>,
    /// Thread pool for image decoding. This is shared with other [`ImageCache`]s in the
    /// same process.
    thread_pool: Arc<ThreadPool>,
    /// The options for usvg. Contains a fontdb::Database and fontresolver.
    usvg_options: Arc<usvg::Options<'static>>,
    /// A font resolve used for resolving fonts when rasterizing SVGs.
    ///
    /// This is only used inside `usvg::Options` but is here so we can measure it.
    usvg_font_resolver: Arc<dyn FontResolver>,
}

impl ImageCache for ImageCacheImpl {
    fn memory_reports(&self, prefix: &str, ops: &mut MallocSizeOfOps) -> Vec<Report> {
        let store_size = self.store.lock().size_of(ops);
        let fontdb_size = self.usvg_options.conditional_size_of(ops);
        let broken_image_size = self.broken_image_icon_data.conditional_size_of(ops);
        let svg_font_resolver = self.usvg_font_resolver.size_of(ops);
        vec![
            Report {
                path: path![prefix, "image-cache", "cache"],
                kind: ReportKind::ExplicitSystemHeapSize,
                size: store_size,
            },
            Report {
                path: path![prefix, "image-cache", "broken_image_icon"],
                kind: ReportKind::ExplicitSystemHeapSize,
                size: broken_image_size,
            },
            Report {
                path: path![prefix, "image-cache", "svg_font_resolver"],
                kind: ReportKind::ExplicitSystemHeapSize,
                size: svg_font_resolver,
            },
            Report {
                path: path![prefix, "image-cache", "usvg_options"],
                kind: ReportKind::ExplicitSystemHeapSize,
                size: fontdb_size,
            },
        ]
    }

    #[cfg(feature = "test-util")]
    fn number_of_rasterize_tasks(&self) -> usize {
        self.store.lock().number_of_rasterize_tasks()
    }

    fn get_image_key(&self) -> Option<WebRenderImageKey> {
        let mut store = self.store.lock();
        if let KeyCacheState::Ready(ref mut cache) = store.key_cache.cache {
            if let Some(image_key) = cache.pop() {
                return Some(image_key);
            }

            store.fetch_more_image_keys();
        }

        store
            .paint_api
            .generate_image_key_blocking(store.webview_id)
    }

    fn get_image(
        &self,
        url: ServoUrl,
        origin: ImmutableOrigin,
        cors_setting: Option<CorsSettings>,
    ) -> Option<Image> {
        let mut store = self.store.lock();
        let result = store.get_completed_image_if_available(url, origin, cors_setting);
        match result {
            Some(Ok((img, _))) => Some(img),
            _ => None,
        }
    }

    fn get_cached_image_status(
        &self,
        url: ServoUrl,
        origin: &ImmutableOrigin,
        cors_setting: Option<CorsSettings>,
    ) -> ImageCacheResult {
        let mut store = self.store.lock();
        if let Some(result) =
            store.get_completed_image_if_available(url.clone(), origin.clone(), cors_setting)
        {
            match result {
                Ok((image, image_url)) => {
                    debug!("{} is available", url);
                    return ImageCacheResult::Available(ImageOrMetadataAvailable::ImageAvailable {
                        image,
                        url: image_url,
                    });
                },
                Err(true) => {
                    debug!("{} was blocked by content filter", url);
                    return ImageCacheResult::BlockedByFilter;
                },
                Err(false) => {
                    debug!("{} is not available", url);
                    return ImageCacheResult::FailedToLoadOrDecode;
                },
            }
        }

        if let Some(source) = store.take_evicted_compressed_source(&url, origin, cors_setting) {
            let metadata = source.metadata;
            let key = self.spawn_redecode_from_source(
                &mut store,
                url,
                origin,
                cors_setting,
                source,
                None,
            );
            return ImageCacheResult::Available(ImageOrMetadataAvailable::MetadataAvailable(
                metadata, key,
            ));
        }

        let result = store
            .pending_loads
            .get_cached(url.clone(), origin, cors_setting);
        match result {
            CacheResult::Hit(key, pl) => match (&pl.result, &pl.metadata) {
                (&Some(Ok(_)), _) => ImageCacheResult::Pending(key),
                (&None, Some(meta)) => {
                    debug!("Metadata available for {} ({:?})", url, key);
                    ImageCacheResult::Available(ImageOrMetadataAvailable::MetadataAvailable(
                        *meta, key,
                    ))
                },
                (&Some(Err(_)), _) | (&None, &None) => {
                    debug!("{} ({:?}) is still pending", url, key);
                    ImageCacheResult::Pending(key)
                },
            },
            CacheResult::Miss(Some((key, _pl))) => {
                debug!("Should be requesting {} ({:?})", url, key);
                ImageCacheResult::ReadyForRequest(key)
            },
            CacheResult::Miss(None) => {
                debug!("Couldn't find an entry for {}", url);
                ImageCacheResult::FailedToLoadOrDecode
            },
        }
    }

    fn add_rasterization_complete_listener(
        &self,
        pipeline_id: PipelineId,
        image_id: PendingImageId,
        requested_size: DeviceIntSize,
        callback: ImageCacheResponseCallback,
    ) {
        {
            let mut store = self.store.lock();
            let key = (image_id, requested_size);
            if store.superseded_rasterization_tasks.remove(&key) {
                // Task was skipped because a newer animation frame superseded it before execution;
                // notify immediately so pending rasterization tracking is cleared.
            } else if !store.vector_images.contains_key(&image_id) {
                warn!("Unknown image requested for rasterization for key {key:?}");
            } else if let Some(task) = store.rasterized_vector_images.get_mut(&key) {
                // If `result` is `None`, the task is still pending.
                if task.result.is_none() {
                    task.listeners.push((pipeline_id, callback));
                    return;
                }
            } else {
                warn!("Image rasterization task not found in the cache for key {key:?}");
            }
        }

        callback(ImageCacheResponseMessage::VectorImageRasterizationComplete(
            RasterizationCompleteResponse {
                pipeline_id,
                image_id,
                requested_size,
            },
        ));
    }

    fn rasterize_vector_image(
        &self,
        image_id: PendingImageId,
        requested_size: DeviceIntSize,
        svg_id: Option<Uuid>,
    ) -> RasterizationResult {
        let mut store = self.store.lock();
        let Some(vector_image) = store.vector_images.get(&image_id).cloned() else {
            warn!("Unknown image id {image_id:?} requested for rasterization");
            return RasterizationResult::InvalidSvgParameters;
        };

        // This early return relies on the fact that the result of image rasterization cannot
        // ever be `None`. If that were the case we would need to check whether the entry
        // in the `HashMap` was `Occupied` or not.
        let next_seq = store.lru_seq_counter.wrapping_add(1);
        let entry = store
            .rasterized_vector_images
            .entry((image_id, requested_size))
            .or_default();
        if let Some(result) = entry.result.as_ref() {
            entry.last_used_seq = next_seq;
            let image = result.clone();
            store.lru_seq_counter = next_seq;
            if let Some(svg_id) = svg_id {
                let seq = *store
                    .svg_next_seq
                    .entry(svg_id)
                    .and_modify(|s| *s = s.wrapping_add(1))
                    .or_insert(1);
                store.svg_latest_queued_seq.insert(svg_id, seq);
                store.svg_latest_completed_seq.insert(svg_id, seq);
                store.svg_id_image_id_map.insert(svg_id, image_id);
            }
            return RasterizationResult::Image(image);
        }

        let Some(svg_tree) = vector_image.svg_tree else {
            debug!("SVG image {image_id:?} has zero-sized viewport; skipping rasterization");
            return RasterizationResult::InvalidSvgParameters;
        };

        let natural_size = svg_tree.size().to_int_size();
        let natural_tinyskia_size = {
            let width = natural_size.width().min(MAX_SVG_PIXMAP_DIMENSION);
            let height = natural_size.height().min(MAX_SVG_PIXMAP_DIMENSION);
            tiny_skia::IntSize::from_wh(width, height)
        };
        let tinyskia_requested_size = {
            let width = requested_size
                .width
                .try_into()
                .unwrap_or(0)
                .min(MAX_SVG_PIXMAP_DIMENSION);
            let height = requested_size
                .height
                .try_into()
                .unwrap_or(0)
                .min(MAX_SVG_PIXMAP_DIMENSION);
            tiny_skia::IntSize::from_wh(width, height).or(natural_tinyskia_size)
        };
        let Some(tinyskia_requested_size) = tinyskia_requested_size else {
            debug!(
                "Asked for requested size {:?} which has zero size, and natural size {:?} has zero dimension. Not returning image",
                requested_size, natural_size
            );
            return RasterizationResult::InvalidSvgParameters;
        };

        if natural_tinyskia_size.is_none() {
            debug!("SVG natural size has zero dimension. Not returning image");
            return RasterizationResult::InvalidSvgParameters;
        }

        if store
            .svg_rasterization_task_store
            .is_or_set_being_rasterized(image_id, requested_size)
        {
            return RasterizationResult::PendingRasterization;
        }

        let task_seq = svg_id.map(|svg_id| {
            let seq = *store
                .svg_next_seq
                .entry(svg_id)
                .and_modify(|s| *s = s.wrapping_add(1))
                .or_insert(1);
            store.svg_latest_queued_seq.insert(svg_id, seq);
            store.pending_svg_ids.insert(image_id, (svg_id, seq));
            seq
        });

        let store = self.store.clone();
        self.thread_pool.spawn(move || {
            if let (Some(svg_id), Some(my_seq)) = (svg_id, task_seq) {
                let mut guard = store.lock();
                let is_superseded = guard
                    .svg_latest_queued_seq
                    .get(&svg_id)
                    .is_some_and(|&latest| my_seq < latest) ||
                    !guard.vector_images.contains_key(&image_id);
                if is_superseded {
                    debug!(
                        "Superseded SVG rasterization task image_id={image_id:?} svg_id={svg_id:?} seq={my_seq} size={requested_size:?}"
                    );
                    guard
                        .svg_rasterization_task_store
                        .remove_being_rasterized(image_id, requested_size);
                    let listeners = if let Some(mut task) = guard
                        .rasterized_vector_images
                        .remove(&(image_id, requested_size))
                    {
                        guard.total_decoded_bytes = guard
                            .total_decoded_bytes
                            .saturating_sub(task.decoded_bytes);
                        std::mem::take(&mut task.listeners)
                    } else {
                        Vec::new()
                    };
                    if listeners.is_empty() {
                        guard
                            .superseded_rasterization_tasks
                            .insert((image_id, requested_size));
                    }
                    if !guard
                        .svg_rasterization_task_store
                        .has_pending_for_id(image_id)
                    {
                        guard.pending_svg_ids.remove(&image_id);
                    }
                    drop(guard);
                    for (pipeline_id, callback) in listeners {
                        callback(ImageCacheResponseMessage::VectorImageRasterizationComplete(
                            RasterizationCompleteResponse {
                                pipeline_id,
                                image_id,
                                requested_size,
                            },
                        ));
                    }
                    return;
                }
            }

            let tree_size = svg_tree.size();
            let transform = tiny_skia::Transform::from_scale(
                tinyskia_requested_size.width() as f32 / tree_size.width(),
                tinyskia_requested_size.height() as f32 / tree_size.height(),
            );
            let mut pixmap = tiny_skia::Pixmap::new(
                tinyskia_requested_size.width(),
                tinyskia_requested_size.height(),
            )
            .unwrap();

            // Some SVG documents, primarily ones created by fuzzers, can cause resvg to fail
            // assertions and panic. We catch any panics in `resvg::render` here so that we don't
            // crash the whole engine for such cases. In case of a panic, the completion listeners
            // added for this request will never get called.
            //
            // We also need to set `SUPPRESS_ABORT_IN_PANIC_HOOK` for the duration of the call
            // because servoshell registers a custom hook that intercepts the panic and crashes
            // the process when run in hard_fail mode.
            //
            // `AssertUnwindSafe` should be safe here since we will remove the `vector_image`
            // from `store.vector_images` and won't use it again. This assumes `resvg::render`
            // doesn't use internal global state that could become invalid after the panic.
            SUPPRESS_ABORT_IN_PANIC_HOOK.set(true);
            let resvg_result = std::panic::catch_unwind(AssertUnwindSafe(|| {
                resvg::render(&svg_tree, transform, &mut pixmap.as_mut());

                let bytes = pixmap.take();
                let frame = ImageFrame {
                    delay: None,
                    byte_range: 0..bytes.len(),
                    width: tinyskia_requested_size.width(),
                    height: tinyskia_requested_size.height(),
                };

                RasterImage {
                    metadata: ImageMetadata {
                        width: tinyskia_requested_size.width(),
                        height: tinyskia_requested_size.height(),
                    },
                    format: PixelFormat::RGBA8,
                    frames: vec![frame],
                    bytes: Arc::new(bytes),
                    id: None,
                    cors_status: vector_image.cors_status,
                    load_time: None,
                    is_opaque: false,
                    loop_count: None,
                    color_space: SnapshotColorSpace::Srgb,
                }
            }));
            SUPPRESS_ABORT_IN_PANIC_HOOK.set(false);

            match resvg_result {
                Ok(rasterized_image) => {
                    if log::log_enabled!(log::Level::Debug) {
                        let non_zero_alpha = rasterized_image
                            .bytes
                            .chunks_exact(4)
                            .filter(|px| px[3] > 0)
                            .count();
                        debug!(
                            "Rasterized SVG image_id={image_id:?} svg_id={svg_id:?} size={requested_size:?} tree={tree_size:?} non_zero_alpha={non_zero_alpha}"
                        );
                    }
                    let mut store = store.lock();
                    store.load_image_with_keycache(PendingKey::Svg((
                        image_id,
                        rasterized_image,
                        requested_size,
                    )));
                },
                Err(_) => {
                    warn!("resvg panicked while rasterizing SVG image {image_id:?} at {requested_size:?}");
                    let panic_listeners = {
                        let mut store = store.lock();
                        // Clean up data for this rasterization request.
                        store
                            .svg_rasterization_task_store
                            .remove_being_rasterized(image_id, requested_size);
                        store.pending_svg_ids.remove(&image_id);
                        let panic_listeners = if let Some(removed) = store
                            .rasterized_vector_images
                            .remove(&(image_id, requested_size))
                        {
                            store.total_decoded_bytes = store
                                .total_decoded_bytes
                                .saturating_sub(removed.decoded_bytes);
                            removed.listeners
                        } else {
                            Vec::new()
                        };

                        // Remove the `image_id` from `vector_images` so the check at the top of this
                        // method will fail for subsequent calls and won't trigger rasterization
                        // again. Note, however, this means subsequent rasterization requests for
                        // a different `requested_size` will also fail, but the panics in resvg so far
                        // seem indepenent of the size, so this should be good enough.
                        store.vector_images.remove(&image_id);
                        panic_listeners
                    };
                    notify_rasterization_complete_listeners(
                        image_id,
                        requested_size,
                        panic_listeners,
                    );
                },
            }
        });
        RasterizationResult::PendingRasterization
    }

    /// Add a new listener for the given pending image id. If the image is already present,
    /// the responder will still receive the expected response.
    fn add_listener(&self, listener: ImageLoadListener) {
        let mut store = self.store.lock();
        self.add_listener_with_store(&mut store, listener);
    }

    fn evict_completed_image(
        &self,
        url: &ServoUrl,
        origin: &ImmutableOrigin,
        cors_setting: &Option<CorsSettings>,
    ) {
        let (pending_raster, pending_load_listeners) = {
            let mut store = self.store.lock();
            let pending_raster = store.remove_loaded_image(url, origin, cors_setting);
            let pending_load_listeners = store
                .pending_loads
                .remove_by_url(url, origin, cors_setting)
                .map(|load| load.listeners)
                .unwrap_or_default();
            (pending_raster, pending_load_listeners)
        };
        notify_evicted_listeners(pending_raster, pending_load_listeners);
    }

    fn evict_rasterized_image(&self, svg_id: &Uuid) {
        let (pending_raster, pending_load_listeners) = {
            let mut store = self.store.lock();
            let mut evicted_ids: Vec<PendingImageId> = Vec::new();
            if let Some(mapped_image_id) = store.svg_id_image_id_map.remove(svg_id) {
                evicted_ids.push(mapped_image_id);
            }
            store.svg_next_seq.remove(svg_id);
            store.svg_latest_queued_seq.remove(svg_id);
            store.svg_latest_completed_seq.remove(svg_id);
            store.pending_svg_ids.retain(|id, (pending_svg_id, _)| {
                if pending_svg_id == svg_id {
                    if !evicted_ids.contains(id) {
                        evicted_ids.push(*id);
                    }
                    false
                } else {
                    true
                }
            });
            let mut pending_raster = Vec::new();
            let mut pending_load_listeners = Vec::new();
            for mapped_image_id in evicted_ids {
                if let Some(pending_load) = store.pending_loads.remove(&mapped_image_id) {
                    pending_load_listeners.extend(pending_load.listeners);
                }
                store.vector_images.remove(&mapped_image_id);
                store
                    .superseded_rasterization_tasks
                    .retain(|(id, _)| *id != mapped_image_id);
                let images_to_remove = store
                    .rasterized_vector_images
                    .keys()
                    .filter(|(id, _size)| *id == mapped_image_id)
                    .cloned()
                    .collect::<Vec<_>>();
                for (id, requested_size) in images_to_remove {
                    let listeners = store.remove_rasterized_vector_image(&id, &requested_size);
                    if !listeners.is_empty() {
                        pending_raster.push((id, requested_size, listeners));
                    }
                }
                store
                    .svg_rasterization_task_store
                    .remove_all_for_id(mapped_image_id);
            }
            (pending_raster, pending_load_listeners)
        };
        notify_evicted_listeners(pending_raster, pending_load_listeners);
    }

    fn get_last_rasterized_svg_image(
        &self,
        svg_id: &Uuid,
        requested_size: DeviceIntSize,
    ) -> Option<RasterImage> {
        let mut store = self.store.lock();
        let old_id = *store.svg_id_image_id_map.get(svg_id)?;
        let next_seq = store.next_lru_seq();
        if requested_size.width > 0 &&
            requested_size.height > 0 &&
            let Some(entry) = store
                .rasterized_vector_images
                .get_mut(&(old_id, requested_size)) &&
            let Some(result) = entry.result.as_ref()
        {
            entry.last_used_seq = next_seq;
            return Some(result.clone());
        }
        store
            .rasterized_vector_images
            .iter_mut()
            .find_map(|((id, _), entry)| {
                if *id == old_id &&
                    let Some(result) = entry.result.as_ref()
                {
                    entry.last_used_seq = next_seq;
                    Some(result.clone())
                } else {
                    None
                }
            })
    }

    /// Inform the image cache about a response for a pending request.
    fn notify_pending_response(&self, id: PendingImageId, action: FetchResponseMsg) {
        match (action, id) {
            (FetchResponseMsg::ProcessRequestBody(..), _) |
            (FetchResponseMsg::ProcessCspViolations(..), _) => (),
            (FetchResponseMsg::ProcessResponse(_, response), _) => {
                debug!("Received {:?} for {:?}", response.as_ref().map(|_| ()), id);
                let mut store = self.store.lock();
                if let Some(pending_load) = store.pending_loads.get_by_key_mut(&id) {
                    let (cors_status, metadata): (_, Option<Metadata>) = match response {
                        Ok(fetch_metadata) => {
                            (fetch_metadata.cors_status(), Some(fetch_metadata.into()))
                        },
                        Err(_) => (CorsStatus::Unsafe, None),
                    };
                    let (final_url, content_type) = metadata.map_or((None, None), |metadata| {
                        (
                            Some(metadata.final_url),
                            metadata
                                .content_type
                                .map(|content_type| content_type.into_inner().into()),
                        )
                    });
                    pending_load.final_url = final_url;
                    pending_load.content_type = content_type;
                    pending_load.cors_status = cors_status;
                } else {
                    debug!("Pending load for id {:?} already evicted from cache", id);
                }
            },
            (FetchResponseMsg::ProcessResponseChunk(_, data), _) => {
                debug!("Got some data for {:?}", id);
                let mut store = self.store.lock();
                if let Some(pending_load) = store.pending_loads.get_by_key_mut(&id) {
                    pending_load.bytes.extend_from_slice(&data);

                    // jmr0 TODO: possibly move to another task?
                    if pending_load.metadata.is_none() {
                        let mut reader = std::io::Cursor::new(pending_load.bytes.as_slice());
                        if let Ok(info) = imsz_from_reader(&mut reader) {
                            let img_metadata = ImageMetadata {
                                width: info.width as u32,
                                height: info.height as u32,
                            };
                            for listener in &pending_load.listeners {
                                listener.respond(ImageResponse::MetadataLoaded(img_metadata));
                            }
                            pending_load.metadata = Some(img_metadata);
                        }
                    }
                } else {
                    debug!("Pending load for id {:?} already evicted from cache", id);
                }
            },
            (FetchResponseMsg::ProcessResponseEOF(_, result, timing), key) => {
                debug!("Received EOF for {:?}", key);
                match result {
                    Ok(_) => {
                        let (bytes, cors_status, content_type, is_sync_data_svg, display_size_hint) = {
                            let mut store = self.store.lock();
                            let cache_key = store.pending_loads.get_by_key_mut(&id).map(|pl| {
                                (pl.url.clone(), pl.load_origin.clone(), pl.cors_setting)
                            });
                            let display_size_hint = cache_key
                                .as_ref()
                                .and_then(|k| store.display_size_hints.get(k).copied());
                            if let Some(pending_load) = store.pending_loads.get_by_key_mut(&id) {
                                pending_load.result = Some(Ok(()));
                                pending_load.response_end = Some(
                                    timing.response_end.unwrap_or_else(CrossProcessInstant::now),
                                );
                                debug!("Async decoding {} ({:?})", pending_load.url, key);
                                let is_sync_data_svg = pending_load.url.scheme() == "data" &&
                                    pending_load.content_type.as_ref().is_some_and(|ct| {
                                        ct.type_() == mime::IMAGE &&
                                            ct.subtype() == mime::SVG &&
                                            matches!(ct.suffix(), Some(mime::XML) | None)
                                    });
                                (
                                    pending_load.bytes.mark_complete(),
                                    pending_load.cors_status,
                                    pending_load.content_type.clone(),
                                    is_sync_data_svg,
                                    display_size_hint,
                                )
                            } else {
                                debug!("Pending load for id {:?} already evicted from cache", id);
                                return;
                            }
                        };

                        if is_sync_data_svg {
                            let msg = decode_bytes_sync(
                                key,
                                &bytes,
                                cors_status,
                                content_type,
                                self.usvg_options.clone(),
                                display_size_hint,
                            );
                            self.store.lock().handle_decoder(msg);
                        } else {
                            let local_store = self.store.clone();
                            let usvg_options = self.usvg_options.clone();
                            self.thread_pool.spawn(move || {
                                let msg = decode_bytes_sync(
                                    key,
                                    &bytes,
                                    cors_status,
                                    content_type,
                                    usvg_options,
                                    display_size_hint,
                                );
                                local_store.lock().handle_decoder(msg);
                            });
                        }
                    },
                    Err(error) => {
                        debug!("Processing error for {key:?}: {error:?}");
                        let mut store = self.store.lock();
                        let load_result = if error == NetworkError::BlockedByFilter {
                            LoadResult::BlockedByFilter
                        } else {
                            LoadResult::FailedToLoadOrDecode
                        };
                        store.complete_load(id, load_result)
                    },
                }
            },
            (FetchResponseMsg::ProcessContentLength(_response_id, size), _key) => {
                let mut store = self.store.lock();
                if let Some(pending_load) = store.pending_loads.get_by_key_mut(&id) {
                    pending_load.bytes.set_capacity(size);
                }
            },
        }
    }

    /// This method does not block
    fn dispatch_fill_key_cache_with_batch_of_keys(&self, image_keys: Vec<WebRenderImageKey>) {
        // This is safe to do because of the following reason.
        // The only way this can be in a unwelcome state is the following chain of events
        // dispatch_fill_key -> get_image_key -> fetch_image_keys -> insert_keys_and_load_images.
        // However, we ignore all calls for this when the state is set to processing. Returning
        // the state to anything else enforces that we have the exclusive write access to the KeyCache.
        self.store.lock().key_cache.cache = KeyCacheState::Processing;

        let store = self.store.clone();
        self.thread_pool.spawn(move || {
            store.lock().insert_keys_and_load_images(image_keys);
        });
    }

    fn clear(&self) {
        self.store.lock().clear();
    }

    fn purge_inactive_decoded_memory(&self) {
        self.store.lock().purge_inactive_decoded_memory();
    }

    fn evict_decoded_bitmap_for_viewport(
        &self,
        url: &ServoUrl,
        origin: &ImmutableOrigin,
        cors_setting: &Option<CorsSettings>,
    ) -> u64 {
        self.store
            .lock()
            .evict_decoded_bitmap_for_viewport(url, origin, cors_setting)
    }

    fn request_priority_redecode_for_viewport(
        &self,
        url: ServoUrl,
        origin: ImmutableOrigin,
        cors_setting: Option<CorsSettings>,
        pipeline_id: PipelineId,
        callback: ImageCacheResponseCallback,
    ) -> Option<Image> {
        let mut store = self.store.lock();
        if let Some(Ok((image, _))) =
            store.get_completed_image_if_available(url.clone(), origin.clone(), cors_setting)
        {
            return Some(image);
        }
        if let Some(source) = store.take_evicted_compressed_source(&url, &origin, cors_setting) {
            let _ = self.spawn_redecode_from_source(
                &mut store,
                url,
                &origin,
                cors_setting,
                source,
                Some((pipeline_id, callback)),
            );
            return None;
        }
        let existing_key = store
            .pending_loads
            .url_to_load_key
            .get(&(url, origin, cors_setting))
            .copied();
        if let Some(key) = existing_key &&
            let Some(pending_load) = store.pending_loads.get_by_key_mut(&key)
        {
            pending_load.add_listener(ImageLoadListener::new(callback, pipeline_id, key));
        }
        None
    }

    fn decode_evicted_raster_sync(
        &self,
        url: &ServoUrl,
        origin: &ImmutableOrigin,
        cors_setting: &Option<CorsSettings>,
    ) -> Option<Arc<RasterImage>> {
        let source = {
            let mut store = self.store.lock();
            if let Some(Ok((Image::Raster(image), _))) =
                store.get_completed_image_if_available(url.clone(), origin.clone(), *cors_setting) &&
                !image.is_downscaled()
            {
                return Some(image);
            }
            let key = (url.clone(), origin.clone(), *cors_setting);
            store
                .completed_loads
                .get(&key)
                .and_then(|load| load.compressed_source.clone())?
        };
        load_from_memory(&source.bytes, source.cors_status).map(Arc::new)
    }

    fn rasterize_vector_image_sync(
        &self,
        image_id: PendingImageId,
        requested_size: DeviceIntSize,
    ) -> Option<RasterImage> {
        let (svg_tree, cors_status, tinyskia_requested_size) = {
            let mut store = self.store.lock();
            let vector_image = store.vector_images.get(&image_id)?.clone();
            let svg_tree = vector_image.svg_tree?;

            let natural_size = svg_tree.size().to_int_size();
            let natural_tinyskia_size = {
                let width = natural_size.width().min(MAX_SVG_PIXMAP_DIMENSION);
                let height = natural_size.height().min(MAX_SVG_PIXMAP_DIMENSION);
                tiny_skia::IntSize::from_wh(width, height)
            };
            let tinyskia_requested_size = {
                let width = requested_size
                    .width
                    .try_into()
                    .unwrap_or(0)
                    .min(MAX_SVG_PIXMAP_DIMENSION);
                let height = requested_size
                    .height
                    .try_into()
                    .unwrap_or(0)
                    .min(MAX_SVG_PIXMAP_DIMENSION);
                tiny_skia::IntSize::from_wh(width, height).or(natural_tinyskia_size)?
            };
            natural_tinyskia_size?;

            let next_seq = store.lru_seq_counter.wrapping_add(1);
            let cache_key_size = DeviceIntSize::new(
                tinyskia_requested_size.width() as i32,
                tinyskia_requested_size.height() as i32,
            );
            if let Some(entry) = store
                .rasterized_vector_images
                .get_mut(&(image_id, cache_key_size))
                && let Some(result) = entry.result.as_ref()
            {
                entry.last_used_seq = next_seq;
                let image = result.clone();
                store.lru_seq_counter = next_seq;
                return Some(image);
            }

            (svg_tree, vector_image.cors_status, tinyskia_requested_size)
        };

        let tree_size = svg_tree.size();
        if tree_size.width() <= 0.0 || tree_size.height() <= 0.0 {
            return None;
        }
        let transform = tiny_skia::Transform::from_scale(
            tinyskia_requested_size.width() as f32 / tree_size.width(),
            tinyskia_requested_size.height() as f32 / tree_size.height(),
        );
        let mut pixmap = tiny_skia::Pixmap::new(
            tinyskia_requested_size.width(),
            tinyskia_requested_size.height(),
        )?;

        SUPPRESS_ABORT_IN_PANIC_HOOK.set(true);
        let resvg_result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            resvg::render(&svg_tree, transform, &mut pixmap.as_mut());

            let bytes = pixmap.take();
            let frame = ImageFrame {
                delay: None,
                byte_range: 0..bytes.len(),
                width: tinyskia_requested_size.width(),
                height: tinyskia_requested_size.height(),
            };

            RasterImage {
                metadata: ImageMetadata {
                    width: tinyskia_requested_size.width(),
                    height: tinyskia_requested_size.height(),
                },
                format: PixelFormat::RGBA8,
                frames: vec![frame],
                bytes: Arc::new(bytes),
                id: None,
                cors_status,
                load_time: None,
                is_opaque: false,
                loop_count: None,
                color_space: SnapshotColorSpace::Srgb,
            }
        }));
        SUPPRESS_ABORT_IN_PANIC_HOOK.set(false);

        match resvg_result {
            Ok(raster_image) => Some(raster_image),
            Err(_) => {
                warn!(
                    "resvg panicked while synchronously rasterizing SVG image {image_id:?} at {:?}",
                    tinyskia_requested_size
                );
                None
            },
        }
    }

    fn get_broken_image_icon(&self) -> Option<Arc<RasterImage>> {
        let store = self.store.lock();
        store
            .broken_image_icon_image
            .get_or_init(|| {
                let mut image = load_from_memory(&self.broken_image_icon_data, CorsStatus::Unsafe)
                    .or_else(|| load_from_memory(FALLBACK_RIPPY, CorsStatus::Unsafe))?;
                let image_key = store
                    .paint_api
                    .generate_image_key_blocking(store.webview_id)
                    .expect("Could not generate image key for broken image icon");
                set_webrender_image_key(&store.paint_api, &mut image, image_key);
                Some(Arc::new(image))
            })
            .clone()
    }

    fn get_or_create_mask_image_key(
        &self,
        source_image: &RasterImage,
        mode: MaskImageMode,
    ) -> Option<WebRenderImageKey> {
        let source_key = source_image.id?;
        {
            let store = self.store.lock();
            if let Some(&mask_key) = store.mask_image_keys.get(&(source_key, mode)) {
                return Some(mask_key);
            }
        }

        let mask_bytes = extract_r8_mask_bytes(source_image, mode)?;
        let mut store = self.store.lock();
        if let Some(&mask_key) = store.mask_image_keys.get(&(source_key, mode)) {
            return Some(mask_key);
        }

        let mask_key = store.allocate_image_key_sync()?;

        let (decoded_w, decoded_h) = source_image.decoded_dimensions();
        let descriptor = webrender_api::ImageDescriptor {
            size: DeviceIntSize::new(decoded_w as i32, decoded_h as i32),
            stride: None,
            format: webrender_api::ImageFormat::R8,
            offset: 0,
            flags: webrender_api::ImageDescriptorFlags::empty(),
        };
        let data = SerializableImageData::Raw(
            servo_base::generic_channel::GenericSharedMemory::from_vec(mask_bytes),
        );
        store.paint_api.add_image(mask_key, descriptor, data, false);
        store.mask_image_keys.insert((source_key, mode), mask_key);
        Some(mask_key)
    }

    fn get_r8_mask_image_key(&self, cache_key: u64) -> Option<WebRenderImageKey> {
        let mut store = self.store.lock();
        let next_seq = store.lru_seq_counter.wrapping_add(1);
        let entry = store.r8_mask_image_keys.get_mut(&cache_key)?;
        entry.last_used_seq = next_seq;
        let image_key = entry.image_key;
        store.lru_seq_counter = next_seq;
        Some(image_key)
    }

    fn get_or_create_r8_mask_image_key(
        &self,
        cache_key: u64,
        size: DeviceIntSize,
        data: &[u8],
    ) -> Option<WebRenderImageKey> {
        let width = usize::try_from(size.width).ok()?;
        let height = usize::try_from(size.height).ok()?;
        let pixel_count = width.checked_mul(height)?;
        if pixel_count == 0 || data.len() != pixel_count {
            return None;
        }

        let mut store = self.store.lock();
        let next_seq = store.lru_seq_counter.wrapping_add(1);
        if let Some(entry) = store.r8_mask_image_keys.get_mut(&cache_key) {
            entry.last_used_seq = next_seq;
            let image_key = entry.image_key;
            store.lru_seq_counter = next_seq;
            return Some(image_key);
        }

        let mask_key = store.allocate_image_key_sync()?;
        let mut deletions = smallvec::SmallVec::<[ImageUpdate; 1]>::new();
        while store.r8_mask_image_keys.len() >= MAX_SYNTHETIC_R8_MASK_CACHE_ENTRIES {
            let Some(&oldest_key) = store
                .r8_mask_image_keys
                .iter()
                .min_by_key(|(_, entry)| entry.last_used_seq)
                .map(|(key, _)| key)
            else {
                break;
            };
            if let Some(removed) = store.r8_mask_image_keys.remove(&oldest_key) {
                deletions.push(ImageUpdate::DeleteImage(removed.image_key));
            }
        }
        if !deletions.is_empty() {
            store
                .paint_api
                .update_images(store.webview_id.into(), deletions);
        }

        let descriptor = webrender_api::ImageDescriptor {
            size,
            stride: None,
            format: webrender_api::ImageFormat::R8,
            offset: 0,
            flags: webrender_api::ImageDescriptorFlags::empty(),
        };
        let image_data = SerializableImageData::Raw(
            servo_base::generic_channel::GenericSharedMemory::from_vec(data.to_vec()),
        );
        store
            .paint_api
            .add_image(mask_key, descriptor, image_data, false);
        let seq = store.next_lru_seq();
        store.r8_mask_image_keys.insert(
            cache_key,
            SyntheticR8MaskEntry {
                image_key: mask_key,
                last_used_seq: seq,
            },
        );
        Some(mask_key)
    }

    fn set_raster_resize_callback(&self, callback: ImageCacheResponseCallback) {
        self.store.lock().raster_resize_callback = Some(Arc::new(Mutex::new(callback)));
    }

    fn hint_raster_display_size(&self, image_key: WebRenderImageKey, target_size: DeviceIntSize) {
        if target_size.width <= 0 || target_size.height <= 0 {
            return;
        }
        let mut store = self.store.lock();
        let Some(cache_key) = store.wr_key_to_image_key.get(&image_key).cloned() else {
            return;
        };
        self.record_hint_and_maybe_resize(&mut store, cache_key, target_size);
    }

    fn hint_raster_display_size_for_url(
        &self,
        url: &ServoUrl,
        origin: &ImmutableOrigin,
        cors_setting: &Option<CorsSettings>,
        target_size: DeviceIntSize,
    ) {
        if target_size.width <= 0 || target_size.height <= 0 {
            return;
        }
        let mut store = self.store.lock();
        let cache_key = (url.clone(), origin.clone(), *cors_setting);
        self.record_hint_and_maybe_resize(&mut store, cache_key, target_size);
    }
}

impl ImageCacheStore {
    fn allocate_image_key_sync(&mut self) -> Option<WebRenderImageKey> {
        match self.key_cache.cache {
            KeyCacheState::Ready(ref mut cache) => {
                if let Some(image_key) = cache.pop() {
                    Some(image_key)
                } else {
                    self.fetch_more_image_keys();
                    self.paint_api.generate_image_key_blocking(self.webview_id)
                }
            },
            _ => self.paint_api.generate_image_key_blocking(self.webview_id),
        }
    }

    /// Clear the image cache.
    // Webrender currently does not care about keys that are loaded but do not have an image attached to it.
    fn clear(&mut self) {
        let deletions: smallvec::SmallVec<_> = self
            .completed_loads
            .values()
            .filter_map(|load| match &load.image_response {
                ImageResponse::Loaded(Image::Raster(image), _) => {
                    image.id.map(ImageUpdate::DeleteImage)
                },
                _ => None,
            })
            .chain(
                self.rasterized_vector_images
                    .values()
                    .filter_map(|task| task.result.as_ref()?.id.map(ImageUpdate::DeleteImage)),
            )
            .chain(
                self.broken_image_icon_image
                    .get()
                    .and_then(|icon| icon.as_ref())
                    .and_then(|icon| icon.id)
                    .map(ImageUpdate::DeleteImage),
            )
            .chain(
                self.mask_image_keys
                    .values()
                    .copied()
                    .map(ImageUpdate::DeleteImage),
            )
            .chain(
                self.r8_mask_image_keys
                    .values()
                    .map(|entry| ImageUpdate::DeleteImage(entry.image_key)),
            )
            .collect();
        if !deletions.is_empty() {
            self.paint_api
                .update_images(self.webview_id.into(), deletions);
        }
        // Clear these fields, since `clear()` will be called multiple times,
        // explicitly on pipeline close, and again on Drop (as a safeguard,
        // since we could forget to explicitly clear).
        self.completed_loads = Default::default();
        self.vector_images = Default::default();
        self.rasterized_vector_images = Default::default();
        self.svg_rasterization_task_store = Default::default();
        self.svg_id_image_id_map = Default::default();
        self.pending_svg_ids = Default::default();
        self.svg_next_seq = Default::default();
        self.svg_latest_queued_seq = Default::default();
        self.svg_latest_completed_seq = Default::default();
        self.superseded_rasterization_tasks = Default::default();
        self.mask_image_keys = Default::default();
        self.r8_mask_image_keys = Default::default();
        self.pending_loads = Default::default();
        self.key_cache = Default::default();
        self.wr_key_to_image_key = Default::default();
        self.display_size_hints = Default::default();
        self.in_flight_raster_resizes = Default::default();
        self.total_decoded_bytes = 0;

        let _ = self.broken_image_icon_image.take();
    }

    /// Releases expendable decoded/mask image caches for hidden/throttled tabs while preserving
    /// any `RasterImage` still held by a live DOM element (`Arc::strong_count > 1`).
    fn purge_inactive_decoded_memory(&mut self) {
        let mut deletions = smallvec::SmallVec::new();

        for key in self.mask_image_keys.values().copied() {
            deletions.push(ImageUpdate::DeleteImage(key));
        }
        self.mask_image_keys.clear();

        for entry in self.r8_mask_image_keys.values() {
            deletions.push(ImageUpdate::DeleteImage(entry.image_key));
        }
        self.r8_mask_image_keys.clear();

        let mut reclaimed_bytes = 0usize;
        self.completed_loads.retain(|_, load| {
            let unreferenced_raster = match &load.image_response {
                ImageResponse::Loaded(Image::Raster(image), _) => Arc::strong_count(image) == 1,
                _ => false,
            };
            if unreferenced_raster {
                if let ImageResponse::Loaded(Image::Raster(image), _) = &load.image_response &&
                    let Some(id) = image.id
                {
                    self.wr_key_to_image_key.remove(&id);
                    deletions.push(ImageUpdate::DeleteImage(id));
                }
                reclaimed_bytes = reclaimed_bytes.saturating_add(load.decoded_bytes);
                false
            } else {
                true
            }
        });
        self.total_decoded_bytes = self.total_decoded_bytes.saturating_sub(reclaimed_bytes);

        if !deletions.is_empty() {
            self.paint_api
                .update_images(self.webview_id.into(), deletions);
        }
    }
}

impl Drop for ImageCacheStore {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(feature = "test-util")]
impl ImageCacheImpl {
    pub fn decoded_bytes(&self) -> usize {
        self.store.lock().total_decoded_bytes
    }

    pub fn max_decoded_bytes(&self) -> usize {
        self.store.lock().max_decoded_bytes
    }
}

impl ImageCacheImpl {
    /// Records the maximum hinted display size for `cache_key` and, if the image is already
    /// decoded with retained compressed bytes, asynchronously downscales (when `decoded_area >= 2x
    /// desired_area`) or upscales (on zoom/resize when `desired > decoded * 1.1`) on the decoder
    /// thread pool without any network fetch.
    fn record_hint_and_maybe_resize(
        &self,
        store: &mut ImageCacheStore,
        cache_key: ImageKey,
        target_size: DeviceIntSize,
    ) {
        let effective_target = store
            .display_size_hints
            .entry(cache_key.clone())
            .and_modify(|existing| {
                existing.width = existing.width.max(target_size.width);
                existing.height = existing.height.max(target_size.height);
            })
            .or_insert(target_size);
        let effective_target = *effective_target;

        if store.in_flight_raster_resizes.contains(&cache_key) {
            return;
        }
        let Some(load) = store.completed_loads.get(&cache_key) else {
            return;
        };
        let Some(source) = load.compressed_source.clone() else {
            return;
        };
        let ImageResponse::Loaded(Image::Raster(ref raster), _) = load.image_response else {
            return;
        };
        if raster.should_animate() {
            return;
        }
        let Some(wr_key) = raster.id else {
            return;
        };

        let intr_w = raster.metadata.width;
        let intr_h = raster.metadata.height;
        let (dec_w, dec_h) = raster.decoded_dimensions();
        let desired =
            compute_downscaled_dimensions(intr_w, intr_h, effective_target).unwrap_or((intr_w, intr_h));

        let needs_upscale = (desired.0 > dec_w || desired.1 > dec_h) &&
            ((desired.0 as f32) > (dec_w as f32) * 1.1 || (desired.1 as f32) > (dec_h as f32) * 1.1);
        let dec_area = (dec_w as u64).saturating_mul(dec_h as u64);
        let desired_area = (desired.0 as u64).saturating_mul(desired.1 as u64);
        let needs_downscale = (desired.0 < dec_w || desired.1 < dec_h) &&
            desired_area > 0 &&
            dec_area >= desired_area.saturating_mul(2);

        if !needs_upscale && !needs_downscale {
            return;
        }

        store.in_flight_raster_resizes.insert(cache_key.clone());
        let local_store = self.store.clone();
        self.thread_pool.spawn(move || {
            let decoded = load_from_memory(&source.bytes, source.cors_status).map(|img| {
                if desired != (intr_w, intr_h) {
                    downscale_raster_image(img, effective_target)
                } else {
                    img
                }
            });

            let mut notify: Option<(
                Arc<Mutex<ImageCacheResponseCallback>>,
                RasterImageResizedResponse,
            )> = None;
            {
                let mut store = local_store.lock();
                store.in_flight_raster_resizes.remove(&cache_key);
                if let Some(mut resized) = decoded {
                    let existing_meta = store.completed_loads.get(&cache_key).and_then(|load| {
                        if let ImageResponse::Loaded(Image::Raster(ref cur), ref final_url) =
                            load.image_response
                        {
                            (cur.id == Some(wr_key)).then(|| (cur.load_time, final_url.clone()))
                        } else {
                            None
                        }
                    });
                    if let Some((load_time, final_url)) = existing_meta {
                        resized.id = Some(wr_key);
                        resized.load_time = load_time;
                        let (descriptor, shm, _) =
                            resized.webrender_image_descriptor_and_data_for_frame(0);
                        store.paint_api.update_image(
                            wr_key,
                            descriptor,
                            SerializableImageData::Raw(shm),
                            None,
                        );
                        store.delete_mask_images_for_source(wr_key);

                        let new_bytes = raster_image_decoded_bytes(&resized);
                        let new_arc = Arc::new(resized);
                        let new_image = Image::Raster(new_arc);
                        if let Some(load) = store.completed_loads.get_mut(&cache_key) {
                            let old_bytes = load.decoded_bytes;
                            load.decoded_bytes = new_bytes;
                            load.image_response =
                                ImageResponse::Loaded(new_image.clone(), final_url);
                            store.total_decoded_bytes = store
                                .total_decoded_bytes
                                .saturating_sub(old_bytes)
                                .saturating_add(new_bytes);
                        }
                        if let Some(cb) = store.raster_resize_callback.clone() {
                            notify = Some((
                                cb,
                                RasterImageResizedResponse {
                                    pipeline_id: store.pipeline_id,
                                    url: cache_key.0.clone(),
                                    image: new_image,
                                },
                            ));
                        }
                    }
                }
            }
            if let Some((cb, response)) = notify {
                (cb.lock())(ImageCacheResponseMessage::RasterImageResized(response));
            }
        });
    }

    /// Starts an asynchronous decode task on `self.thread_pool` from a retained
    /// [`CompressedImageSource`] without touching the network.
    fn spawn_redecode_from_source(
        &self,
        store: &mut ImageCacheStore,
        url: ServoUrl,
        origin: &ImmutableOrigin,
        cors_setting: Option<CorsSettings>,
        source: CompressedImageSource,
        listener: Option<(PipelineId, ImageCacheResponseCallback)>,
    ) -> LoadKey {
        let bytes = source.bytes.clone();
        let cors_status = source.cors_status;
        let content_type = source.content_type.clone();
        let display_size_hint = store
            .display_size_hints
            .get(&(url.clone(), origin.clone(), cors_setting))
            .copied();
        let key = match store.pending_loads.get_cached(url, origin, cors_setting) {
            CacheResult::Hit(key, pending_load) => {
                if let Some((pipeline_id, callback)) = listener {
                    pending_load.add_listener(ImageLoadListener::new(callback, pipeline_id, key));
                }
                return key;
            },
            CacheResult::Miss(Some((key, pending_load))) => {
                pending_load.bytes = ImageBytes::Complete(source.bytes);
                pending_load.metadata = Some(source.metadata);
                pending_load.result = Some(Ok(()));
                pending_load.response_end = source.response_end;
                pending_load.cors_status = source.cors_status;
                pending_load.final_url = Some(source.final_url);
                pending_load.content_type = source.content_type;
                if let Some((pipeline_id, callback)) = listener {
                    pending_load.add_listener(ImageLoadListener::new(callback, pipeline_id, key));
                }
                key
            },
            CacheResult::Miss(None) => unreachable!(),
        };

        let local_store = self.store.clone();
        let usvg_options = self.usvg_options.clone();
        self.thread_pool.spawn(move || {
            let msg = decode_bytes_sync(
                key,
                &bytes,
                cors_status,
                content_type,
                usvg_options,
                display_size_hint,
            );
            local_store.lock().handle_decoder(msg);
        });
        key
    }

    /// Require self.store.lock() before calling.
    fn add_listener_with_store(&self, store: &mut ImageCacheStore, listener: ImageLoadListener) {
        let id = listener.id;
        if let Some(load) = store.pending_loads.get_by_key_mut(&id) {
            if let Some(ref metadata) = load.metadata {
                listener.respond(ImageResponse::MetadataLoaded(*metadata));
            }
            load.add_listener(listener);
            return;
        }
        let next_seq = store.lru_seq_counter.wrapping_add(1);
        if let Some(load) = store.completed_loads.values_mut().find(|l| l.id == id) {
            load.last_used_seq = next_seq;
            let response = load.image_response.clone();
            store.lru_seq_counter = next_seq;
            listener.respond(response);
            return;
        }
        warn!("Couldn't find cached entry for listener {:?}", id);
        listener.respond(ImageResponse::FailedToLoadOrDecode);
    }
}

fn is_svg_cycle_template_tag(tag: &str) -> bool {
    matches!(
        tag,
        "clipPath"
            | "mask"
            | "pattern"
            | "filter"
            | "linearGradient"
            | "radialGradient"
            | "marker"
    )
}

fn is_svg_isolated_definition_tag(tag: &str) -> bool {
    is_svg_cycle_template_tag(tag) || matches!(tag, "defs" | "symbol" | "style" | "script")
}

fn collect_svg_url_refs<'a>(value: &'a str, out: &mut Vec<&'a str>) {
    let bytes = value.as_bytes();
    let mut i = 0;
    while i + 4 <= bytes.len() {
        // ASCII `url(` bytes (< 0x80) only match on UTF-8 char boundaries.
        if bytes[i..i + 4].eq_ignore_ascii_case(b"url(") {
            let rest = &value[i + 4..];
            let Some(close_rel) = rest.find(')') else {
                break;
            };
            let inner = rest[..close_rel].trim();
            let inner = inner
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .or_else(|| inner.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                .unwrap_or(inner)
                .trim();
            if let Some(frag) = inner.strip_prefix('#').filter(|s| !s.is_empty()) {
                out.push(frag);
            }
            i += 4 + close_rel + 1;
        } else {
            i += 1;
        }
    }
}

fn collect_svg_element_refs<'a>(node: usvg::roxmltree::Node<'a, '_>, out: &mut Vec<&'a str>) {
    for attr in node.attributes() {
        match attr.name() {
            "clip-path" | "mask" | "fill" | "stroke" | "filter" | "marker" | "marker-start"
            | "marker-mid" | "marker-end" | "style" => {
                collect_svg_url_refs(attr.value(), out);
            },
            "href" => {
                if let Some(frag) = attr.value().trim().strip_prefix('#').filter(|s| !s.is_empty())
                {
                    out.push(frag);
                }
            },
            _ => {},
        }
    }
}

fn find_svg_cycle_nodes(adj: &[Vec<usize>]) -> Vec<bool> {
    let n = adj.len();
    let mut index_counter = 0usize;
    let mut indices = vec![None; n];
    let mut lowlink = vec![0usize; n];
    let mut on_scc_stack = vec![false; n];
    let mut scc_stack = Vec::new();
    let mut call_stack: Vec<(usize, usize)> = Vec::new();
    let mut in_cycle = vec![false; n];

    // Iterative Tarjan SCC detects length >= 1 cycles (including length 3+
    // missed by usvg::svgtree) without recursion stack overflow.
    for start in 0..n {
        if indices[start].is_some() {
            continue;
        }
        indices[start] = Some(index_counter);
        lowlink[start] = index_counter;
        index_counter += 1;
        scc_stack.push(start);
        on_scc_stack[start] = true;
        call_stack.push((start, 0));

        while let Some(&(u, edge_idx)) = call_stack.last() {
            if edge_idx < adj[u].len() {
                call_stack.last_mut().unwrap().1 += 1;
                let v = adj[u][edge_idx];
                if u == v {
                    in_cycle[u] = true;
                } else if indices[v].is_none() {
                    indices[v] = Some(index_counter);
                    lowlink[v] = index_counter;
                    index_counter += 1;
                    scc_stack.push(v);
                    on_scc_stack[v] = true;
                    call_stack.push((v, 0));
                } else if on_scc_stack[v] {
                    lowlink[u] = lowlink[u].min(indices[v].unwrap());
                }
            } else {
                call_stack.pop();
                if let Some(&(parent, _)) = call_stack.last() {
                    lowlink[parent] = lowlink[parent].min(lowlink[u]);
                }
                if lowlink[u] == indices[u].unwrap() {
                    let mut component = Vec::new();
                    while let Some(w) = scc_stack.pop() {
                        on_scc_stack[w] = false;
                        component.push(w);
                        if w == u {
                            break;
                        }
                    }
                    if component.len() > 1 {
                        for w in component {
                            in_cycle[w] = true;
                        }
                    }
                }
            }
        }
    }

    in_cycle
}

fn escape_xml_attr(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '"' => escaped.push_str("&quot;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn sanitize_cyclic_svg_templates(
    text: &str,
    doc: &usvg::roxmltree::Document<'_>,
) -> Option<String> {
    let mut id_nodes = Vec::new();
    let mut has_template = false;
    for node in doc.descendants().filter(|n| n.is_element()) {
        if let Some(id) = node.attribute("id").filter(|id| !id.is_empty()) {
            if is_svg_cycle_template_tag(node.tag_name().name()) {
                has_template = true;
            }
            id_nodes.push((node, id));
        }
    }
    if !has_template || id_nodes.is_empty() {
        return None;
    }

    let mut id_to_index = FxHashMap::default();
    for (idx, &(_, id)) in id_nodes.iter().enumerate() {
        id_to_index.entry(id).or_insert(idx);
    }

    let mut adj = vec![Vec::new(); id_nodes.len()];
    let mut walk_stack = Vec::new();
    let mut refs = Vec::new();
    for (idx, &(start_node, _)) in id_nodes.iter().enumerate() {
        walk_stack.clear();
        refs.clear();
        walk_stack.push(start_node);
        while let Some(cur) = walk_stack.pop() {
            collect_svg_element_refs(cur, &mut refs);
            for child in cur.children().filter(|c| c.is_element()) {
                if !is_svg_isolated_definition_tag(child.tag_name().name()) {
                    walk_stack.push(child);
                }
            }
        }
        let edges = &mut adj[idx];
        for target_id in &refs {
            if let Some(&target_idx) = id_to_index.get(target_id) {
                edges.push(target_idx);
            }
        }
        edges.sort_unstable();
        edges.dedup();
    }

    if adj.iter().all(Vec::is_empty) {
        return None;
    }

    let in_cycle = find_svg_cycle_nodes(&adj);
    let mut replacements: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    for (idx, &(node, id)) in id_nodes.iter().enumerate() {
        if !in_cycle[idx] || !is_svg_cycle_template_tag(node.tag_name().name()) {
            continue;
        }
        let range = node.range();
        let Some(raw) = text.get(range.clone()) else {
            continue;
        };
        let Some(qname) = raw
            .strip_prefix('<')
            .and_then(|s| {
                s.split(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
                    .next()
            })
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        replacements.push((range, format!("<{qname} id=\"{}\"/>", escape_xml_attr(id))));
    }

    if replacements.is_empty() {
        return None;
    }

    replacements.sort_unstable_by(|a, b| a.0.start.cmp(&b.0.start).then(b.0.end.cmp(&a.0.end)));

    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    for (range, replacement) in replacements {
        if range.start < cursor {
            continue;
        }
        let Some(prefix) = text.get(cursor..range.start) else {
            continue;
        };
        out.push_str(prefix);
        out.push_str(&replacement);
        cursor = range.end;
    }
    out.push_str(text.get(cursor..)?);
    Some(out)
}

#[cfg(test)]
mod svg_cycle_tests {
    use super::sanitize_cyclic_svg_templates;

    fn parse_sanitized_and_build_usvg(xml: &str) -> Option<String> {
        let opt = usvg::roxmltree::ParsingOptions {
            allow_dtd: true,
            ..Default::default()
        };
        let doc = usvg::roxmltree::Document::parse_with_options(xml, opt).expect("valid xml");
        let sanitized = sanitize_cyclic_svg_templates(xml, &doc);
        let xml_for_usvg = sanitized.as_deref().unwrap_or(xml);
        let usvg_doc = usvg::roxmltree::Document::parse_with_options(
            xml_for_usvg,
            usvg::roxmltree::ParsingOptions {
                allow_dtd: true,
                ..Default::default()
            },
        )
        .expect("sanitized xml");
        usvg::Tree::from_xmltree(&usvg_doc, &usvg::Options::default()).expect("usvg parse");
        sanitized
    }

    #[test]
    fn breaks_length_3_clip_path_cycle_without_stack_overflow() {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="200">
  <defs>
    <clipPath id="clip" clip-path="url(#clip2)">
      <rect x="0" y="0" width="200" height="200"/>
    </clipPath>
    <clipPath id="clip2" clip-path="url(#clip0)">
      <rect x="0" y="0" width="200" height="200"/>
    </clipPath>
    <clipPath id="clip0" clip-path="url(#clip)">
      <rect x="0" y="0" width="200" height="200"/>
    </clipPath>
    <mask id="mask1">
      <rect x="0" y="0" width="200" height="200" fill="white" clip-path="url(#clip)"/>
    </mask>
  </defs>
  <circle cx="100" cy="100" r="100" fill="blue" mask="url(#mask1)"/>
</svg>"##;
        let sanitized = parse_sanitized_and_build_usvg(svg).expect("should sanitize cycle");
        assert!(sanitized.contains(r#"<clipPath id="clip"/>"#));
        assert!(sanitized.contains(r#"<clipPath id="clip2"/>"#));
        assert!(sanitized.contains(r#"<clipPath id="clip0"/>"#));
        assert!(sanitized.contains(r#"<mask id="mask1">"#));
        assert!(sanitized.contains(r#"<circle"#));
        let doc2 = usvg::roxmltree::Document::parse(&sanitized).expect("reparse");
        assert!(sanitize_cyclic_svg_templates(&sanitized, &doc2).is_none());
    }

    #[test]
    fn breaks_indirect_cycle_via_style_use_and_unicode_and_skips_dag() {
        let cyclic = r##"<svg xmlns="http://www.w3.org/2000/svg" width="50" height="50">
  <defs>
    <g id="grupo"><!-- café -->
      <rect style="clip-path: URL(' #c1 ')" width="10" height="10"/>
    </g>
    <clipPath id="c1"><use xlink:href="#m1" xmlns:xlink="http://www.w3.org/1999/xlink"/></clipPath>
    <mask id="m1"><use href="#grupo"/></mask>
  </defs>
  <rect width="50" height="50" mask="url(#m1)"/>
</svg>"##;
        let sanitized = parse_sanitized_and_build_usvg(cyclic).expect("should sanitize mixed cycle");
        assert!(sanitized.contains(r#"<clipPath id="c1"/>"#));
        assert!(sanitized.contains(r#"<mask id="m1"/>"#));
        assert!(sanitized.contains(r#"<g id="grupo">"#));

        let acyclic = r##"<svg xmlns="http://www.w3.org/2000/svg" width="50" height="50">
  <defs>
    <clipPath id="a"><rect width="20" height="20"/></clipPath>
    <clipPath id="b" clip-path="url(#a)"><rect width="20" height="20"/></clipPath>
  </defs>
  <rect width="50" height="50" clip-path="url(#b)"/>
</svg>"##;
        assert!(parse_sanitized_and_build_usvg(acyclic).is_none());
    }
}

#[cfg(test)]
mod decode_to_display_size_tests {
    use std::sync::Arc;

    use pixels::{
        CorsStatus, ImageFrame, ImageMetadata, PixelFormat, RasterImage, SnapshotColorSpace,
    };
    use webrender_api::units::DeviceIntSize;

    use super::{compute_downscaled_dimensions, downscale_raster_image};

    #[test]
    fn downscales_when_intrinsic_area_is_at_least_2x_target_and_preserves_metadata() {
        // 2560x1440 rendered at 320x180 * 1.25 = 400x225 -> exact 16:9 ratio, area ratio ~41x.
        let target = DeviceIntSize::new(400, 225);
        assert_eq!(compute_downscaled_dimensions(2560, 1440, target), Some((400, 225)));

        // Intrinsic area < 2.0x target area must NOT downscale.
        assert_eq!(
            compute_downscaled_dimensions(500, 300, DeviceIntSize::new(400, 240)),
            None
        );

        let bytes = vec![128u8; 640 * 360 * 4];
        let image = RasterImage {
            metadata: ImageMetadata {
                width: 640,
                height: 360,
            },
            format: PixelFormat::RGBA8,
            frames: vec![ImageFrame {
                delay: None,
                byte_range: 0..bytes.len(),
                width: 640,
                height: 360,
            }],
            bytes: Arc::new(bytes),
            id: None,
            cors_status: CorsStatus::Safe,
            load_time: None,
            is_opaque: true,
            loop_count: None,
            color_space: SnapshotColorSpace::Srgb,
        };

        let scaled = downscale_raster_image(image, DeviceIntSize::new(200, 113));
        // Metadata stays at full intrinsic dimensions (`naturalWidth`/`naturalHeight`).
        assert_eq!(scaled.metadata.width, 640);
        assert_eq!(scaled.metadata.height, 360);
        // Frame 0 holds downscaled dimensions and marks the image as downscaled.
        assert_eq!(scaled.decoded_dimensions(), (201, 113));
        assert!(scaled.is_downscaled());
        assert_eq!(scaled.bytes.len(), 201 * 113 * 4);
    }
}
