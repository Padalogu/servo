/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use app_units::Au;
use embedder_traits::UntrustedNodeAddress;
use euclid::Size2D;
use fonts::FontContext;
use rustc_hash::FxHashMap;
use layout_api::{
    AnimatingImages, IFrameSizes, LayoutImageDestination, LayoutNode, PendingImage,
    PendingImageState, PendingRasterizationImage,
};
use net_traits::image_cache::{
    Image as CachedImage, ImageCache, ImageCacheResult, ImageOrMetadataAvailable, MaskImageMode,
    PendingImageId, RasterizationResult,
};
use net_traits::request::InternalRequest;
use parking_lot::{Mutex, RwLock};
use pixels::RasterImage;
use script::layout_dom::ServoLayoutNode;
use servo_base::id::PainterId;
use servo_url::{ImmutableOrigin, ServoUrl};
use style::context::SharedStyleContext;
use style::dom::OpaqueNode;
use style::values::computed::color::Color;
use style::values::computed::image::{Gradient, Image};
use style_traits::DevicePixel;
use uuid::Uuid;
use webrender_api::ImageKey;
use webrender_api::units::{DeviceIntSize, DeviceSize};

pub(crate) type CachedImageOrError = Result<CachedImage, ResolveImageError>;

pub(crate) struct LayoutContext<'a> {
    /// Bits shared by the layout and style system.
    pub style_context: SharedStyleContext<'a>,

    /// A FontContext to be used during layout.
    pub font_context: Arc<FontContext>,

    /// A collection of `<iframe>` sizes to send back to script.
    pub iframe_sizes: Mutex<IFrameSizes>,

    /// An [`ImageResolver`] used for resolving images during box and fragment
    /// tree construction. Later passed to display list construction.
    pub image_resolver: Arc<ImageResolver>,

    /// The [`PainterId`] that identifies which `RenderingContext` that this layout targets.
    pub painter_id: PainterId,

    /// Whether or not parallel layout should be allowed for this layout.
    pub allow_parallel_layout: bool,

    /// The minimum number of jobs that need to be larger than
    /// [`Self::parallelism_job_size_minimum`] in order to enable parallelism.
    pub parallelism_job_count_minimum: usize,

    /// The minimum size a job needs to be to be counted when determining if the number of
    /// jobs exceeds [`Self::parallelism_job_count_minimum`].
    pub parallelism_job_size_minimum: usize,

    /// The device dimensions on which this layout is running, in device pixels.
    pub device_size: Size2D<f32, DevicePixel>,

    /// Set during `RecalcStyle` if any traversed element carries
    /// `SELF_OR_ANCESTOR_HAS_SIZE_CONTAINER_TYPE`.
    pub has_size_containers: AtomicBool,

    /// Set during box traversal if any element uses `content-visibility: auto`.
    pub has_content_visibility_auto: AtomicBool,

    /// Last-remembered `(inline_size, block_size)` for elements with `content-visibility: auto`
    /// so skipping off-band subtrees preserves exact `scrollHeight` and zero layout jump.
    pub remembered_intrinsic_sizes: Arc<RwLock<FxHashMap<OpaqueNode, (Au, Au)>>>,
}

impl LayoutContext<'_> {
    pub(crate) fn remembered_intrinsic_size(&self, node: OpaqueNode) -> Option<(Au, Au)> {
        self.remembered_intrinsic_sizes.read().get(&node).copied()
    }

    pub(crate) fn record_remembered_intrinsic_size(
        &self,
        node: OpaqueNode,
        inline_size: Au,
        block_size: Au,
    ) {
        self.remembered_intrinsic_sizes
            .write()
            .insert(node, (inline_size, block_size));
    }
    pub(crate) fn should_parallelize(&self, number_of_jobs: usize) -> bool {
        self.allow_parallel_layout && number_of_jobs >= self.parallelism_job_count_minimum
    }

    pub(crate) fn should_parallelize_layout(&self, jobs: impl Iterator<Item = usize>) -> bool {
        self.allow_parallel_layout &&
            jobs.filter(|job| *job >= self.parallelism_job_size_minimum)
                .count() >=
                self.parallelism_job_count_minimum
    }
}

pub enum ResolvedImage<'a> {
    Gradient(&'a Gradient),
    Color(&'a Color),
    // The size is tracked explicitly as image-set images can specify their
    // natural resolution which affects the final size for raster images.
    Image {
        image: CachedImage,
        size: DeviceSize,
        url: ServoUrl,
    },
}

#[derive(Clone, Copy, Debug)]
pub enum ResolveImageError {
    LoadError,
    ImagePending,
    OnlyMetadata,
    InvalidUrl,
    MissingNode,
    ImageMissingFromImageSet,
    NotImplementedYet,
    None,
}

pub(crate) enum LayoutImageCacheResult {
    Pending,
    DataAvailable(ImageOrMetadataAvailable),
    LoadError,
}

pub(crate) struct ImageResolver {
    /// The origin of the `Document` that this [`ImageResolver`] resolves images for.
    pub origin: ImmutableOrigin,

    /// Reference to the script thread image cache.
    pub image_cache: Arc<dyn ImageCache>,

    /// A list of in-progress image loads to be shared with the script thread.
    pub pending_images: Mutex<Vec<PendingImage>>,

    /// A list of fully loaded vector images that need to be rasterized to a specific
    /// size determined by layout. This will be shared with the script thread.
    pub pending_rasterization_images: Mutex<Vec<PendingRasterizationImage>>,

    /// A list of `SVGSVGElement`s encountered during layout that are not
    /// serialized yet. This is needed to support inline SVGs as they are treated
    /// as replaced elements and the layout is responsible for triggering the
    /// network load for the corresponding serialized data: urls (similar to
    /// background images).
    pub pending_svg_elements_for_serialization: Mutex<Vec<UntrustedNodeAddress>>,

    /// A shared reference to script's map of DOM nodes with animated images. This is used
    /// to manage image animations in script and inform the script about newly animating
    /// nodes.
    pub animating_images: Arc<RwLock<AnimatingImages>>,

    // A cache that maps image resources used in CSS (e.g as the `url()` value
    // for `background-image` or `content` property) to the final resolved image data.
    pub resolved_images_cache: Arc<RwLock<HashMap<ServoUrl, CachedImageOrError>>>,

    /// The current animation timeline value used to properly initialize animating images.
    pub animation_timeline_value: f64,
}

impl Drop for ImageResolver {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            assert!(self.pending_images.lock().is_empty());
            assert!(self.pending_rasterization_images.lock().is_empty());
            assert!(
                self.pending_svg_elements_for_serialization
                    .lock()
                    .is_empty()
            );
        }
    }
}

impl ImageResolver {
    pub(crate) fn get_or_request_image_or_meta(
        &self,
        node: OpaqueNode,
        url: ServoUrl,
        destination: LayoutImageDestination,
        is_internal_request: InternalRequest,
    ) -> LayoutImageCacheResult {
        // Check for available image or start tracking.
        let cache_result =
            self.image_cache
                .get_cached_image_status(url.clone(), &self.origin, None);

        match cache_result {
            ImageCacheResult::Available(img_or_meta) => {
                LayoutImageCacheResult::DataAvailable(img_or_meta)
            },
            // Image has been requested, is still pending. Return no image for this paint loop.
            // When the image loads it will trigger a reflow and/or repaint.
            ImageCacheResult::Pending(id) => {
                let image = PendingImage {
                    state: PendingImageState::PendingResponse,
                    node: node.into(),
                    id,
                    origin: self.origin.clone(),
                    destination,
                    is_internal_request,
                };
                self.pending_images.lock().push(image);
                LayoutImageCacheResult::Pending
            },
            // Not yet requested - request image or metadata from the cache
            ImageCacheResult::ReadyForRequest(id) => {
                let image = PendingImage {
                    state: PendingImageState::Unrequested(url),
                    node: node.into(),
                    id,
                    origin: self.origin.clone(),
                    destination,
                    is_internal_request,
                };
                self.pending_images.lock().push(image);
                LayoutImageCacheResult::Pending
            },
            // Image failed to load or was blocked by filter, so return LoadError.
            ImageCacheResult::FailedToLoadOrDecode | ImageCacheResult::BlockedByFilter => {
                LayoutImageCacheResult::LoadError
            },
        }
    }

    pub(crate) fn handle_animated_image(&self, node: OpaqueNode, image: Arc<RasterImage>) {
        let mut animating_images = self.animating_images.write();
        if !image.should_animate() {
            animating_images.remove(node);
        } else {
            animating_images.maybe_insert_or_update(node, image, self.animation_timeline_value);
        }
    }

    pub(crate) fn get_cached_image_for_url(
        &self,
        node: OpaqueNode,
        url: ServoUrl,
        destination: LayoutImageDestination,
        is_internal_request: InternalRequest,
    ) -> Result<CachedImage, ResolveImageError> {
        if let Some(cached_image) = self.resolved_images_cache.read().get(&url) {
            return cached_image.clone();
        }

        let result =
            self.get_or_request_image_or_meta(node, url.clone(), destination, is_internal_request);
        match result {
            LayoutImageCacheResult::DataAvailable(img_or_meta) => match img_or_meta {
                ImageOrMetadataAvailable::ImageAvailable { image, .. } => {
                    if let Some(image) = image.as_raster_image() {
                        self.handle_animated_image(node, image);
                    }

                    let mut resolved_images_cache = self.resolved_images_cache.write();
                    resolved_images_cache.insert(url, Ok(image.clone()));
                    Ok(image)
                },
                ImageOrMetadataAvailable::MetadataAvailable(..) => {
                    Result::Err(ResolveImageError::OnlyMetadata)
                },
            },
            LayoutImageCacheResult::Pending => Result::Err(ResolveImageError::ImagePending),
            LayoutImageCacheResult::LoadError => {
                let error = Err(ResolveImageError::LoadError);
                self.resolved_images_cache
                    .write()
                    .insert(url, error.clone());
                error
            },
        }
    }

    pub(crate) fn rasterize_vector_image(
        &self,
        image_id: PendingImageId,
        size: DeviceIntSize,
        node: OpaqueNode,
        svg_id: Option<Uuid>,
    ) -> Option<RasterImage> {
        match self
            .image_cache
            .rasterize_vector_image(image_id, size, svg_id)
        {
            RasterizationResult::Image(raster_image) => Some(raster_image),
            RasterizationResult::PendingRasterization => {
                self.pending_rasterization_images
                    .lock()
                    .push(PendingRasterizationImage {
                        id: image_id,
                        node: node.into(),
                        size,
                    });
                None
            },
            RasterizationResult::InvalidSvgParameters => None,
        }
    }

    /// Resolve a cached image to a WebRender [`ImageKey`]
    pub(crate) fn image_key_from_cached_image(
        &self,
        image: &CachedImage,
        size: DeviceIntSize,
        node: Option<OpaqueNode>,
    ) -> Option<ImageKey> {
        match image {
            CachedImage::Raster(raster_image) => {
                let image_key = raster_image.id?;
                if !raster_image.should_animate() && size.width > 0 && size.height > 0 {
                    // Add 1.25x headroom over rendered device-pixel size to keep sampling sharp
                    // across fractional DPRs and minor zoom/layout changes.
                    let target_w = ((size.width as f32) * 1.25).ceil().clamp(1.0, i32::MAX as f32) as i32;
                    let target_h = ((size.height as f32) * 1.25).ceil().clamp(1.0, i32::MAX as f32) as i32;
                    self.image_cache
                        .hint_raster_display_size(image_key, DeviceIntSize::new(target_w, target_h));
                }
                Some(image_key)
            },
            CachedImage::Vector(vector_image) => node.and_then(|node| {
                self.rasterize_vector_image(vector_image.id, size, node, vector_image.svg_id)
                    .and_then(|rasterized_image| rasterized_image.id)
            }),
        }
    }

    /// Resolve a cached image to a single-channel `R8` WebRender [`ImageKey`] suitable for CSS `mask-image`.
    pub(crate) fn mask_image_key_from_cached_image(
        &self,
        image: &CachedImage,
        size: DeviceIntSize,
        node: Option<OpaqueNode>,
        mode: MaskImageMode,
    ) -> Option<ImageKey> {
        match image {
            CachedImage::Raster(raster_image) => self
                .image_cache
                .get_or_create_mask_image_key(raster_image, mode),
            CachedImage::Vector(vector_image) => node.and_then(|node| {
                let rasterized_image = self.rasterize_vector_image(
                    vector_image.id,
                    size,
                    node,
                    vector_image.svg_id,
                )?;
                self.image_cache
                    .get_or_create_mask_image_key(&rasterized_image, mode)
            }),
        }
    }

    /// Look up a cached synthetic single-channel `R8` WebRender [`ImageKey`] by `cache_key`.
    pub(crate) fn get_r8_mask_image_key(&self, cache_key: u64) -> Option<ImageKey> {
        self.image_cache.get_r8_mask_image_key(cache_key)
    }

    /// Look up or upload a synthetic single-channel `R8` WebRender [`ImageKey`] for `cache_key`.
    pub(crate) fn get_or_create_r8_mask_image_key(
        &self,
        cache_key: u64,
        size: DeviceIntSize,
        data: &[u8],
    ) -> Option<ImageKey> {
        self.image_cache
            .get_or_create_r8_mask_image_key(cache_key, size, data)
    }

    pub(crate) fn queue_svg_element_for_serialization(&self, element: ServoLayoutNode<'_>) {
        self.pending_svg_elements_for_serialization
            .lock()
            .push(element.opaque().into())
    }

    pub(crate) fn get_last_rasterized_svg_image(
        &self,
        svg_id: &Uuid,
        size: DeviceIntSize,
    ) -> Option<RasterImage> {
        self.image_cache
            .get_last_rasterized_svg_image(svg_id, size)
    }

    pub(crate) fn resolve_image<'a>(
        &self,
        node: Option<OpaqueNode>,
        image: &'a Image,
    ) -> Result<ResolvedImage<'a>, ResolveImageError> {
        match image {
            // TODO: Add support for PaintWorklet and CrossFade rendering.
            Image::None => Result::Err(ResolveImageError::None),
            Image::CrossFade(_) => Result::Err(ResolveImageError::NotImplementedYet),
            Image::PaintWorklet(_) => Result::Err(ResolveImageError::NotImplementedYet),
            Image::Gradient(gradient) => Ok(ResolvedImage::Gradient(gradient)),
            Image::Image(color) => Ok(ResolvedImage::Color(color)),
            Image::Url(image_url) => {
                // FIXME: images won’t always have in intrinsic width or
                // height when support for SVG is added, or a WebRender
                // `ImageKey`, for that matter.
                //
                // FIXME: It feels like this should take into account the pseudo
                // element and not just the node.
                let image_url = image_url.url().ok_or(ResolveImageError::InvalidUrl)?;
                let node = node.ok_or(ResolveImageError::MissingNode)?;
                let image = self.get_cached_image_for_url(
                    node,
                    image_url.clone().into(),
                    LayoutImageDestination::DisplayListBuilding,
                    InternalRequest::No,
                )?;
                let metadata = image.metadata();
                let size = Size2D::new(metadata.width, metadata.height).to_f32();
                Ok(ResolvedImage::Image {
                    image,
                    size,
                    url: image_url.clone().into(),
                })
            },
            Image::ImageSet(image_set) => {
                image_set
                    .items
                    .get(image_set.selected_index)
                    .ok_or(ResolveImageError::ImageMissingFromImageSet)
                    .and_then(|image| {
                        self.resolve_image(node, &image.image)
                            .map(|info| match info {
                                ResolvedImage::Image {
                                    image: cached_image,
                                    url,
                                    ..
                                } => {
                                    // From <https://drafts.csswg.org/css-images-4/#image-set-notation>:
                                    // > A <resolution> (optional). This is used to help the UA decide
                                    // > which <image-set-option> to choose. If the image reference is
                                    // > for a raster image, it also specifies the image’s natural
                                    // > resolution, overriding any other source of data that might
                                    // > supply a natural resolution.
                                    let image_metadata = cached_image.metadata();
                                    let size = if cached_image.as_raster_image().is_some() {
                                        let scale_factor = image.resolution.dppx();
                                        Size2D::new(
                                            image_metadata.width as f32 / scale_factor,
                                            image_metadata.height as f32 / scale_factor,
                                        )
                                    } else {
                                        Size2D::new(image_metadata.width, image_metadata.height)
                                            .to_f32()
                                    };

                                    ResolvedImage::Image {
                                        image: cached_image,
                                        size,
                                        url,
                                    }
                                },
                                _ => info,
                            })
                    })
            },
            Image::LightDark(..) => unreachable!("light-dark() should be disabled"),
        }
    }
}
