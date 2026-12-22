/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use app_units::Au;
use data_url::DataUrl;
use embedder_traits::ViewportDetails;
use euclid::{Scale, Size2D};
use layout_api::{IFrameSize, LayoutElement, LayoutImageDestination, LayoutNode, SVGElementData};
use malloc_size_of_derive::MallocSizeOf;
use net_traits::image_cache::{Image, ImageOrMetadataAvailable, VectorImage, VectorIntrinsicSize};
use net_traits::request::InternalRequest;
use pixels::ImageMetadata;
use script::layout_dom::ServoLayoutNode;
use servo_arc::Arc as ServoArc;
use servo_base::cross_process_instant::CrossProcessInstant;
use servo_base::id::{BrowsingContextId, PipelineId};
use servo_url::ServoUrl;
use style::Zero;
use style::attr::AttrValue;
use style::computed_values::object_fit::T as ObjectFit;
use style::context::TreeCountingCaches;
use style::dom::DummyElementContext;
use style::logical_geometry::{LogicalAxis, WritingMode};
use style::properties::{ComputedValues, StyleBuilder};
use style::rule_cache::RuleCacheConditions;
use style::rule_tree::RuleCascadeFlags;
use style::stylesheets::container_rule::ContainerSizeQuery;
use style::url::ComputedUrl;
use style::values::CSSFloat;
use style::values::computed::image::Image as ComputedImage;
use style::values::computed::{Content, Context, ToComputedValue};
use style::values::generics::counters::{GenericContentItem, GenericContentItems};
use url::Url;
use uuid::Uuid;
use web_atoms::local_name;
use webrender_api::ImageKey;

use crate::context::{LayoutContext, LayoutImageCacheResult};
use crate::dom::NodeExt;
use crate::fragment_tree::{
    BaseFragment, BaseFragmentInfo, CollapsedBlockMargins, Fragment, IFrameFragment, ImageFragment,
};
use crate::geom::{LogicalVec2, PhysicalPoint, PhysicalRect, PhysicalSize};
use crate::layout_box_base::{IndependentFormattingContextLayoutResult, LayoutBoxBase};
use crate::sizing::{
    ComputeInlineContentSizes, InlineContentSizesResult, LazySize, SizeConstraint,
};
use crate::style_ext::{AspectRatio, Clamp, ComputedValuesExt, LayoutStyle};
use crate::{ConstraintSpace, ContainingBlock, SharedStyle};

#[derive(Debug, MallocSizeOf)]
pub(crate) struct ReplacedContents {
    base_fragment_info: BaseFragmentInfo,
    pub kind: ReplacedContentKind,
    /// Whether or not this [`ReplacedContents`] is due to content replacement, i.e.
    /// `content: <image>` in style.
    pub is_content_replacement: bool,
    /// Whether or not this replaced element is selected by the document selection.
    #[conditional_malloc_size_of]
    pub selected: Arc<AtomicBool>,
    /// The style to use for selection overlays on top of this replaced content.
    pub selected_style: SharedStyle,
    /// The natural size of this replaced content.
    natural_size: NaturalSizes,
}

/// The natural dimensions of a replaced element, including a height, width, and
/// aspect ratio.
///
/// * Raster images always have an natural width and height, with 1 image pixel = 1px.
///   The natural ratio should be based on dividing those.
///   See <https://github.com/w3c/csswg-drafts/issues/4572> for the case where either is zero.
///   PNG specifically disallows this but I (SimonSapin) am not sure about other formats.
///
/// * Form controls have both natural width and height **but no natural ratio**.
///   See <https://github.com/w3c/csswg-drafts/issues/1044> and
///   <https://drafts.csswg.org/css-images/#natural-dimensions> “In general, […]”
///
/// * For SVG, see <https://svgwg.org/svg2-draft/coords.html#SizingSVGInCSS>
///   and again <https://github.com/w3c/csswg-drafts/issues/4572>.
///
/// * IFrames do not have natural width and height or natural ratio according
///   to <https://drafts.csswg.org/css-images/#intrinsic-dimensions>.
#[derive(Debug, MallocSizeOf)]
pub(crate) struct NaturalSizes {
    pub width: Option<Au>,
    pub height: Option<Au>,
    pub ratio: Option<CSSFloat>,
}

impl NaturalSizes {
    pub(crate) fn from_width_and_height(width: f32, height: f32) -> Self {
        // https://drafts.csswg.org/css-images/#natural-aspect-ratio:
        // "If an object has a degenerate natural aspect ratio (at least one part being
        // zero or infinity), it is treated as having no natural aspect ratio.""
        let ratio = if width.is_normal() && height.is_normal() {
            Some(width / height)
        } else {
            None
        };

        Self {
            width: Some(Au::from_f32_px(width)),
            height: Some(Au::from_f32_px(height)),
            ratio,
        }
    }

    pub(crate) fn from_vector_intrinsic_size(intrinsic: VectorIntrinsicSize, density: f64) -> Self {
        let scale_px = |value: f32| {
            let scaled = if density != 1.0 && density.is_normal() {
                (value as f64 / density) as f32
            } else {
                value
            };
            Au::from_f32_px(scaled.max(0.0))
        };

        Self {
            width: intrinsic.width.map(scale_px),
            height: intrinsic.height.map(scale_px),
            ratio: intrinsic
                .aspect_ratio
                .filter(|ratio| ratio.is_normal() && *ratio > 0.0),
        }
    }

    pub(crate) fn from_image_and_metadata(
        image: Option<&Image>,
        metadata: Option<ImageMetadata>,
        density: f64,
    ) -> Self {
        if let Some(Image::Vector(vector_image)) = image {
            return Self::from_vector_intrinsic_size(vector_image.intrinsic_size, density);
        }

        let width = metadata.map_or(0, |metadata| metadata.width) as f64;
        let height = metadata.map_or(0, |metadata| metadata.height) as f64;
        let (width, height) = if density != 1.0 && density.is_normal() {
            (width / density, height / density)
        } else {
            (width, height)
        };
        Self::from_width_and_height(width as f32, height as f32)
    }

    pub(crate) fn from_natural_size_in_dots(natural_size_in_dots: PhysicalSize<f64>) -> Self {
        // FIXME: should 'image-resolution' (when implemented) be used *instead* of
        // `script::dom::htmlimageelement::ImageRequest::current_pixel_density`?
        // https://drafts.csswg.org/css-images-4/#the-image-resolution
        let dppx = 1.0;
        let width = natural_size_in_dots.width as f32 / dppx;
        let height = natural_size_in_dots.height as f32 / dppx;
        Self::from_width_and_height(width, height)
    }

    pub(crate) fn empty() -> Self {
        Self {
            width: None,
            height: None,
            ratio: None,
        }
    }
}

#[derive(Debug, MallocSizeOf)]
pub(crate) struct CanvasInfo {
    pub source: Option<ImageKey>,
}

#[derive(Debug, MallocSizeOf)]
pub(crate) struct IFrameInfo {
    pub pipeline_id: PipelineId,
    pub browsing_context_id: BrowsingContextId,
}

#[derive(Debug, MallocSizeOf)]
pub(crate) struct ImageInfo {
    pub image: Option<Image>,
    pub showing_broken_image_icon: bool,
    pub url: Option<ServoUrl>,
    pub load_time: Option<CrossProcessInstant>,
}

#[derive(Debug, MallocSizeOf)]
pub(crate) struct VideoInfo {
    pub image_key: Option<ImageKey>,
    pub poster_or_src_url: Option<ServoUrl>,
}

#[derive(Clone, Copy, Debug, MallocSizeOf, PartialEq)]
pub(crate) struct SvgPreserveAspectRatio {
    pub none: bool,
    pub slice: bool,
    pub align_x: f32,
    pub align_y: f32,
}

impl Default for SvgPreserveAspectRatio {
    fn default() -> Self {
        Self {
            none: false,
            slice: false,
            align_x: 0.5,
            align_y: 0.5,
        }
    }
}

impl SvgPreserveAspectRatio {
    fn parse(value: Option<&AttrValue>) -> Self {
        let Some(value) = value else {
            return Self::default();
        };
        let mut tokens = value.split_ascii_whitespace().peekable();
        if tokens.peek().copied() == Some("defer") {
            tokens.next();
        }
        let Some(align_token) = tokens.next() else {
            return Self::default();
        };
        let (none, align_x, align_y) = match align_token {
            "none" => (true, 0.0, 0.0),
            "xMinYMin" => (false, 0.0, 0.0),
            "xMidYMin" => (false, 0.5, 0.0),
            "xMaxYMin" => (false, 1.0, 0.0),
            "xMinYMid" => (false, 0.0, 0.5),
            "xMidYMid" => (false, 0.5, 0.5),
            "xMaxYMid" => (false, 1.0, 0.5),
            "xMinYMax" => (false, 0.0, 1.0),
            "xMidYMax" => (false, 0.5, 1.0),
            "xMaxYMax" => (false, 1.0, 1.0),
            _ => return Self::default(),
        };
        let slice = match tokens.next() {
            Some("meet") if !none => false,
            Some("slice") if !none => true,
            Some(_) => return Self::default(),
            None => false,
        };
        if tokens.next().is_some() {
            return Self::default();
        }
        Self {
            none,
            slice,
            align_x,
            align_y,
        }
    }
}

fn scaled_vector_raster_size<U>(size: PhysicalSize<Au>, scale: f32) -> Option<Size2D<i32, U>> {
    if size.width <= Au::zero() || size.height <= Au::zero() || !scale.is_finite() || scale <= 0.0
    {
        return None;
    }
    Some(Size2D::new(
        (size.width.to_f32_px() * scale)
            .round()
            .clamp(1.0, i32::MAX as f32) as i32,
        (size.height.to_f32_px() * scale)
            .round()
            .clamp(1.0, i32::MAX as f32) as i32,
    ))
}

#[derive(Debug, MallocSizeOf)]
pub(crate) enum ReplacedContentKind {
    Image(ImageInfo),
    IFrame(IFrameInfo),
    Canvas(CanvasInfo),
    Video(VideoInfo),
    SVGElement {
        vector_image: Option<VectorImage>,
        has_viewbox: bool,
        preserve_aspect_ratio: SvgPreserveAspectRatio,
        svg_id: Uuid,
        needs_serialization: bool,
    },
    Audio,
}

impl ReplacedContents {
    pub fn for_element(node: ServoLayoutNode<'_>, context: &LayoutContext) -> Option<Self> {
        if let Some(ref data_attribute_string) = node.as_typeless_object_with_data_attribute() &&
            let Some(url) = try_to_parse_image_data_url(data_attribute_string)
        {
            return Self::from_image_url(node, context, &ComputedUrl::Valid(ServoArc::new(url)));
        }

        let (kind, natural_size) = {
            if let Some((image_info, natural_size)) = node.as_image() {
                if let Some(content_image) = Self::from_content_property(node, context) {
                    return Some(content_image);
                }
                (ReplacedContentKind::Image(image_info), natural_size)
            } else if let Some((canvas_info, natural_size_in_dots)) = node.as_canvas() {
                (
                    ReplacedContentKind::Canvas(canvas_info),
                    NaturalSizes::from_natural_size_in_dots(natural_size_in_dots),
                )
            } else if let Some(iframe_info) = node.as_iframe() {
                (
                    ReplacedContentKind::IFrame(iframe_info),
                    NaturalSizes::empty(),
                )
            } else if let Some((video_info, natural_size_in_dots)) = node.as_video() {
                (
                    ReplacedContentKind::Video(video_info),
                    natural_size_in_dots
                        .map_or_else(NaturalSizes::empty, NaturalSizes::from_natural_size_in_dots),
                )
            } else if let Some(svg_data) = node.as_svg() {
                Self::svg_kind_size(svg_data, context, node)
            } else if node
                .as_html_element()
                .is_some_and(|element| element.local_name() == &local_name!("audio"))
            {
                let natural_size = NaturalSizes {
                    width: None,
                    // 40px is the height of the controls.
                    // See /components/script/resources/media-controls.css
                    height: Some(Au::from_px(40)),
                    ratio: None,
                };
                (ReplacedContentKind::Audio, natural_size)
            } else {
                return Self::from_content_property(node, context);
            }
        };

        if let ReplacedContentKind::Image(ImageInfo {
            image: Some(Image::Raster(ref image)),
            ..
        }) = kind
        {
            context
                .image_resolver
                .handle_animated_image(node.opaque(), image.clone());
        }

        Some(Self {
            base_fragment_info: node.into(),
            kind,
            is_content_replacement: false,
            selected: Arc::new(AtomicBool::new(node.replaced_is_selected())),
            selected_style: SharedStyle::new(node.selected_style(&context.style_context)),
            natural_size,
        })
    }

    fn svg_kind_size(
        svg_data: SVGElementData,
        context: &LayoutContext,
        node: ServoLayoutNode<'_>,
    ) -> (ReplacedContentKind, NaturalSizes) {
        let rule_cache_conditions = &mut RuleCacheConditions::default();
        let mut tree_counting_caches = TreeCountingCaches::default();

        let parent_style = node.style(&context.style_context);
        let style_builder = StyleBuilder::new(
            context.style_context.stylist.device(),
            Some(context.style_context.stylist),
            Some(&parent_style),
            None,
            None,
            false,
        );

        // TODO: use the correct element context in order to properly resolve
        // `sibling-index()`, like Blink. Or maybe do it like Gecko, and only
        // accept literals, see https://github.com/w3c/csswg-drafts/issues/14117
        let element_context = &DummyElementContext;

        let to_computed_context = Context::new(
            style_builder,
            context.style_context.quirks_mode(),
            rule_cache_conditions,
            ContainerSizeQuery::none(),
            RuleCascadeFlags::empty(),
            element_context,
            &mut tree_counting_caches,
        );

        let attr_to_computed = |attr_val: &AttrValue| {
            if let AttrValue::LengthPercentage(_, length_percentage) = attr_val {
                let length = length_percentage
                    .to_computed_value(&to_computed_context)?
                    .to_length()?;
                (length.px().is_finite() && length.px() >= 0.0).then_some(length)
            } else {
                None
            }
        };
        let width = svg_data.width.and_then(attr_to_computed);
        let height = svg_data.height.and_then(attr_to_computed);
        let viewbox_ratio = svg_data.ratio_from_view_box();

        let ratio = match (width, height) {
            (Some(width), Some(height)) if width.px() > 0.0 && height.px() > 0.0 => {
                let ratio = width.px() / height.px();
                (ratio.is_finite() && ratio > 0.0)
                    .then_some(ratio)
                    .or(viewbox_ratio)
            },
            _ => viewbox_ratio,
        };

        let natural_size = NaturalSizes {
            width: width.map(|w| Au::from_f32_px(w.px())),
            height: height.map(|h| Au::from_f32_px(h.px())),
            ratio,
        };

        if svg_data.needs_serialization {
            // The SVGSVGElement is not yet serialized (or its DOM subtree changed),
            // so we add it to a list and hand it over to script to perform serialization
            // while keeping any previous URL available for flicker-free display.
            context
                .image_resolver
                .queue_svg_element_for_serialization(node);
        }
        let svg_source = svg_data.source.and_then(|svg_source_result| svg_source_result.ok());

        let cached_image = svg_source.and_then(|svg_source| {
            context
                .image_resolver
                .get_cached_image_for_url(
                    node.opaque(),
                    svg_source,
                    LayoutImageDestination::BoxTreeConstruction,
                    InternalRequest::Yes,
                )
                .ok()
        });

        let vector_image = cached_image.map(|image| match image {
            Image::Vector(mut vector_image) => {
                vector_image.svg_id = Some(svg_data.svg_id);
                vector_image
            },
            _ => unreachable!("SVG element can't contain a raster image."),
        });

        (
            ReplacedContentKind::SVGElement {
                vector_image,
                has_viewbox: viewbox_ratio.is_some(),
                preserve_aspect_ratio: SvgPreserveAspectRatio::parse(
                    svg_data.preserve_aspect_ratio,
                ),
                svg_id: svg_data.svg_id,
                needs_serialization: svg_data.needs_serialization,
            },
            natural_size,
        )
    }

    fn from_content_property(node: ServoLayoutNode<'_>, context: &LayoutContext) -> Option<Self> {
        // If the `content` property is a single image URL, non-replaced boxes
        // and images get replaced with the given image.
        if let Content::Items(GenericContentItems { items, .. }) =
            node.style(&context.style_context).get_content() &&
            let [GenericContentItem::Image(image)] = items.as_slice()
        {
            // Invalid images are treated as zero-sized.
            let mut replaced_contents = Self::from_image(node, context, image)
                .unwrap_or_else(|| Self::zero_sized_invalid_image(node, context));

            replaced_contents.is_content_replacement = true;
            node.clear_fragments_and_dirty_fragment_caches_of_descendants();
            return Some(replaced_contents);
        }
        None
    }

    pub fn from_image_url(
        node: ServoLayoutNode<'_>,
        context: &LayoutContext,
        image_url: &ComputedUrl,
    ) -> Option<Self> {
        let ComputedUrl::Valid(image_url) = image_url else {
            return None;
        };
        let (image, natural_size) = match context.image_resolver.get_or_request_image_or_meta(
            node.opaque(),
            image_url.clone().into(),
            LayoutImageDestination::BoxTreeConstruction,
            InternalRequest::No,
        ) {
            LayoutImageCacheResult::DataAvailable(img_or_meta) => match img_or_meta {
                ImageOrMetadataAvailable::ImageAvailable { image, .. } => {
                    if let Image::Raster(image) = &image {
                        context
                            .image_resolver
                            .handle_animated_image(node.opaque(), image.clone());
                    }
                    let metadata = image.metadata();
                    let natural_size =
                        NaturalSizes::from_image_and_metadata(Some(&image), Some(metadata), 1.0);
                    (Some(image), natural_size)
                },
                ImageOrMetadataAvailable::MetadataAvailable(metadata, _id) => (
                    None,
                    NaturalSizes::from_image_and_metadata(None, Some(metadata), 1.0),
                ),
            },
            LayoutImageCacheResult::Pending | LayoutImageCacheResult::LoadError => return None,
        };
        Some(Self {
            base_fragment_info: node.into(),
            kind: ReplacedContentKind::Image(ImageInfo {
                load_time: image.as_ref().and_then(|image| image.load_time()),
                image,
                showing_broken_image_icon: false,
                url: Some(image_url.clone().into()),
            }),
            is_content_replacement: false,
            selected: Arc::new(AtomicBool::new(node.replaced_is_selected())),
            selected_style: SharedStyle::new(node.selected_style(&context.style_context)),
            natural_size,
        })
    }

    pub fn from_image(
        element: ServoLayoutNode<'_>,
        context: &LayoutContext,
        image: &ComputedImage,
    ) -> Option<Self> {
        match image {
            ComputedImage::Url(image_url) => Self::from_image_url(element, context, image_url),
            _ => None, // TODO
        }
    }

    pub(crate) fn zero_sized_invalid_image(
        node: ServoLayoutNode<'_>,
        context: &LayoutContext,
    ) -> Self {
        Self {
            base_fragment_info: node.into(),
            kind: ReplacedContentKind::Image(ImageInfo {
                image: None,
                showing_broken_image_icon: false,
                url: None,
                load_time: None,
            }),
            is_content_replacement: false,
            selected: Default::default(),
            selected_style: SharedStyle::new(node.selected_style(&context.style_context)),
            natural_size: NaturalSizes::from_width_and_height(0., 0.),
        }
    }

    #[inline]
    fn is_broken_image(&self) -> bool {
        matches!(&self.kind, ReplacedContentKind::Image(image_info) if image_info.showing_broken_image_icon)
    }

    #[inline]
    pub(crate) fn is_svg_vector_replaced(&self) -> bool {
        matches!(
            &self.kind,
            ReplacedContentKind::SVGElement { .. } |
                ReplacedContentKind::Image(ImageInfo {
                    image: Some(Image::Vector(_)),
                    ..
                })
        )
    }

    #[inline]
    fn content_size(
        &self,
        axis: LogicalAxis,
        preferred_aspect_ratio: Option<AspectRatio>,
        get_size_in_opposite_axis: &dyn Fn() -> SizeConstraint,
        get_fallback_size: &dyn Fn() -> Au,
    ) -> Au {
        let Some(ratio) = preferred_aspect_ratio else {
            return get_fallback_size();
        };
        let transfer = |size| ratio.compute_dependent_size(axis, size);
        match get_size_in_opposite_axis() {
            SizeConstraint::Definite(size) => transfer(size),
            SizeConstraint::MinMax(min_size, max_size) => get_fallback_size()
                .clamp_between_extremums(transfer(min_size), max_size.map(transfer)),
        }
    }

    fn calculate_fragment_rect(
        &self,
        style: &ServoArc<ComputedValues>,
        size: PhysicalSize<Au>,
    ) -> (PhysicalSize<Au>, PhysicalRect<Au>) {
        if let ReplacedContentKind::Image(ImageInfo {
            image: Some(Image::Raster(image)),
            showing_broken_image_icon: true,
            ..
        }) = &self.kind
        {
            let size = Size2D::new(
                Au::from_f32_px(image.metadata.width as f32),
                Au::from_f32_px(image.metadata.height as f32),
            )
            .min(size);
            return (PhysicalSize::zero(), size.into());
        }

        let natural_size = PhysicalSize::new(
            self.natural_size.width.unwrap_or(size.width),
            self.natural_size.height.unwrap_or(size.height),
        );

        let mut svg_preserve_aspect_alignment = None;
        let object_fit_size = self.natural_size.ratio.map_or(size, |width_over_height| {
            let preserve_aspect_ratio_with_comparison =
                |size: PhysicalSize<Au>, comparison: fn(&Au, &Au) -> bool| {
                    let candidate_width = size.height.scale_by(width_over_height);
                    if comparison(&candidate_width, &size.width) {
                        return PhysicalSize::new(candidate_width, size.height);
                    }

                    let candidate_height = size.width.scale_by(1. / width_over_height);
                    debug_assert!(comparison(&candidate_height, &size.height));
                    PhysicalSize::new(size.width, candidate_height)
                };

            match (style.get_object_fit(), &self.kind) {
                (
                    ObjectFit::Fill,
                    ReplacedContentKind::SVGElement {
                        has_viewbox: true,
                        preserve_aspect_ratio,
                        ..
                    },
                ) => {
                    if preserve_aspect_ratio.none {
                        size
                    } else {
                        svg_preserve_aspect_alignment =
                            Some((preserve_aspect_ratio.align_x, preserve_aspect_ratio.align_y));
                        let comparison = if preserve_aspect_ratio.slice {
                            PartialOrd::ge
                        } else {
                            PartialOrd::le
                        };
                        preserve_aspect_ratio_with_comparison(size, comparison)
                    }
                },
                (ObjectFit::Fill, _) => size,
                (ObjectFit::Contain, _) => {
                    preserve_aspect_ratio_with_comparison(size, PartialOrd::le)
                },
                (ObjectFit::Cover, _) => {
                    preserve_aspect_ratio_with_comparison(size, PartialOrd::ge)
                },
                (ObjectFit::None, _) => natural_size,
                (ObjectFit::ScaleDown, _) => {
                    preserve_aspect_ratio_with_comparison(size.min(natural_size), PartialOrd::le)
                },
            }
        });

        let (horizontal_position, vertical_position) =
            if let Some((align_x, align_y)) = svg_preserve_aspect_alignment {
                (
                    (size.width - object_fit_size.width).scale_by(align_x),
                    (size.height - object_fit_size.height).scale_by(align_y),
                )
            } else {
                let object_position = style.get_object_position();
                (
                    object_position
                        .horizontal
                        .to_used_value(size.width - object_fit_size.width),
                    object_position
                        .vertical
                        .to_used_value(size.height - object_fit_size.height),
                )
            };

        let object_position = PhysicalPoint::new(horizontal_position, vertical_position);
        (
            object_fit_size,
            PhysicalRect::new(object_position, object_fit_size),
        )
    }

    pub fn make_fragments(
        &self,
        layout_context: &LayoutContext,
        style: &ServoArc<ComputedValues>,
        size: PhysicalSize<Au>,
    ) -> Vec<Fragment> {
        let (object_fit_size, rect) = self.calculate_fragment_rect(style, size);
        let clip = PhysicalRect::new(PhysicalPoint::origin(), size);

        let base = BaseFragment::new(self.base_fragment_info, rect);
        match &self.kind {
            ReplacedContentKind::Image(image_info) => image_info
                .image
                .as_ref()
                .and_then(|image| {
                    let scale = layout_context.style_context.device_pixel_ratio();
                    let size = if matches!(image, Image::Vector(_)) {
                        scaled_vector_raster_size(object_fit_size, scale.0)?
                    } else {
                        Size2D::new(
                            object_fit_size.width.scale_by(scale.0).to_px(),
                            object_fit_size.height.scale_by(scale.0).to_px(),
                        )
                    };
                    layout_context.image_resolver.image_key_from_cached_image(
                        image,
                        size,
                        self.base_fragment_info.tag.map(|tag| tag.node),
                    )
                })
                .map(|image_key| {
                    Fragment::Image(Arc::new(ImageFragment {
                        base,
                        style: style.clone().into(),
                        selected_style: self.selected_style.clone(),
                        clip,
                        image_key: Some(image_key),
                        showing_broken_image_icon: image_info.showing_broken_image_icon,
                        url: image_info.url.clone(),
                        load_time: image_info.load_time,
                        natural_width: self.natural_size.width,
                        natural_height: self.natural_size.height,
                        selected: self.selected.clone(),
                    }))
                })
                .into_iter()
                .collect(),
            ReplacedContentKind::Video(video_info) => {
                vec![Fragment::Image(Arc::new(ImageFragment {
                    base,
                    style: style.clone().into(),
                    selected_style: self.selected_style.clone(),
                    clip,
                    image_key: video_info.image_key,
                    showing_broken_image_icon: false,
                    url: video_info.poster_or_src_url.clone(),
                    load_time: None,
                    natural_width: self.natural_size.width,
                    natural_height: self.natural_size.height,
                    selected: self.selected.clone(),
                }))]
            },
            ReplacedContentKind::IFrame(iframe) => {
                let size = Size2D::new(rect.size.width.to_f32_px(), rect.size.height.to_f32_px());
                let hidpi_scale_factor = layout_context.style_context.device_pixel_ratio();

                layout_context.iframe_sizes.lock().insert(
                    iframe.browsing_context_id,
                    IFrameSize {
                        browsing_context_id: iframe.browsing_context_id,
                        pipeline_id: iframe.pipeline_id,
                        viewport_details: ViewportDetails {
                            size,
                            hidpi_scale_factor: Scale::new(hidpi_scale_factor.0),
                            device_size: layout_context.device_size.cast_unit(),
                        },
                    },
                );
                vec![Fragment::IFrame(Arc::new(IFrameFragment {
                    base,
                    style: style.clone().into(),
                    pipeline_id: iframe.pipeline_id,
                }))]
            },
            ReplacedContentKind::Canvas(canvas_info) => {
                if self.natural_size.width == Some(Au::zero()) ||
                    self.natural_size.height == Some(Au::zero())
                {
                    return vec![];
                }

                let Some(image_key) = canvas_info.source else {
                    return vec![];
                };

                vec![Fragment::Image(Arc::new(ImageFragment {
                    base,
                    style: style.clone().into(),
                    selected_style: self.selected_style.clone(),
                    clip,
                    image_key: Some(image_key),
                    showing_broken_image_icon: false,
                    url: None,
                    load_time: None,
                    natural_width: self.natural_size.width,
                    natural_height: self.natural_size.height,
                    selected: self.selected.clone(),
                }))]
            },
            ReplacedContentKind::SVGElement {
                vector_image,
                has_viewbox,
                preserve_aspect_ratio: _,
                svg_id,
                needs_serialization,
            } => {
                // Without a `viewBox`, an `<svg>` with explicit non-percentage length
                // attributes renders unscaled at those natural dimensions while keeping CSS
                // `300x150` fallback box sizes when natural dimensions are absent.
                if !has_viewbox &&
                    (self.natural_size.width.is_some() || self.natural_size.height.is_some())
                {
                    let mut rect = base.rect();
                    rect.size = PhysicalSize::new(
                        self.natural_size.width.unwrap_or(rect.size.width),
                        self.natural_size.height.unwrap_or(rect.size.height),
                    );
                    base.set_rect(rect);
                }

                let scale = layout_context.style_context.device_pixel_ratio();
                let content_size = base.rect().size;
                let Some(raster_size) = scaled_vector_raster_size(content_size, scale.0) else {
                    return vec![];
                };

                let tag = self.base_fragment_info.tag.unwrap();
                let prev_rasterized = layout_context
                    .image_resolver
                    .get_last_rasterized_svg_image(&svg_id, raster_size);
                let rasterized = if *needs_serialization && prev_rasterized.is_some() {
                    prev_rasterized
                } else if let Some(vector_image) = vector_image {
                    layout_context
                        .image_resolver
                        .rasterize_vector_image(
                            vector_image.id,
                            raster_size,
                            tag.node,
                            vector_image.svg_id,
                        )
                        .or(prev_rasterized)
                } else {
                    prev_rasterized
                };

                rasterized
                    .and_then(|image| image.id)
                    .map(|image_key| {
                        Fragment::Image(Arc::new(ImageFragment {
                            base,
                            style: style.clone().into(),
                            selected_style: self.selected_style.clone(),
                            clip,
                            image_key: Some(image_key),
                            showing_broken_image_icon: false,
                            url: None,
                            load_time: None,
                            natural_width: self.natural_size.width,
                            natural_height: self.natural_size.height,
                            selected: self.selected.clone(),
                        }))
                    })
                    .into_iter()
                    .collect()
            },
            ReplacedContentKind::Audio => vec![],
        }
    }

    pub(crate) fn preferred_aspect_ratio(
        &self,
        style: &ComputedValues,
        padding_border_sums: &LogicalVec2<Au>,
    ) -> Option<AspectRatio> {
        if matches!(self.kind, ReplacedContentKind::Audio) {
            // This isn't specified, but other browsers don't support `aspect-ratio` on `<audio>`.
            // See <https://phabricator.services.mozilla.com/D118245>
            return None;
        }
        if self.is_broken_image() {
            // This isn't specified, but when an image is broken, we should prefer to the aspect
            // ratio from the style, rather than the aspect ratio from the broken image icon.
            // Note that the broken image icon *does* affect the content size of the image
            // though as we want the image to be as big as the icon if the size was not specified
            // in the style.
            style.preferred_aspect_ratio(None, padding_border_sums)
        } else {
            style.preferred_aspect_ratio(self.natural_size.ratio, padding_border_sums)
        }
    }

    /// The inline size that would result from combining the natural size
    /// and the default object size, but disregarding the specified size.
    /// <https://drafts.csswg.org/css-images-3/#natural-dimensions>
    /// <https://drafts.csswg.org/css-images-3/#default-object-size>
    /// <https://drafts.csswg.org/css-images-3/#specified-size>
    pub(crate) fn fallback_inline_size(&self, writing_mode: WritingMode) -> Au {
        if writing_mode.is_horizontal() {
            self.natural_size.width.unwrap_or_else(|| Au::from_px(300))
        } else {
            self.natural_size.height.unwrap_or_else(|| Au::from_px(150))
        }
    }

    /// The block size that would result from combining the natural size
    /// and the default object size, but disregarding the specified size.
    /// <https://drafts.csswg.org/css-images-3/#natural-dimensions>
    /// <https://drafts.csswg.org/css-images-3/#default-object-size>
    /// <https://drafts.csswg.org/css-images-3/#specified-size>
    pub(crate) fn fallback_block_size(&self, writing_mode: WritingMode) -> Au {
        if writing_mode.is_horizontal() {
            self.natural_size.height.unwrap_or_else(|| Au::from_px(150))
        } else {
            self.natural_size.width.unwrap_or_else(|| Au::from_px(300))
        }
    }

    pub(crate) fn logical_natural_sizes(
        &self,
        writing_mode: WritingMode,
    ) -> LogicalVec2<Option<Au>> {
        if writing_mode.is_horizontal() {
            LogicalVec2 {
                inline: self.natural_size.width,
                block: self.natural_size.height,
            }
        } else {
            LogicalVec2 {
                inline: self.natural_size.height,
                block: self.natural_size.width,
            }
        }
    }

    #[inline]
    pub(crate) fn layout_style<'a>(&self, base: &'a LayoutBoxBase) -> LayoutStyle<'a> {
        LayoutStyle::Default(&base.style)
    }

    pub(crate) fn layout(
        &self,
        layout_context: &LayoutContext,
        containing_block_for_children: &ContainingBlock,
        preferred_aspect_ratio: Option<AspectRatio>,
        base: &LayoutBoxBase,
        lazy_block_size: &LazySize,
    ) -> IndependentFormattingContextLayoutResult {
        let writing_mode = base.style.writing_mode;
        let inline_size = containing_block_for_children.size.inline;
        let contains_inline = base.style.contains_inline_size(base.base_fragment_info.flags);
        let contains_block = base.style.contains_block_size(base.base_fragment_info.flags);
        let mut logical_natural = self.logical_natural_sizes(writing_mode);
        if contains_inline {
            logical_natural.inline = None;
        }
        let content_block_size = if contains_block {
            let remembered = if base.style.has_contain_intrinsic_block_auto() {
                base.base_fragment_info
                    .tag
                    .and_then(|tag| layout_context.remembered_intrinsic_size(tag.node))
                    .map(|(_, block)| block)
            } else {
                None
            };
            remembered
                .or_else(|| base.style.contain_intrinsic_block_size())
                .unwrap_or_default()
        } else {
            match (logical_natural.inline, logical_natural.block) {
                (Some(nat_inline), Some(nat_block))
                    if self.is_svg_vector_replaced() &&
                        nat_inline.is_zero() &&
                        nat_block > Au::zero() &&
                        base.style.box_size(writing_mode).inline.is_initial() &&
                        inline_size.is_zero() =>
                {
                    nat_block
                },
                _ => self.content_size(
                    LogicalAxis::Block,
                    preferred_aspect_ratio,
                    &|| SizeConstraint::Definite(inline_size),
                    &|| self.fallback_block_size(writing_mode),
                ),
            }
        };
        let size = LogicalVec2 {
            inline: inline_size,
            block: lazy_block_size.resolve(|| content_block_size),
        }
        .to_physical_size(writing_mode);
        IndependentFormattingContextLayoutResult {
            baselines: Default::default(),
            collapsible_margins_in_children: CollapsedBlockMargins::zero(),
            content_block_size,
            content_inline_size_for_table: None,
            // The result doesn't depend on `containing_block_for_children.size.block`,
            // but it depends on `lazy_block_size`, which is probably tied to that.
            depends_on_block_constraints: true,
            fragments: self.make_fragments(layout_context, &base.style, size),
            specific_layout_info: None,
        }
    }

    /// Set whether or not this [`ReplacedContents`] is selected. Returns `true` if anything
    /// changed.
    pub(crate) fn set_selection(&self, selected: bool) -> bool {
        // Only build a display list if the value changed and if this isn't an `<iframe>`
        // or `<audio>` element as they do not paint a selection tint.
        self.selected.swap(selected, Ordering::Relaxed) != selected &&
            !matches!(
                self.kind,
                ReplacedContentKind::Audio | ReplacedContentKind::IFrame(..)
            )
    }
}

impl ComputeInlineContentSizes for ReplacedContents {
    fn compute_inline_content_sizes(
        &self,
        _: &LayoutContext,
        constraint_space: &ConstraintSpace,
    ) -> InlineContentSizesResult {
        let writing_mode = constraint_space.style.writing_mode;
        let logical_natural = self.logical_natural_sizes(writing_mode);
        if let (Some(nat_inline), Some(nat_block)) = (logical_natural.inline, logical_natural.block) &&
            self.is_svg_vector_replaced() &&
            nat_inline.is_zero() &&
            nat_block > Au::zero() &&
            constraint_space
                .style
                .box_size(writing_mode)
                .block
                .is_initial() &&
            matches!(constraint_space.block_size, SizeConstraint::Definite(b) if b == nat_block)
        {
            return InlineContentSizesResult {
                sizes: Au::zero().into(),
                depends_on_block_constraints: false,
            };
        }
        let inline_content_size = self.content_size(
            LogicalAxis::Inline,
            constraint_space.preferred_aspect_ratio,
            &|| constraint_space.block_size,
            &|| self.fallback_inline_size(writing_mode),
        );
        InlineContentSizesResult {
            sizes: inline_content_size.into(),
            depends_on_block_constraints: constraint_space.preferred_aspect_ratio.is_some(),
        }
    }
}

fn try_to_parse_image_data_url(string: &str) -> Option<Url> {
    if !string.starts_with("data:") {
        return None;
    }
    let data_url = DataUrl::process(string).ok()?;
    let mime_type = data_url.mime_type();
    if mime_type.type_ != "image" {
        return None;
    }

    // TODO: Find a better way to test for supported image formats. Currently this type of check is
    // repeated several places in Servo, but should be centralized somehow.
    if !matches!(
        mime_type.subtype.as_str(),
        "png" | "jpeg" | "gif" | "webp" | "bmp" | "ico"
    ) {
        return None;
    }

    Url::parse(string).ok()
}
