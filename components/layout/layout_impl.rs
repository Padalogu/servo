/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![expect(unsafe_code)]

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::fmt::Debug;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::{Arc, LazyLock};

use accesskit::{ActionRequest, Node};
use app_units::Au;
use bitflags::bitflags;
use embedder_traits::{
    EmbedderMsg, ScriptToEmbedderChan, Theme, UntrustedNodeAddress, ViewportDetails,
};
use encoding_rs::ISO_8859_8;
use euclid::default::Size2D as UntypedSize2D;
use euclid::{Point2D, Rect, Scale, SideOffsets2D, Size2D};
use fonts::{FontContext, FontContextWebFontMethods};
use fonts_traits::{StylesheetWebFontLoadFinishedCallback, WebFontSetDifference};
use icu_locale_core::subtags::Language;
use layout_api::{
    AccessibilityActionRequest, AccessibilityDamage, AxesOverflow, BoxAreaType, CSSPixelRectVec,
    ContainerTimingRecord, DangerousStyleNode, FragmentType, HitTestFlags, HitTestResult,
    IFrameSizes, Layout, LayoutConfig, LayoutDamage, LayoutElement, LayoutFactory, LayoutNode,
    NodeRenderingType, OffsetParentResponse, PhysicalSides, QueryMsg, ReflowGoal, ReflowPhasesRun,
    ReflowRequest, ReflowRequestAccessibility, ReflowRequestRestyle, ReflowResult,
    ReflowStatistics, ScrollContainerQueryFlags, ScrollContainerResponse, SegmentGranularity,
    TrustedNodeAddress, combine_id_with_fragment_type, with_layout_state,
};
use log::{debug, warn};
use malloc_size_of::{MallocConditionalSizeOf, MallocSizeOf, MallocSizeOfOps};
use net_traits::image_cache::ImageCache;
use paint_api::CrossProcessPaintApi;
use paint_api::display_list::{
    AxesScrollSensitivity, PaintDisplayListInfo, ScrollType, SnapScrollIntent,
};
use parking_lot::{Mutex, RwLock};
use profile_traits::mem::{Report, ReportKind};
use profile_traits::time::{
    self as profile_time, TimerMetadata, TimerMetadataFrameType, TimerMetadataReflowType,
};
use profile_traits::{path, time_profile};
use rustc_hash::{FxHashMap, FxHashSet};
use script::layout_dom::{
    ServoDangerousStyleDocument, ServoDangerousStyleElement, ServoLayoutElement, ServoLayoutNode,
};
use script_traits::{DrawAPaintImageResult, PaintWorkletError, Painter, ScriptThreadMessage};
use servo_arc::Arc as ServoArc;
use servo_base::Epoch;
use servo_base::id::{PipelineId, WebViewId};
use servo_base::text::{Utf32CodeUnits, Utf32CodeUnitsOrNodeOffset};
use servo_config::opts::{self, DiagnosticsLogging, DiagnosticsLoggingOption};
use servo_config::pref;
use servo_url::ServoUrl;
use style::animation::DocumentAnimationSet;
use style::context::{
    QuirksMode, RegisteredSpeculativePainter, RegisteredSpeculativePainters, SharedStyleContext,
    StyleContext, ThreadLocalStyleContext,
};
use style::device::Device;
use style::device::servo::{FontMetricsProvider, MediaData};
use style::dom::{OpaqueNode, ShowSubtreeDataAndPrimaryValues, TDocument, TElement, TNode};
use style::font_metrics::FontMetrics;
use style::global_style_data::GLOBAL_STYLE_DATA;
use style::invalidation::element::element_wrapper::Snapshots;
use style::invalidation::element::invalidator::{InvalidationResult, SiblingTraversalMap};
use style::invalidation::element::relative_selector::RelativeSelectorInvalidator;
use style::invalidation::element::restyle_hints::RestyleHint;
use style::invalidation::stylesheets::StylesheetInvalidationSet;
use style::media_queries::{MediaList, MediaType};
use style::properties::style_structs::Font;
use style::properties::{ComputedValues, LonghandId, NonCustomPropertyId, PropertyId, ShorthandId};
use style::queries::values::PrefersColorScheme;
use style::selector_parser::{PseudoElement, SnapshotMap};
use style::servo::media_features::PointerCapabilities;
use style::shared_lock::{SharedRwLock, StylesheetGuards};
use style::stylesheets::scope_rule::ImplicitScopeRoot;
use style::stylesheets::{DocumentStyleSheet, Origin, Stylesheet};
use style::stylist::{RuleInclusion, Stylist};
use style::traversal::{DomTraversal, UndisplayedStyleCache, resolve_style};
use style::traversal_flags::TraversalFlags;
use style::values::computed::font::GenericFontFamily;
use style::values::computed::{CSSPixelLength, FontSize, Length, NonNegativeLength};
use style::values::specified::font::{KeywordInfo, QueryFontMetricsFlags};
use style::{Zero, driver};
use style_traits::{CSSPixel, SpeculativePainter};
use stylo_atoms::Atom;
use url::Url;
use webrender_api::ExternalScrollId;
use webrender_api::units::{DevicePixel, LayoutPixel, LayoutVector2D};

use crate::accessibility::{AccessibilityContext, AccessibilityDamageMap, AccessibilityTree};
use crate::context::{CachedImageOrError, ImageResolver, LayoutContext};
use crate::display_list::{DisplayListBuilder, HitTest, PaintTimingHandler, StackingContextTree};
use crate::dom::NodeExt;
use crate::fragment_tree::{BoxFragment, Fragment};
use crate::query::{
    BoxAreaInclusion, find_character_offset_in_fragment_descendants, get_the_text_steps,
    process_box_area_request, process_box_areas_request, process_client_rect_request,
    process_containing_block_descendant_query, process_containing_block_query,
    process_current_css_zoom_query, process_effective_overflow_query,
    process_node_scroll_area_request, process_node_to_root_transform_query,
    process_offset_parent_query, process_padding_request,
    process_resolved_font_style_query, process_resolved_style_request,
    process_scroll_container_query,
};
use crate::selection::PositionInInlineFormattingContext;
use crate::style_ext::ComputedValuesExt;
use crate::traversal::{RecalcStyle, compute_damage_and_rebuild_box_tree};
use crate::{BoxTree, FragmentTree};

const MAX_CONTAINER_QUERY_PASSES: usize = 4;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ContainerQueryGeometry {
    size: UntypedSize2D<Option<Au>>,
}

// This mutex is necessary due to syncronisation issues between two different types of thread-local storage
// which manifest themselves when the layout thread tries to layout iframes in parallel with the main page
//
// See: https://github.com/servo/servo/pull/29792
// And: https://gist.github.com/mukilan/ed57eb61b83237a05fbf6360ec5e33b0
static STYLE_THREAD_POOL: Mutex<&LazyLock<style::global_style_data::StyleThreadPool>> =
    Mutex::new(&style::global_style_data::STYLE_THREAD_POOL);

/// A CSS file to style the user agent stylesheet.
static USER_AGENT_CSS: &[u8] = include_bytes!("./stylesheets/user-agent.css");

/// A CSS file to style the user agent stylesheet in HTML documents.
static HTML_MODE_CSS: &[u8] = include_bytes!("./stylesheets/html-mode.css");

/// A CSS file to style the Servo browser.
static SERVO_CSS: &[u8] = include_bytes!("./stylesheets/servo.css");

/// A CSS file to style the presentational hints.
static PRESENTATIONAL_HINTS_CSS: &[u8] = include_bytes!("./stylesheets/presentational-hints.css");

/// A CSS file to style the quirks mode.
static QUIRKS_MODE_CSS: &[u8] = include_bytes!("./stylesheets/quirks-mode.css");

/// A CSS file to style documents that use the ISO-8859-8 encoding.
static ISO_8859_8_CSS: &[u8] = include_bytes!("./stylesheets/iso-8859-8.css");

/// A CSS file to style MathML Core elements when `mathml_core_enabled` is active.
static MATHML_CSS: &[u8] = include_bytes!("./stylesheets/mathml.css");

/// Information needed by layout.
pub struct LayoutThread {
    /// The ID of the pipeline that we belong to.
    id: PipelineId,

    /// The webview that contains the pipeline we belong to.
    webview_id: WebViewId,

    /// The URL of the pipeline that we belong to.
    url: ServoUrl,

    /// Performs CSS selector matching and style resolution.
    stylist: Stylist,

    /// Is the current reflow of an iframe, as opposed to a root window?
    is_iframe: bool,

    /// The channel on which messages can be sent to the time profiler.
    time_profiler_chan: profile_time::ProfilerChan,

    /// The channel to send messages to the Embedder.
    embedder_chan: ScriptToEmbedderChan,

    /// Reference to the script thread image cache.
    image_cache: Arc<dyn ImageCache>,

    /// A FontContext to be used during layout.
    font_context: Arc<FontContext>,

    /// Whether or not user agent stylesheets have been added to the Stylist or not.
    have_added_user_agent_stylesheets: bool,

    // A vector of parsed `DocumentStyleSheet`s representing the corresponding `UserStyleSheet`s
    // associated with the `WebView` to which this `Layout` belongs. The `DocumentStylesheet`s might
    // be shared with `Layout`s in the same `ScriptThread`.
    user_stylesheets: Rc<Vec<DocumentStyleSheet>>,

    /// Whether or not this [`LayoutImpl`]'s [`Device`] has changed since the last restyle.
    /// If it has, a restyle is pending.
    device_has_changed: bool,

    /// Is this the first reflow in this LayoutThread?
    have_ever_generated_display_list: Cell<bool>,

    /// Whether the last display list we sent was effectively empty.
    last_display_list_was_empty: Cell<bool>,

    /// Whether a new display list is necessary due to changes to layout or stacking
    /// contexts. This is set to true every time layout changes, even when a display list
    /// isn't requested for this layout, such as for layout queries. The next time a
    /// layout requests a display list, it is produced unconditionally, even when the
    /// layout trees remain the same.
    need_new_display_list: Cell<bool>,

    /// Whether or not cumulative containing blocks offsets have been set into the
    /// [`FragmentTree`]. This typically happens during [`StackingContextTree`]
    /// construction, but if a layout query needs these value beforehand, they are
    /// eagerly calculated.
    need_containing_block_calculation: Cell<bool>,

    /// Whether or not the existing stacking context tree is dirty and needs to be
    /// rebuilt. This happens after a relayout or overflow update. The reason that we
    /// don't simply clear the stacking context tree when it becomes dirty is that we need
    /// to preserve scroll offsets from the old tree to the new one.
    need_new_stacking_context_tree: Cell<bool>,

    /// Whether a previous style-only reflow updated styles/device state and deferred
    /// box tree / fragment tree layout until the next layout-requiring reflow.
    need_box_tree_and_layout: Cell<bool>,

    /// Whether a device change was seen during a style-only reflow and must apply
    /// relayout damage on the next layout-requiring reflow.
    pending_device_has_changed_for_layout: Cell<bool>,

    /// The box tree.
    box_tree: RefCell<Option<Arc<BoxTree>>>,

    /// The fragment tree.
    fragment_tree: RefCell<Option<Rc<FragmentTree>>>,

    /// The [`StackingContextTree`] cached from previous layouts.
    stacking_context_tree: RefCell<Option<StackingContextTree>>,

    // A cache that maps image resources specified in CSS (e.g as the `url()` value
    // for `background-image` or `content` properties) to either the final resolved
    // image data, or an error if the image cache failed to load/decode the image.
    resolved_images_cache: Arc<RwLock<HashMap<ServoUrl, CachedImageOrError>>>,

    /// The executors for paint worklets.
    registered_painters: RegisteredPaintersImpl,

    /// Cross-process access to the `Paint` API.
    paint_api: CrossProcessPaintApi,

    /// Debug options, copied from configuration to this `LayoutThread` in order
    /// to avoid having to constantly access the thread-safe global options.
    debug: DiagnosticsLogging,

    /// Tracks the node that was highlighted by the devtools during the last reflow.
    ///
    /// If this changed, then we need to create a new display list.
    previously_highlighted_dom_node: Cell<Option<OpaqueNode>>,

    /// Handler for all Paint Timings
    paint_timing_handler: RefCell<Option<PaintTimingHandler>>,

    /// The Container Timing records produced by the display list build of the reflow
    /// currently in progress, waiting to be handed to script on the [`ReflowResult`].
    /// Paint receives only their [`servo_base::id::ContainerTimingID`]s, via the display
    /// list, and hands them back once it knows the frame's real paint time.
    pending_container_timing_records: RefCell<Vec<ContainerTimingRecord>>,

    /// Whether accessibility is active for this Layout.
    accessibility_active: Cell<bool>,

    /// Layout's internal representation of its accessibility tree.
    /// This is `None` if accessibility is not active.
    accessibility_tree: RefCell<Option<AccessibilityTree>>,

    /// See [Layout::force_accessibility_update()].
    force_accessibility_update_if_active: Cell<bool>,

    /// Accessibility action requests which have arrived from assistive technology since the last
    /// reflow, in chronological order.
    /// This will be `None` unless [`Self::accessibility_active`] is true.
    /// During reflow, these actions are drained and sent to the accessibility tree.
    /// A reflow will be forced if this vec is non-empty.
    pending_accessibility_actions: RefCell<Vec<ActionRequest>>,

    /// A callback to run whenever a web font from a `@font-face` rule finishes loading.
    web_font_finished_loading_callback: StylesheetWebFontLoadFinishedCallback,

    /// Whether any styled element or container in the document currently uses size containment.
    has_size_containers: Cell<bool>,

    /// Last laid-out query geometry snapshot per eligible container (`OpaqueNode::0`).
    container_query_states: RefCell<FxHashMap<usize, ContainerQueryGeometry>>,

    /// Whether the document currently has active scroll-driven CSS animations.
    has_scroll_driven_animations: Cell<bool>,

    /// Whether a renderer scroll offset update arrived while scroll-driven animations are active.
    scroll_driven_update_pending: Cell<bool>,

    /// Single-entry cache for `getComputedStyle()` queries on unstyled (`display: none`) nodes,
    /// avoiding repeated full Stylo selector cascades when JS reads many properties of the same node.
    last_unstyled_resolved_style: RefCell<Option<(TrustedNodeAddress, u64, ServoArc<ComputedValues>)>>,

    /// Last-remembered `(inline_size, block_size)` for `content-visibility: auto` elements.
    remembered_intrinsic_sizes: Arc<parking_lot::RwLock<FxHashMap<OpaqueNode, (Au, Au)>>>,

    /// Bidirectional active band used for display list spatial culling (None when disabled).
    viewport_active_band: Cell<Option<embedder_traits::ViewportActiveBand>>,

    /// Active band snapshot that was used when constructing the latest display list.
    last_display_list_cull_band: Cell<Option<embedder_traits::ViewportActiveBand>>,

    /// Number of display items culled during the most recent display list construction.
    culled_display_items_count: Cell<u64>,

    /// Whether any laid-out element in this document uses `content-visibility: auto`.
    has_content_visibility_auto: Cell<bool>,
}

pub struct LayoutFactoryImpl();

impl LayoutFactory for LayoutFactoryImpl {
    fn create(&self, config: LayoutConfig) -> Box<dyn Layout> {
        Box::new(LayoutThread::new(config))
    }
}

impl Drop for LayoutThread {
    fn drop(&mut self) {
        let (keys, instance_keys) = self
            .font_context
            .collect_unused_webrender_resources(true /* all */);
        self.paint_api
            .remove_unused_font_resources(self.webview_id.into(), keys, instance_keys)
    }
}

impl Layout for LayoutThread {
    fn can_serve_cached_resolved_style(&self) -> bool {
        self.have_added_user_agent_stylesheets && !self.device_has_changed
    }

    fn device(&self) -> &Device {
        self.stylist.device()
    }

    fn set_theme(&mut self, theme: Theme) -> bool {
        let theme: PrefersColorScheme = theme.into();
        let device = self.stylist.device_mut();
        if theme == device.color_scheme() {
            return false;
        }

        device.set_color_scheme(theme);
        self.last_unstyled_resolved_style.borrow_mut().take();
        self.device_has_changed = true;
        true
    }

    fn set_viewport_details(&mut self, viewport_details: ViewportDetails) -> bool {
        let device = self.stylist.device_mut();
        let device_pixel_ratio = Scale::new(viewport_details.hidpi_scale_factor.get());
        let device_size = viewport_details.device_size.cast_unit();
        if device.viewport_size() == viewport_details.size &&
            device.device_pixel_ratio() == device_pixel_ratio &&
            device.device_size() == device_size
        {
            return false;
        }

        device.set_viewport_size(viewport_details.size);
        device.set_device_pixel_ratio(device_pixel_ratio);
        device.set_device_size(device_size);
        self.device_has_changed = true;
        true
    }

    #[servo_tracing::instrument(skip_all)]
    fn add_stylesheet(
        &mut self,
        stylesheet: ServoArc<Stylesheet>,
        before_stylesheet: Option<ServoArc<Stylesheet>>,
        implicit_scope_root: Option<ImplicitScopeRoot>,
    ) {
        let guard = stylesheet.shared_lock.read();
        let stylesheet =
            DocumentStyleSheet::with_implicit_scope_root(stylesheet.clone(), implicit_scope_root);

        match before_stylesheet {
            Some(insertion_point) => self.stylist.insert_stylesheet_before(
                stylesheet,
                DocumentStyleSheet::new(insertion_point),
                &guard,
            ),
            None => self.stylist.append_stylesheet(stylesheet, &guard),
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn remove_stylesheet(&mut self, stylesheet: ServoArc<Stylesheet>) {
        let guard = stylesheet.shared_lock.read();
        let stylesheet = DocumentStyleSheet::new(stylesheet.clone());
        self.stylist.remove_stylesheet(stylesheet, &guard);
    }

    #[servo_tracing::instrument(skip_all)]
    fn remove_cached_image(&mut self, url: &ServoUrl) {
        let mut resolved_images_cache = self.resolved_images_cache.write();
        resolved_images_cache.remove(url);
    }

    fn node_rendering_type(
        &self,
        node: TrustedNodeAddress,
        pseudo: Option<PseudoElement>,
    ) -> NodeRenderingType {
        with_layout_state(|| {
            let node = unsafe { ServoLayoutNode::new(&node) };

            // Nodes that are not currently styled are never being rendered.
            if node
                .as_element()
                .is_none_or(|element| element.style_data().is_none())
            {
                return NodeRenderingType::NotRendered;
            }

            let node = match pseudo {
                Some(pseudo) => node.with_pseudo(pseudo),
                None => Some(node),
            };
            let Some(node) = node else {
                return NodeRenderingType::NotRendered;
            };
            node.rendering_type()
        })
    }

    /// Return the node corresponding to the containing block of the provided node.
    #[servo_tracing::instrument(skip_all)]
    fn query_containing_block(&self, node: TrustedNodeAddress) -> Option<UntrustedNodeAddress> {
        with_layout_state(|| {
            let node = unsafe { ServoLayoutNode::new(&node) };
            process_containing_block_query(node)
        })
    }

    /// Return the node corresponding to the containing block of the provided node.
    #[servo_tracing::instrument(skip_all)]
    fn query_containing_block_is_descendant(
        &self,
        root: TrustedNodeAddress,
        possible_descendant: TrustedNodeAddress,
    ) -> bool {
        with_layout_state(|| {
            let (root, possible_descendant) = unsafe {
                (
                    ServoLayoutNode::new(&root),
                    ServoLayoutNode::new(&possible_descendant),
                )
            };
            process_containing_block_descendant_query(root, possible_descendant)
        })
    }

    /// Return the resolved values of this node's padding rect.
    #[servo_tracing::instrument(skip_all)]
    fn query_padding(&self, node: TrustedNodeAddress) -> Option<PhysicalSides<Au>> {
        with_layout_state(|| {
            // If we have not built a fragment tree yet, there is no way we have layout information for
            // this query, which can be run without forcing a layout (for IntersectionObserver).
            if self.fragment_tree.borrow().is_none() {
                return None;
            }

            let node = unsafe { ServoLayoutNode::new(&node) };
            process_padding_request(node)
        })
    }

    /// Return the union of this node's areas in the coordinate space of the Document. This is used
    /// to implement `getBoundingClientRect()` and support many other API where the such query is
    /// required.
    ///
    /// Part of <https://drafts.csswg.org/cssom-view-1/#element-get-the-bounding-box>.
    #[servo_tracing::instrument(skip_all)]
    fn query_box_area(
        &self,
        node: TrustedNodeAddress,
        area: BoxAreaType,
        exclude_transform_and_inline: bool,
    ) -> Option<Rect<Au, CSSPixel>> {
        with_layout_state(|| {
            // If we have not built a fragment tree yet, there is no way we have layout information for
            // this query, which can be run without forcing a layout (for IntersectionObserver).
            if self.fragment_tree.borrow().is_none() {
                return None;
            }

            let node = unsafe { ServoLayoutNode::new(&node) };
            self.ensure_stacking_context_tree_if_dirty();
            let stacking_context_tree = self.stacking_context_tree.borrow();
            let stacking_context_tree = stacking_context_tree.as_ref()?;
            let inclusion = if exclude_transform_and_inline {
                BoxAreaInclusion::empty()
            } else {
                BoxAreaInclusion::Transforms | BoxAreaInclusion::Inlines
            };

            process_box_area_request(self, stacking_context_tree, node, area, inclusion)
        })
    }

    #[servo_tracing::instrument(skip_all)]
    fn query_node_to_root_transform(&self, node: TrustedNodeAddress) -> Option<[f32; 16]> {
        with_layout_state(|| {
            if self.fragment_tree.borrow().is_none() {
                return None;
            }

            let node = unsafe { ServoLayoutNode::new(&node) };
            self.ensure_stacking_context_tree_if_dirty();
            let stacking_context_tree = self.stacking_context_tree.borrow();
            let stacking_context_tree = stacking_context_tree.as_ref()?;
            process_node_to_root_transform_query(stacking_context_tree, node)
        })
    }

    /// Get a `Vec` of bounding boxes of this node's `Fragment`s specific area in the coordinate space of
    /// the Document. This is used to implement `getClientRects()`.
    ///
    /// See <https://drafts.csswg.org/cssom-view/#dom-element-getclientrects>.
    #[servo_tracing::instrument(skip_all)]
    fn query_box_areas(&self, node: TrustedNodeAddress, area: BoxAreaType) -> CSSPixelRectVec {
        with_layout_state(|| {
            // If we have not built a fragment tree yet, there is no way we have layout information for
            // this query, which can be run without forcing a layout (for IntersectionObserver).
            if self.fragment_tree.borrow().is_none() {
                return None;
            }

            let node = unsafe { ServoLayoutNode::new(&node) };
            self.ensure_stacking_context_tree_if_dirty();
            let stacking_context_tree = self.stacking_context_tree.borrow();
            let stacking_context_tree = stacking_context_tree.as_ref()?;
            Some(process_box_areas_request(
                self,
                stacking_context_tree,
                node,
                area,
            ))
        })
        .unwrap_or_default()
    }

    #[servo_tracing::instrument(skip_all)]
    fn query_client_rect(&self, node: TrustedNodeAddress) -> Rect<i32, CSSPixel> {
        with_layout_state(|| {
            let node = unsafe { ServoLayoutNode::new(&node) };
            process_client_rect_request(node)
        })
    }

    #[servo_tracing::instrument(skip_all)]
    fn query_current_css_zoom(&self, node: TrustedNodeAddress) -> f32 {
        with_layout_state(|| {
            let node = unsafe { ServoLayoutNode::new(&node) };
            process_current_css_zoom_query(node)
        })
    }

    #[servo_tracing::instrument(skip_all)]
    fn query_element_inner_outer_text(&self, node: layout_api::TrustedNodeAddress) -> String {
        with_layout_state(|| {
            let node = unsafe { ServoLayoutNode::new(&node) };
            get_the_text_steps(node)
        })
    }
    #[servo_tracing::instrument(skip_all)]
    fn query_offset_parent(&self, node: TrustedNodeAddress) -> OffsetParentResponse {
        with_layout_state(|| {
            let node = unsafe { ServoLayoutNode::new(&node) };
            self.ensure_stacking_context_tree_if_dirty();
            let stacking_context_tree = self.stacking_context_tree.borrow();
            let stacking_context_tree = stacking_context_tree.as_ref()?;
            process_offset_parent_query(self, &stacking_context_tree.paint_info.scroll_tree, node)
        })
        .unwrap_or_default()
    }

    #[servo_tracing::instrument(skip_all)]
    fn query_scroll_container(
        &self,
        node: Option<TrustedNodeAddress>,
        flags: ScrollContainerQueryFlags,
    ) -> Option<ScrollContainerResponse> {
        with_layout_state(|| {
            let node = unsafe { node.as_ref().map(|node| ServoLayoutNode::new(node)) };
            let viewport_overflow = self.box_tree.borrow().as_ref()?.viewport_overflow;
            process_scroll_container_query(
                node,
                flags,
                viewport_overflow,
                self.stylist.quirks_mode(),
            )
        })
    }

    #[servo_tracing::instrument(skip_all)]
    fn query_resolved_style(
        &self,
        node: TrustedNodeAddress,
        pseudo: Option<PseudoElement>,
        property_id: PropertyId,
        animations: DocumentAnimationSet,
        animation_timeline_value: f64,
    ) -> String {
        with_layout_state(|| {
            let node_addr = node;
            let node = unsafe { ServoLayoutNode::new(&node_addr) };
            let is_unstyled = node
                .as_element()
                .is_some_and(|element| element.style_data().is_none());
            if is_unstyled {
                if pseudo.is_some() {
                    return String::new();
                }
                let time_bits = animation_timeline_value.to_bits();
                if let Some((cached_addr, cached_time, ref cached_style)) =
                    *self.last_unstyled_resolved_style.borrow()
                    && cached_addr == node_addr
                    && cached_time == time_bits
                {
                    return crate::query::format_resolved_style_for_unstyled_style(
                        cached_style,
                        &property_id,
                    );
                }
            }

            let document = unsafe { node.dangerous_style_node() }.owner_doc();
            let shared_locks = document.shared_style_locks();
            let guards = StylesheetGuards {
                author: &shared_locks.author.read(),
                ua_or_user: &shared_locks.ua_or_user.read(),
            };
            let snapshot_map = SnapshotMap::new();

            let shared_style_context = self.build_shared_style_context(
                guards,
                &snapshot_map,
                animation_timeline_value,
                &animations,
                TraversalFlags::empty(),
            );

            if is_unstyled {
                let style = crate::query::resolve_unstyled_node_style(&shared_style_context, node);
                let formatted =
                    crate::query::format_resolved_style_for_unstyled_style(&style, &property_id);
                *self.last_unstyled_resolved_style.borrow_mut() =
                    Some((node_addr, animation_timeline_value.to_bits(), style));
                return formatted;
            }

            let fragment_tree = self.fragment_tree.borrow();
            let initial_containing_block = fragment_tree
                .as_ref()
                .map(|fragment_tree| &fragment_tree.initial_containing_block);

            process_resolved_style_request(
                &shared_style_context,
                initial_containing_block,
                node,
                &pseudo,
                &property_id,
            )
        })
    }

    #[servo_tracing::instrument(skip_all)]
    fn query_computed_style(
        &self,
        node: TrustedNodeAddress,
        animations: DocumentAnimationSet,
        animation_timeline_value: f64,
    ) -> Option<ServoArc<ComputedValues>> {
        self.query_computed_styles(
            std::slice::from_ref(&node),
            animations,
            animation_timeline_value,
        )
        .into_iter()
        .next()
        .flatten()
    }

    #[servo_tracing::instrument(skip_all)]
    fn query_computed_styles(
        &self,
        nodes: &[TrustedNodeAddress],
        animations: DocumentAnimationSet,
        animation_timeline_value: f64,
    ) -> Vec<Option<ServoArc<ComputedValues>>> {
        if nodes.is_empty() || !self.have_added_user_agent_stylesheets {
            return vec![None; nodes.len()];
        }
        with_layout_state(|| {
            let mut results = vec![None; nodes.len()];
            let mut unstyled_indices = Vec::new();
            for (idx, addr) in nodes.iter().enumerate() {
                let node = unsafe { ServoLayoutNode::new(addr) };
                let Some(element) = node.as_element() else {
                    continue;
                };
                if let Some(primary) = element
                    .style_data()
                    .and_then(|_| element.element_data().styles.get_primary().cloned())
                {
                    results[idx] = Some(primary);
                } else {
                    unstyled_indices.push((idx, element));
                }
            }
            if unstyled_indices.is_empty() {
                return results;
            }

            let first_node = unstyled_indices[0].1.as_node();
            let document = unsafe { first_node.dangerous_style_node() }.owner_doc();
            let shared_locks = document.shared_style_locks();
            let guards = StylesheetGuards {
                author: &shared_locks.author.read(),
                ua_or_user: &shared_locks.ua_or_user.read(),
            };
            let snapshot_map = SnapshotMap::new();
            let shared_style_context = self.build_shared_style_context(
                guards,
                &snapshot_map,
                animation_timeline_value,
                &animations,
                TraversalFlags::empty(),
            );
            let mut tlc = ThreadLocalStyleContext::new();
            let mut context = StyleContext {
                shared: &shared_style_context,
                thread_local: &mut tlc,
            };
            let mut undisplayed_style_cache = UndisplayedStyleCache::default();
            for (idx, element) in unstyled_indices {
                let style_el = unsafe { element.dangerous_style_element() };
                if let Some(cached) =
                    undisplayed_style_cache.get(&selectors::Element::opaque(&style_el))
                {
                    results[idx] = Some(cached.clone());
                    continue;
                }
                let styles = resolve_style(
                    &mut context,
                    style_el,
                    RuleInclusion::All,
                    None,
                    Some(&mut undisplayed_style_cache),
                );
                results[idx] = styles.get_primary().cloned();
            }
            results
        })
    }

    fn query_accesskit_node(&self, node: TrustedNodeAddress) -> Option<Node> {
        with_layout_state(|| {
            let node = unsafe { ServoLayoutNode::new(&node) };
            let accessibility_tree = self.accessibility_tree.borrow();
            let accessibility_tree = accessibility_tree.as_ref()?;
            accessibility_tree.accesskit_node_for_dom_node(&node)
        })
    }

    #[servo_tracing::instrument(skip_all)]
    fn query_resolved_font_style(
        &self,
        node: TrustedNodeAddress,
        value: &str,
        animations: DocumentAnimationSet,
        animation_timeline_value: f64,
    ) -> Option<ServoArc<Font>> {
        with_layout_state(|| {
            let node = unsafe { ServoLayoutNode::new(&node) };
            let document = unsafe { node.dangerous_style_node() }.owner_doc();
            let shared_locks = document.shared_style_locks();
            let shared_author_lock = &shared_locks.author;
            let guards = StylesheetGuards {
                author: &shared_author_lock.read(),
                ua_or_user: &shared_locks.ua_or_user.read(),
            };
            let snapshot_map = SnapshotMap::new();
            let shared_style_context = self.build_shared_style_context(
                guards,
                &snapshot_map,
                animation_timeline_value,
                &animations,
                TraversalFlags::empty(),
            );

            process_resolved_font_style_query(
                &shared_style_context,
                node,
                value,
                self.url.clone(),
                shared_author_lock,
            )
        })
    }

    #[servo_tracing::instrument(skip_all)]
    fn query_scrolling_area(&self, node: Option<TrustedNodeAddress>) -> Rect<i32, CSSPixel> {
        with_layout_state(|| {
            let node = node.map(|node| unsafe { ServoLayoutNode::new(&node) });
            process_node_scroll_area_request(self, node, self.fragment_tree.borrow().clone())
        })
    }

    #[servo_tracing::instrument(skip_all)]
    fn query_text_index(
        &self,
        node: TrustedNodeAddress,
        point_in_viewport: Point2D<Au, CSSPixel>,
    ) -> Option<(OpaqueNode, Utf32CodeUnits)> {
        with_layout_state(|| {
            let node = unsafe { ServoLayoutNode::new(&node) };
            let stacking_context_tree = self.stacking_context_tree.borrow();
            let stacking_context_tree = stacking_context_tree.as_ref()?;
            find_character_offset_in_fragment_descendants(
                &node,
                stacking_context_tree,
                point_in_viewport,
            )
        })
    }

    #[servo_tracing::instrument(skip_all)]
    fn query_text_segment(
        &self,
        node: TrustedNodeAddress,
        offset: Utf32CodeUnitsOrNodeOffset,
        granularity: SegmentGranularity,
    ) -> Option<(
        (OpaqueNode, Utf32CodeUnitsOrNodeOffset),
        (OpaqueNode, Utf32CodeUnitsOrNodeOffset),
    )> {
        with_layout_state(|| {
            let node = unsafe { ServoLayoutNode::new(&node) };
            PositionInInlineFormattingContext::from_dom_position_in_text_node(&node, offset)?
                .segment(granularity)
        })
    }

    #[servo_tracing::instrument(skip_all)]
    fn hit_test(
        &self,
        flags: HitTestFlags,
        point: webrender_api::units::LayoutPoint,
    ) -> HitTestResult {
        with_layout_state(|| {
            self.stacking_context_tree
                .borrow_mut()
                .as_mut()
                .map(|tree| HitTest::run(flags, tree, point))
                .unwrap_or_default()
        })
    }

    #[servo_tracing::instrument(skip_all)]
    fn query_effective_overflow(&self, node: TrustedNodeAddress) -> Option<AxesOverflow> {
        with_layout_state(|| {
            let node = unsafe { ServoLayoutNode::new(&node) };
            process_effective_overflow_query(node)
        })
    }

    fn exit_now(&mut self) {}

    fn collect_reports(&self, reports: &mut Vec<Report>, ops: &mut MallocSizeOfOps) {
        // TODO: Measure more than just display list, stylist, and font context.
        let formatted_url = &format!("url({})", self.url);
        reports.push(Report {
            path: path![formatted_url, "layout-thread", "display-list"],
            kind: ReportKind::ExplicitJemallocHeapSize,
            size: 0,
        });

        reports.push(Report {
            path: path![formatted_url, "layout-thread", "stylist"],
            kind: ReportKind::ExplicitJemallocHeapSize,
            size: self.stylist.size_of(ops),
        });

        reports.push(Report {
            path: path![formatted_url, "layout-thread", "font-context"],
            kind: ReportKind::ExplicitJemallocHeapSize,
            size: self.font_context.conditional_size_of(ops),
        });

        reports.push(Report {
            path: path![formatted_url, "layout-thread", "box-tree"],
            kind: ReportKind::ExplicitJemallocHeapSize,
            size: self
                .box_tree
                .borrow()
                .as_ref()
                .map_or(0, |tree| tree.conditional_size_of(ops)),
        });

        reports.push(Report {
            path: path![formatted_url, "layout-thread", "fragment-tree"],
            kind: ReportKind::ExplicitJemallocHeapSize,
            size: self
                .fragment_tree
                .borrow()
                .as_ref()
                .map(|tree| tree.conditional_size_of(ops))
                .unwrap_or_default(),
        });

        reports.push(Report {
            path: path![formatted_url, "layout-thread", "stacking-context-tree"],
            kind: ReportKind::ExplicitJemallocHeapSize,
            size: self.stacking_context_tree.size_of(ops),
        });

        reports.extend(self.image_cache.memory_reports(formatted_url, ops));
    }

    fn set_quirks_mode(&mut self, quirks_mode: QuirksMode) {
        self.stylist.set_quirks_mode(quirks_mode);
    }

    fn reflow(&mut self, reflow_request: ReflowRequest) -> Option<ReflowResult> {
        time_profile!(
            profile_time::ProfilerCategory::Layout,
            self.profiler_metadata(),
            self.time_profiler_chan.clone(),
            || with_layout_state(|| self.handle_reflow(reflow_request)),
        )
    }

    fn ensure_stacking_context_tree(&self, viewport_details: ViewportDetails) {
        with_layout_state(|| {
            if self.stacking_context_tree.borrow().is_some() &&
                !self.need_new_stacking_context_tree.get()
            {
                return;
            }
            self.need_new_display_list.set(true);
            self.build_stacking_context_tree(viewport_details);
        })
    }

    fn register_paint_worklet_modules(
        &mut self,
        _name: Atom,
        _properties: Vec<Atom>,
        _painter: Box<dyn Painter>,
    ) {
    }

    fn set_scroll_offsets_from_renderer(
        &mut self,
        scroll_states: &FxHashMap<ExternalScrollId, LayoutVector2D>,
    ) {
        let mut stacking_context_tree = self.stacking_context_tree.borrow_mut();
        let Some(stacking_context_tree) = stacking_context_tree.as_mut() else {
            warn!("Received scroll offsets before finishing layout.");
            return;
        };

        let offsets = stacking_context_tree
            .paint_info
            .scroll_tree
            .set_all_scroll_offsets(scroll_states);

        if !offsets.is_empty() && self.has_scroll_driven_animations.get() {
            self.scroll_driven_update_pending.set(true);
        }

        // Accessibility node bounds are relative to the viewport origin, so a renderer scroll
        // makes every one of them stale without any reflow occurring. Requesting an accessibility
        // update schedules a rendering update and prevents that update's reflow from being skipped,
        // allowing the bounds to be recomputed against the new scroll offsets. See #47161 for a
        // transform-based alternative to recomputing every node.
        if self.accessibility_active() {
            let mut accessibility_tree = self.accessibility_tree.borrow_mut();
            if let Some(accessibility_tree) = accessibility_tree.as_mut() {
                accessibility_tree.add_pending_scroll_updates(offsets);
            };

            self.set_force_accessibility_update_if_active();
        }
    }

    fn scroll_offset(&self, id: ExternalScrollId) -> Option<LayoutVector2D> {
        self.stacking_context_tree
            .borrow_mut()
            .as_mut()
            .and_then(|tree| tree.paint_info.scroll_tree.scroll_offset(id))
    }

    fn compute_snapped_scroll_offset(
        &self,
        id: ExternalScrollId,
        target_offset: LayoutVector2D,
        intent: SnapScrollIntent,
    ) -> LayoutVector2D {
        self.stacking_context_tree
            .borrow()
            .as_ref()
            .map_or(target_offset, |tree| {
                tree.paint_info.scroll_tree.compute_snapped_offset_for_node(
                    id,
                    target_offset,
                    intent,
                )
            })
    }

    fn query_scroll_padding(
        &self,
        node: Option<TrustedNodeAddress>,
    ) -> SideOffsets2D<f32, LayoutPixel> {
        with_layout_state(|| {
            let stacking_context_tree = self.stacking_context_tree.borrow();
            let Some(stacking_context_tree) = stacking_context_tree.as_ref() else {
                return SideOffsets2D::zero();
            };
            let external_scroll_id = match node {
                None => ExternalScrollId(0, self.id.into()),
                Some(address) => {
                    let layout_node = unsafe { ServoLayoutNode::new(&address) };
                    ExternalScrollId(
                        combine_id_with_fragment_type(
                            layout_node.opaque().id(),
                            FragmentType::FragmentBody,
                        ),
                        self.id.into(),
                    )
                },
            };
            stacking_context_tree
                .paint_info
                .scroll_tree
                .scroll_padding_for_node(external_scroll_id)
        })
    }

    fn query_scroll_margin(&self, node: TrustedNodeAddress) -> PhysicalSides<Au> {
        with_layout_state(|| {
            let node = unsafe { ServoLayoutNode::new(&node) };
            let Some(layout_data) = node.inner_layout_data() else {
                return PhysicalSides::zero();
            };
            let layout_box = layout_data.self_box.borrow();
            let Some(layout_box) = layout_box.as_ref() else {
                return PhysicalSides::zero();
            };
            layout_box
                .with_base(|base| {
                    let margin = base.style.get_margin();
                    PhysicalSides::new(
                        Au::from_f32_px(margin.scroll_margin_top.px()),
                        Au::from_f32_px(margin.scroll_margin_right.px()),
                        Au::from_f32_px(margin.scroll_margin_bottom.px()),
                        Au::from_f32_px(margin.scroll_margin_left.px()),
                    )
                })
                .unwrap_or_else(PhysicalSides::zero)
        })
    }

    fn needs_new_display_list(&self) -> bool {
        self.need_new_display_list.get()
    }

    fn set_needs_new_display_list(&self) {
        self.need_new_display_list.set(true);
    }

    fn stylist(&self) -> &Stylist {
        &self.stylist
    }

    /// <https://drafts.css-houdini.org/css-properties-values-api-1/#the-registerproperty-function>
    fn stylist_mut(&mut self) -> &mut Stylist {
        &mut self.stylist
    }

    fn set_accessibility_active(&self, active: bool, epoch: Epoch) {
        self.accessibility_active.set(active);
        if !active {
            self.accessibility_tree.replace(None);
            self.pending_accessibility_actions.borrow_mut().clear();
            return;
        }

        self.set_force_accessibility_update_if_active();
        let mut accessibility_tree = self.accessibility_tree.borrow_mut();
        if accessibility_tree.is_none() {
            *accessibility_tree = Some(AccessibilityTree::new(self.id.into(), epoch));
        }
    }

    fn accessibility_active(&self) -> bool {
        self.accessibility_active.get()
    }

    fn needs_accessibility_update(&self) -> bool {
        if !self.accessibility_active() {
            return false;
        }
        if self.force_accessibility_update_if_active.get() {
            return true;
        }
        if !self.pending_accessibility_actions.borrow().is_empty() {
            return true;
        }

        false
    }

    fn set_force_accessibility_update_if_active(&self) {
        self.force_accessibility_update_if_active.set(true);
    }

    fn handle_accessibility_action(&self, action_request: ActionRequest) {
        self.pending_accessibility_actions
            .borrow_mut()
            .push(action_request);
    }

    fn font_context(&self) -> &Arc<FontContext> {
        &self.font_context
    }

    fn set_viewport_active_band(&self, band: Option<embedder_traits::ViewportActiveBand>) {
        self.viewport_active_band.set(band);
        let last = self.last_display_list_cull_band.get();
        let needs_rebuild = match (band, last) {
            (None, None) => false,
            (Some(_), None) | (None, Some(_)) => true,
            (Some(cur), Some(prev)) => {
                let (px0, py0, px1, py1) = prev.exit_doc_bounds();
                let safety_x = cur.viewport_w * 0.35;
                let safety_y = cur.viewport_h * 0.35;
                cur.scroll_x < px0 + safety_x ||
                    cur.scroll_x + cur.viewport_w > px1 - safety_x ||
                    cur.scroll_y < py0 + safety_y ||
                    cur.scroll_y + cur.viewport_h > py1 - safety_y ||
                    (cur.margin_up - prev.margin_up).abs() > cur.viewport_h * 0.25 ||
                    (cur.margin_down - prev.margin_down).abs() > cur.viewport_h * 0.25
            },
        };
        if needs_rebuild {
            self.need_new_display_list.set(true);
        }
    }

    fn culled_display_items_count(&self) -> u64 {
        self.culled_display_items_count.get()
    }

    fn has_content_visibility_auto(&self) -> bool {
        self.has_content_visibility_auto.get()
    }
}

impl LayoutThread {
    fn new(config: LayoutConfig) -> LayoutThread {
        // Let webrender know about this pipeline by sending an empty display list.
        config
            .paint_api
            .send_initial_transaction(config.webview_id, config.id.into());

        let mut font = Font::initial_values();
        let default_font_size = pref!(fonts_default_size);
        font.font_size = FontSize {
            computed_size: NonNegativeLength::new(default_font_size as f32),
            used_size: NonNegativeLength::new(default_font_size as f32),
            keyword_info: KeywordInfo::medium(),
        };

        // The device pixel ratio is incorrect (it does not have the hidpi value),
        // but it will be set correctly when the initial reflow takes place.
        let device = Device::new(
            ComputedValues::initial_values_with_font_override(font),
            Box::new(LayoutFontMetricsProvider(config.font_context.clone())),
            MediaData {
                media_type: MediaType::screen(),
                quirks_mode: QuirksMode::NoQuirks,
                viewport_size: config.viewport_details.size,
                device_size: config.viewport_details.device_size.cast_unit(),
                device_pixel_ratio: Scale::new(config.viewport_details.hidpi_scale_factor.get()),
                prefers_color_scheme: config.theme.into(),
                primary_pointer_capabilities: PointerCapabilities::default(),
                all_pointer_capabilities: PointerCapabilities::default(),
            },
        );

        let locked_script_channel = Mutex::new(config.script_chan.clone());
        let pipeline_id = config.id;
        let web_font_finished_loading_callback = move |event| {
            let _ = locked_script_channel
                .lock()
                .send(ScriptThreadMessage::WebFontLoadFinished(pipeline_id, event));
        };

        LayoutThread {
            id: config.id,
            webview_id: config.webview_id,
            url: config.url,
            is_iframe: config.is_iframe,
            time_profiler_chan: config.time_profiler_chan,
            embedder_chan: config.embedder_chan.clone(),
            registered_painters: RegisteredPaintersImpl(Default::default()),
            image_cache: config.image_cache,
            font_context: config.font_context,
            have_added_user_agent_stylesheets: false,
            have_ever_generated_display_list: Cell::new(false),
            last_display_list_was_empty: Cell::new(true),
            device_has_changed: false,
            need_containing_block_calculation: Cell::new(false),
            need_new_display_list: Cell::new(false),
            need_new_stacking_context_tree: Cell::new(false),
            need_box_tree_and_layout: Cell::new(false),
            pending_device_has_changed_for_layout: Cell::new(false),
            box_tree: Default::default(),
            fragment_tree: Default::default(),
            stacking_context_tree: Default::default(),
            paint_api: config.paint_api,
            stylist: Stylist::new(device, QuirksMode::NoQuirks),
            resolved_images_cache: Default::default(),
            debug: opts::get().debug.clone(),
            previously_highlighted_dom_node: Cell::new(None),
            paint_timing_handler: Default::default(),
            pending_container_timing_records: Default::default(),
            user_stylesheets: config.user_stylesheets,
            accessibility_active: Cell::new(false),
            accessibility_tree: Default::default(),
            force_accessibility_update_if_active: Cell::new(false),
            pending_accessibility_actions: RefCell::new(vec![]),
            web_font_finished_loading_callback: Arc::new(web_font_finished_loading_callback)
                as StylesheetWebFontLoadFinishedCallback,
            has_size_containers: Cell::new(false),
            container_query_states: Default::default(),
            has_scroll_driven_animations: Cell::new(false),
            scroll_driven_update_pending: Cell::new(false),
            last_unstyled_resolved_style: RefCell::new(None),
            remembered_intrinsic_sizes: Arc::new(parking_lot::RwLock::new(FxHashMap::default())),
            viewport_active_band: Cell::new(None),
            last_display_list_cull_band: Cell::new(None),
            culled_display_items_count: Cell::new(0),
            has_content_visibility_auto: Cell::new(false),
        }
    }

    fn build_shared_style_context<'a>(
        &'a self,
        guards: StylesheetGuards<'a>,
        snapshot_map: &'a SnapshotMap,
        animation_timeline_value: f64,
        animations: &DocumentAnimationSet,
        traversal_flags: TraversalFlags,
    ) -> SharedStyleContext<'a> {
        SharedStyleContext {
            stylist: &self.stylist,
            options: GLOBAL_STYLE_DATA.options.clone(),
            guards,
            visited_styles_enabled: false,
            animations: animations.clone(),
            registered_speculative_painters: &self.registered_painters,
            current_time_for_animations: animation_timeline_value,
            traversal_flags,
            snapshot_map,
        }
    }

    /// In some cases, if a restyle isn't necessary we can skip doing any work for layout
    /// entirely. This check allows us to return early from layout without doing any work
    /// at all.
    fn can_skip_reflow_request_entirely(&self, reflow_request: &ReflowRequest) -> bool {
        // If a restyle is necessary, restyle (and possibly reflow) is needed.
        if reflow_request.restyle.is_some() ||
            !self.have_added_user_agent_stylesheets ||
            self.device_has_changed ||
            self.scroll_driven_update_pending.get()
        {
            return false;
        }

        let necessary_phases = ReflowPhases::necessary(&reflow_request.reflow_goal);
        if necessary_phases.is_empty() {
            return true;
        }

        // We need at least a fragment tree (and must flush any deferred layout) before
        // answering layout queries or rendering.
        if self.need_box_tree_and_layout.get() || self.fragment_tree.borrow().is_none() {
            return false;
        }
        // If the accessibility tree needs an update, we need reflow to build the accessibility tree.
        if self.needs_accessibility_update() || reflow_request.accessibility.is_some() {
            return false;
        }

        if necessary_phases == ReflowPhases::Layout {
            return true;
        }

        // If only the stacking context tree is required, and it's up-to-date,
        // layout is unnecessary, otherwise a layout is necessary.
        if necessary_phases == (ReflowPhases::Layout | ReflowPhases::StackingContextTreeConstruction)
        {
            return self.stacking_context_tree.borrow().is_some() &&
                !self.need_new_stacking_context_tree.get();
        }

        // Otherwise, the only interesting thing is whether the current display
        // list is up-to-date.
        assert_eq!(
            necessary_phases,
            ReflowPhases::Layout |
                ReflowPhases::StackingContextTreeConstruction |
                ReflowPhases::DisplayListConstruction
        );
        !self.need_new_display_list.get()
    }

    fn maybe_print_reflow_event(&self, reflow_request: &ReflowRequest) {
        if !self
            .debug
            .is_enabled(DiagnosticsLoggingOption::RelayoutEvent)
        {
            return;
        }

        println!(
            "**** Reflow({}) => {:?}, {:?}",
            self.id,
            reflow_request.reflow_goal,
            reflow_request
                .restyle
                .as_ref()
                .map(|restyle| restyle.reason)
                .unwrap_or_default()
        );
    }

    /// Checks whether we need to update the scroll node, and report whether the
    /// node is scrolled. We need to update the scroll node whenever it is requested.
    fn handle_update_scroll_node_request(&self, reflow_request: &ReflowRequest) -> bool {
        if let ReflowGoal::UpdateScrollNode(external_scroll_id, offset, intent) =
            reflow_request.reflow_goal
        {
            self.set_scroll_offset_from_script(external_scroll_id, offset, intent)
        } else {
            false
        }
    }

    fn handle_accessibility_tree_update(
        &self,
        root_element: &ServoLayoutNode,
        accessibility_damage: Option<AccessibilityDamageMap>,
        reflow_accessibility: Option<ReflowRequestAccessibility>,
        pending_accessibility_actions: &mut Vec<AccessibilityActionRequest>,
        reflow_statistics: &mut ReflowStatistics,
    ) -> bool {
        let Some(reflow_accessibility) = reflow_accessibility else {
            return false;
        };
        let Some(damage) = accessibility_damage else {
            return false;
        };
        if !self.needs_accessibility_update() && damage.is_empty() {
            return false;
        }

        let mut accessibility_tree = self.accessibility_tree.borrow_mut();
        let Some(accessibility_tree) = accessibility_tree.as_mut() else {
            return false;
        };

        let accessibility_tree = &mut *accessibility_tree;

        let stacking_context_tree = self.stacking_context_tree.borrow();
        let Some(stacking_context_tree) = stacking_context_tree.as_ref() else {
            return false;
        };
        debug_assert!(!self.need_new_stacking_context_tree.get());

        let accessibility_context = AccessibilityContext {
            layout_thread: self,
            stacking_context_tree,
            focused_element: reflow_accessibility.focused_element,
            rooted_nodes_for_integrity_check: reflow_accessibility.rooted_nodes_for_integrity_check,
        };

        let action_requests = self.pending_accessibility_actions.take();

        let (tree_update, counters) = accessibility_tree.update_tree(
            root_element,
            damage,
            action_requests,
            accessibility_context,
        );
        if let Some(tree_update) = tree_update {
            // FIXME: Handle send error. Could have a method on accessibility tree to
            // finalise after sending, removing accessibility damage? On fail, retain damage
            // for next reflow, as well as retaining document.needs_accessibility_update.
            let _ = self
                .embedder_chan
                .send(EmbedderMsg::AccessibilityTreeUpdate(
                    self.webview_id,
                    tree_update,
                    accessibility_tree.embedder_epoch(),
                ));
        }

        reflow_statistics.nodes_updated_from_dom = counters.nodes_updated_from_dom;
        reflow_statistics.nodes_updated_from_tree = counters.nodes_updated_from_tree;
        reflow_statistics.nodes_updated_bounds = counters.nodes_updated_bounds;
        reflow_statistics.nodes_in_tree_update = counters.nodes_in_tree_update;

        self.force_accessibility_update_if_active.set(false);

        *pending_accessibility_actions = accessibility_tree.take_pending_actions();

        true
    }

    /// The high-level routine that performs layout.
    #[servo_tracing::instrument(
        skip_all,
        fields(
            goal = tracing::field::debug(&reflow_request.reflow_goal),
            webview_id = tracing::field::display(self.webview_id),
        )
    )]
    fn handle_reflow(&mut self, mut reflow_request: ReflowRequest) -> Option<ReflowResult> {
        self.maybe_print_reflow_event(&reflow_request);

        let mut handled_scroll_node_early = false;
        if self.can_skip_reflow_request_entirely(&reflow_request) {
            // We can skip layout, but we might need to update a scroll node.
            let scroll_updated = self.handle_update_scroll_node_request(&reflow_request);
            if !scroll_updated || !reflow_request.animations.has_scroll_driven_animations() {
                return scroll_updated.then(|| ReflowResult {
                    reflow_phases_run: ReflowPhasesRun::UpdatedScrollNodeOffset,
                    ..Default::default()
                });
            }
            handled_scroll_node_early = true;
        }

        self.last_unstyled_resolved_style.borrow_mut().take();

        let document = unsafe { ServoLayoutNode::new(&reflow_request.document) };
        let document = unsafe { document.dangerous_style_node() }
            .as_document()
            .unwrap();
        let Some(root_element) = document.root_element() else {
            debug!("layout: No root node: bailing");
            return self.maybe_clear_layout_trees_and_send_empty_display_list(&reflow_request);
        };

        let image_resolver = Arc::new(ImageResolver {
            origin: reflow_request.origin.clone(),
            image_cache: self.image_cache.clone(),
            resolved_images_cache: self.resolved_images_cache.clone(),
            pending_images: Mutex::default(),
            pending_rasterization_images: Mutex::default(),
            pending_svg_elements_for_serialization: Mutex::default(),
            animating_images: reflow_request.animating_images.clone(),
            animation_timeline_value: reflow_request.animation_timeline_value,
        });
        let mut reflow_statistics = Default::default();

        let mut reflow_accessibility = std::mem::take(&mut reflow_request.accessibility);
        let mut accessibility_damage = to_accessibility_damage_map(
            reflow_accessibility
                .as_mut()
                .map(|accessibility| std::mem::take(&mut accessibility.damage)),
        );

        let pre_reflow_scroll_offset = if let ReflowGoal::UpdateScrollNode(external_scroll_id, ..) =
            reflow_request.reflow_goal
        {
            self.scroll_offset(external_scroll_id)
        } else {
            None
        };

        let (mut reflow_phases_run, mut iframe_sizes, changed_web_fonts) =
            if handled_scroll_node_early {
                Default::default()
            } else {
                self.restyle_and_build_trees(
                    &mut reflow_request,
                    document,
                    root_element,
                    &image_resolver,
                    accessibility_damage.as_mut(),
                )
            };

        if !handled_scroll_node_early && self.build_stacking_context_tree_for_reflow(&reflow_request)
        {
            reflow_phases_run.insert(ReflowPhasesRun::BuiltStackingContextTree);
        }
        if !handled_scroll_node_early &&
            self.refresh_scroll_driven_animations(
                &reflow_request,
                document,
                root_element,
                &image_resolver,
                accessibility_damage.as_mut(),
                &mut iframe_sizes,
            )
        {
            reflow_phases_run.insert(
                ReflowPhasesRun::RanLayout | ReflowPhasesRun::BuiltStackingContextTree,
            );
        }
        if !handled_scroll_node_early &&
            self.build_display_list(&reflow_request, &image_resolver, &mut reflow_statistics)
        {
            reflow_phases_run.insert(ReflowPhasesRun::BuiltDisplayList);
        }
        let scroll_node_updated = handled_scroll_node_early ||
            self.handle_update_scroll_node_request(&reflow_request) ||
            match reflow_request.reflow_goal {
                ReflowGoal::UpdateScrollNode(external_scroll_id, ..) => {
                    pre_reflow_scroll_offset.is_some() &&
                        self.scroll_offset(external_scroll_id) != pre_reflow_scroll_offset
                },
                _ => false,
            };
        if scroll_node_updated {
            reflow_phases_run.insert(ReflowPhasesRun::UpdatedScrollNodeOffset);
            if self.refresh_scroll_driven_animations(
                &reflow_request,
                document,
                root_element,
                &image_resolver,
                accessibility_damage.as_mut(),
                &mut iframe_sizes,
            ) {
                reflow_phases_run.insert(
                    ReflowPhasesRun::RanLayout | ReflowPhasesRun::BuiltStackingContextTree,
                );
                if self.build_display_list(&reflow_request, &image_resolver, &mut reflow_statistics)
                {
                    reflow_phases_run.insert(ReflowPhasesRun::BuiltDisplayList);
                }
            }
        }
        self.has_scroll_driven_animations
            .set(reflow_request.animations.has_scroll_driven_animations());
        let mut pending_accessibility_actions = vec![];
        if self.handle_accessibility_tree_update(
            &root_element.as_node(),
            accessibility_damage,
            reflow_accessibility,
            &mut pending_accessibility_actions,
            &mut reflow_statistics,
        ) {
            reflow_phases_run.insert(ReflowPhasesRun::UpdatedAccessibilityTree);
        }

        if self.debug.is_enabled(DiagnosticsLoggingOption::FlowTree) &&
            reflow_phases_run.contains(ReflowPhasesRun::RanLayout) &&
            let Some(fragment_tree) = &*self.fragment_tree.borrow()
        {
            fragment_tree.print();
        }

        let pending_images = std::mem::take(&mut *image_resolver.pending_images.lock());
        let pending_rasterization_images =
            std::mem::take(&mut *image_resolver.pending_rasterization_images.lock());
        let pending_svg_elements_for_serialization =
            std::mem::take(&mut *image_resolver.pending_svg_elements_for_serialization.lock());

        let lcp_candidate = self
            .paint_timing_handler
            .borrow()
            .as_ref()
            .map(|handler| handler.largest_contentful_paint_candidate())
            .unwrap_or_default();

        Some(ReflowResult {
            reflow_phases_run,
            pending_images,
            pending_rasterization_images,
            pending_svg_elements_for_serialization,
            iframe_sizes: Some(iframe_sizes),
            reflow_statistics,
            changed_web_fonts,
            lcp_candidate,
            pending_accessibility_actions,
            container_timing_records: std::mem::take(
                &mut *self.pending_container_timing_records.borrow_mut(),
            ),
        })
    }

    #[servo_tracing::instrument(skip_all)]
    fn prepare_stylist_for_reflow<'dom>(
        &mut self,
        reflow_request: &ReflowRequest,
        document: ServoDangerousStyleDocument<'dom>,
        guards: &StylesheetGuards,
        ua_stylesheets: &UserAgentStylesheets,
        mathml_stylesheet: Option<DocumentStyleSheet>,
    ) -> StylistStylesheetUpdate {
        let need_user_agent_stylesheet_addition = !self.have_added_user_agent_stylesheets;
        if need_user_agent_stylesheet_addition {
            for stylesheet in &ua_stylesheets.user_agent_stylesheets {
                self.stylist
                    .append_stylesheet(stylesheet.clone(), guards.ua_or_user);
            }

            if document.is_html_document() {
                self.stylist.append_stylesheet(
                    ua_stylesheets.html_mode_stylesheet.clone(),
                    guards.ua_or_user,
                );

                if document.encoding() == ISO_8859_8 {
                    self.stylist.append_stylesheet(
                        ua_stylesheets.iso_8859_8_stylesheet.clone(),
                        guards.ua_or_user,
                    );
                }
            }

            for user_stylesheet in self.user_stylesheets.iter() {
                self.stylist
                    .append_stylesheet(user_stylesheet.clone(), guards.ua_or_user);
            }

            if self.stylist.quirks_mode() == QuirksMode::Quirks {
                self.stylist.append_stylesheet(
                    ua_stylesheets.quirks_mode_stylesheet.clone(),
                    guards.ua_or_user,
                );
            }
            if let Some(mathml_stylesheet) = mathml_stylesheet {
                self.stylist
                    .append_stylesheet(mathml_stylesheet, guards.ua_or_user);
            }
            self.have_added_user_agent_stylesheets = true;
        }

        if reflow_request.stylesheets_changed() {
            self.stylist
                .force_stylesheet_origins_dirty(Origin::Author.into());
        }

        document.flush_shadow_root_stylesheets_if_necessary(&mut self.stylist, guards.author);

        let invalidation_set = self.stylist.flush(guards);

        let changed_web_fonts =
            if need_user_agent_stylesheet_addition || reflow_request.stylesheets_changed() {
                self.font_context.invalidate_font_feature_values_map();
                // Load new @font-face rules and remove old ones if necessary.
                // TODO: Can we make the invalidation set tell us whether any @font-face rules changed?
                self.font_context.rebuild_font_face_set(
                    self.webview_id,
                    &self.stylist,
                    guards,
                    self.web_font_finished_loading_callback.clone(),
                    &reflow_request.document_context,
                )
            } else {
                WebFontSetDifference::default()
            };

        StylistStylesheetUpdate {
            invalidation_set,
            changed_web_fonts,
        }
    }

    #[servo_tracing::instrument(skip_all)]
    fn restyle_and_build_trees<'dom>(
        &mut self,
        reflow_request: &mut ReflowRequest,
        document: ServoDangerousStyleDocument<'_>,
        root_element: ServoLayoutElement<'dom>,
        image_resolver: &Arc<ImageResolver>,
        mut accessibility_damage: Option<&mut AccessibilityDamageMap<'dom>>,
    ) -> (ReflowPhasesRun, IFrameSizes, WebFontSetDifference) {
        let needs_layout =
            ReflowPhases::necessary(&reflow_request.reflow_goal).contains(ReflowPhases::Layout);
        let has_deferred_layout = self.need_box_tree_and_layout.get();
        if reflow_request.restyle.is_none() &&
            !(needs_layout && has_deferred_layout) &&
            !self.device_has_changed
        {
            return Default::default();
        }

        let mut snapshot_map = SnapshotMap::new();
        let snapshot_setter = reflow_request
            .restyle
            .as_mut()
            .map(|restyle| SnapshotSetter::new(restyle, &mut snapshot_map));

        let rayon_pool = STYLE_THREAD_POOL.lock();
        let rayon_pool = rayon_pool.pool();
        let rayon_pool = rayon_pool.as_ref();

        let device_has_changed = std::mem::replace(&mut self.device_has_changed, false);
        let dangerous_root_element = unsafe { root_element.dangerous_style_element() };
        let root_node = root_element.as_node();
        let shared_locks = document.shared_style_locks();
        let user_agent_stylesheets = get_ua_stylesheets(&shared_locks.ua_or_user);

        if device_has_changed {
            self.need_new_stacking_context_tree.set(true);
            self.need_new_display_list.set(true);
            let guards = StylesheetGuards {
                author: &shared_locks.author.read(),
                ua_or_user: &shared_locks.ua_or_user.read(),
            };
            let sheet_origins_affected_by_device_change = self
                .stylist
                .media_features_change_changed_style(&guards, self.device());
            self.stylist
                .force_stylesheet_origins_dirty(sheet_origins_affected_by_device_change);

            if let Some(mut data) = dangerous_root_element.mutate_data() {
                data.hint.insert(RestyleHint::recascade_subtree());
            }
        }

        let changed_web_fonts = if reflow_request.restyle.is_some() ||
            !self.have_added_user_agent_stylesheets ||
            device_has_changed
        {
            let guards = StylesheetGuards {
                author: &shared_locks.author.read(),
                ua_or_user: &shared_locks.ua_or_user.read(),
            };
            let mathml_stylesheet = pref!(mathml_core_enabled)
                .then(|| get_mathml_ua_stylesheet(&shared_locks.ua_or_user));
            let stylist_update = self.prepare_stylist_for_reflow(
                reflow_request,
                document,
                &guards,
                &user_agent_stylesheets,
                mathml_stylesheet,
            );
            stylist_update
                .invalidation_set
                .process_style(dangerous_root_element, Some(&snapshot_map));
            stylist_update.changed_web_fonts
        } else {
            WebFontSetDifference::default()
        };

        if let Some(snapshot_setter) = snapshot_setter.as_ref() &&
            !snapshot_setter.elements_with_snapshot.is_empty()
        {
            let snapshots = Snapshots::new(&snapshot_map);
            let quirks_mode = self.stylist.quirks_mode();
            for &snapshot_el in &snapshot_setter.elements_with_snapshot {
                let style_el = unsafe { snapshot_el.dangerous_style_element() };
                if style_el.relative_selector_search_direction().is_empty() {
                    continue;
                }
                let invalidator = RelativeSelectorInvalidator {
                    element: style_el,
                    quirks_mode,
                    snapshots: Some(&snapshots),
                    invalidated: on_relative_selector_invalidated_in_layout,
                    sibling_traversal_map: SiblingTraversalMap::default(),
                };
                invalidator.invalidate_relative_selectors_for_snapshot(&self.stylist);
                if snapshot_el.style_data().is_none() {
                    snapshot_el.unset_snapshot_flags();
                }
            }
        }

        if self.previously_highlighted_dom_node.get() != reflow_request.highlighted_dom_node {
            // Need to manually force layout to build a new display list regardless of whether the box tree
            // changed or not.
            self.need_new_display_list.set(true);
        }

        let container_queries_enabled = pref!(layout_css_container_queries_enabled);
        let (early_return, mut iframe_sizes) = {
            let guards = StylesheetGuards {
                author: &shared_locks.author.read(),
                ua_or_user: &shared_locks.ua_or_user.read(),
            };
            let layout_context = LayoutContext {
                style_context: self.build_shared_style_context(
                    guards,
                    &snapshot_map,
                    reflow_request.animation_timeline_value,
                    &reflow_request.animations,
                    match reflow_request.stylesheets_changed() {
                        true => TraversalFlags::ForCSSRuleChanges,
                        false => TraversalFlags::empty(),
                    },
                ),
                font_context: self.font_context.clone(),
                iframe_sizes: Mutex::default(),
                allow_parallel_layout: rayon_pool.is_some(),
                image_resolver: image_resolver.clone(),
                painter_id: self.webview_id.into(),
                parallelism_job_count_minimum: pref!(layout_parallelism_job_count_minimum)
                    as usize,
                parallelism_job_size_minimum: pref!(layout_parallelism_job_size_minimum) as usize,
                device_size: reflow_request.viewport_details.device_size.cast_unit(),
                has_size_containers: std::sync::atomic::AtomicBool::new(false),
                has_content_visibility_auto: std::sync::atomic::AtomicBool::new(false),
                remembered_intrinsic_sizes: self.remembered_intrinsic_sizes.clone(),
            };

            let mut dirty_root = dangerous_root_element.as_node();
            let mut traversed_style = false;
            if reflow_request.restyle.is_some() || device_has_changed {
                let _span = profile_traits::trace_span!("Styling").entered();

                let restyle_dirty_root = reflow_request
                    .restyle
                    .as_ref()
                    .and_then(|restyle| restyle.dirty_root)
                    .map(|addr| unsafe {
                        ServoLayoutNode::new(&addr)
                            .as_element()
                            .unwrap()
                            .dangerous_style_element()
                    });
                let original_dirty_root =
                    if device_has_changed || dangerous_root_element.has_dirty_descendants() {
                        if let Some(restyle_dirty_root) = restyle_dirty_root
                            && restyle_dirty_root != dangerous_root_element
                        {
                            propagate_dirty_descendants_to_root(
                                restyle_dirty_root.as_node().layout_node(),
                                root_element.as_node(),
                            );
                        }
                        dangerous_root_element
                    } else {
                        restyle_dirty_root.unwrap_or(dangerous_root_element)
                    };
                dirty_root = original_dirty_root.as_node();

                let recalc_style_traversal = RecalcStyle::new(&layout_context);
                let token = {
                    let shared = DomTraversal::<ServoDangerousStyleElement>::shared_context(
                        &recalc_style_traversal,
                    );
                    RecalcStyle::pre_traverse(original_dirty_root, shared)
                };

                if token.should_traverse() {
                    dirty_root =
                        driver::traverse_dom(&recalc_style_traversal, token, rayon_pool).as_node();
                    traversed_style = true;
                }
            }

            if layout_context.has_size_containers.load(Ordering::Relaxed) {
                self.has_size_containers.set(true);
            }

            // Stylo skips style invalidation below `display: none` (`svg > *` in `servo.css`).
            // Queue outermost `<svg>` elements affected by CSS/media changes or element snapshots
            // so `serialize_and_cache_subtree` can re-resolve nested SVG styles without reflow loops.
            if device_has_changed || reflow_request.stylesheets_changed() {
                let mut visited = FxHashSet::default();
                let mut queued = FxHashSet::default();
                queue_outermost_svgs_in_subtree(
                    root_element.as_node(),
                    image_resolver,
                    false,
                    &mut visited,
                    &mut queued,
                );
            } else if let Some(snapshot_setter) = snapshot_setter.as_ref() &&
                !snapshot_setter.elements_with_snapshot.is_empty()
            {
                let mut visited = FxHashSet::default();
                let mut queued = FxHashSet::default();
                for &snapshot_el in &snapshot_setter.elements_with_snapshot {
                    let snap_node = snapshot_el.as_node();
                    let mut enclosing_svg = None;
                    let mut current = Some(snap_node);
                    while let Some(node) = current {
                        if node.as_svg().is_some() {
                            enclosing_svg = Some(node);
                        }
                        current = unsafe { node.dangerous_flat_tree_parent() };
                    }
                    if let Some(svg_node) = enclosing_svg &&
                        svg_node.opaque() != snap_node.opaque()
                    {
                        if !svg_node
                            .as_element()
                            .is_some_and(is_element_unstyled_or_display_none) &&
                            svg_has_element_grandchildren(svg_node) &&
                            queued.insert(svg_node.opaque())
                        {
                            image_resolver.queue_svg_element_for_serialization(svg_node);
                        }
                        continue;
                    }

                    if is_element_unstyled_or_display_none(snapshot_el) {
                        continue;
                    }

                    queue_outermost_svgs_in_subtree(
                        snap_node,
                        image_resolver,
                        true,
                        &mut visited,
                        &mut queued,
                    );
                    if let Some(parent) = unsafe { snap_node.dangerous_flat_tree_parent() } {
                        let mut following_elem_siblings = Vec::new();
                        for sibling in parent
                            .flat_tree_children()
                            .skip_while(|child| child.opaque() != snap_node.opaque())
                            .skip(1)
                        {
                            if sibling.as_element().is_some() {
                                following_elem_siblings.push(sibling);
                                if following_elem_siblings.len() > 32 {
                                    break;
                                }
                            }
                        }
                        if following_elem_siblings.len() <= 32 {
                            for sibling in following_elem_siblings {
                                queue_outermost_svgs_in_subtree(
                                    sibling,
                                    image_resolver,
                                    true,
                                    &mut visited,
                                    &mut queued,
                                );
                            }
                        }
                    }
                }
            }

            let has_container_work = container_queries_enabled &&
                (self.stylist.has_container_rules() ||
                    self.device().used_container_queries() ||
                    self.has_size_containers.get() ||
                    self.device().has_container_sizes());
            let effective_needs_layout = needs_layout ||
                (has_container_work &&
                    (traversed_style || device_has_changed || has_deferred_layout));

            if !effective_needs_layout {
                if reflow_request.restyle.is_some() || device_has_changed {
                    let force_recurse = device_has_changed || reflow_request.stylesheets_changed();
                    let transfer_root = if force_recurse {
                        dangerous_root_element.as_node()
                    } else {
                        dirty_root
                    };
                    let transfer_layout_node = transfer_root.layout_node();
                    transfer_dirty_descendants_to_layout(transfer_layout_node, force_recurse);
                    let mut maybe_ancestor =
                        unsafe { transfer_layout_node.dangerous_flat_tree_parent() };
                    while let Some(ancestor) = maybe_ancestor {
                        if let Some(el) = ancestor.as_element() {
                            let style_el = unsafe { el.dangerous_style_element() };
                            if style_el.has_dirty_descendants() {
                                unsafe { style_el.unset_dirty_descendants() };
                            }
                            if traversed_style || device_has_changed || el.style_data().is_some() {
                                el.set_has_dirty_layout_descendants();
                            }
                        }
                        maybe_ancestor = unsafe { ancestor.dangerous_flat_tree_parent() };
                    }
                    if traversed_style || device_has_changed {
                        self.need_box_tree_and_layout.set(true);
                        if device_has_changed {
                            self.pending_device_has_changed_for_layout.set(true);
                        }
                    }
                }
                (Some(ReflowPhasesRun::empty()), IFrameSizes::default())
            } else if !traversed_style && !device_has_changed && !has_deferred_layout {
                (Some(ReflowPhasesRun::empty()), IFrameSizes::default())
            } else {
                let effective_device_changed =
                    device_has_changed || self.pending_device_has_changed_for_layout.replace(false);
                self.need_box_tree_and_layout.set(false);
                let effective_dirty_root = if has_deferred_layout || effective_device_changed {
                    if dirty_root != dangerous_root_element.as_node() {
                        propagate_dirty_descendants_to_root(
                            dirty_root.layout_node(),
                            root_element.as_node(),
                        );
                    }
                    dangerous_root_element.as_node()
                } else {
                    dirty_root
                };
                let damage_from_environment = if effective_device_changed {
                    LayoutDamage::Relayout
                } else {
                    LayoutDamage::empty()
                };

                let ran_layout = self.run_box_damage_and_layout(
                    &layout_context,
                    effective_dirty_root.layout_node(),
                    root_node,
                    damage_from_environment,
                    effective_device_changed,
                    rayon_pool,
                    accessibility_damage.as_mut().map(|map| &mut **map),
                );
                if layout_context
                    .has_content_visibility_auto
                    .load(Ordering::Relaxed)
                {
                    self.has_content_visibility_auto.set(true);
                }
                if !ran_layout {
                    (Some(ReflowPhasesRun::empty()), IFrameSizes::default())
                } else {
                    let sizes = std::mem::take(&mut *layout_context.iframe_sizes.lock());
                    (None, sizes)
                }
            }
        };

        if let Some(early_phases) = early_return {
            self.stylist.rule_tree().maybe_gc();
            return (early_phases, iframe_sizes, changed_web_fonts);
        }

        let cq_active = container_queries_enabled &&
            (self.stylist.has_container_rules() ||
                self.device().used_container_queries() ||
                self.has_size_containers.get() ||
                self.device().has_container_sizes());
        if cq_active {
            let mut seen_snapshots: Vec<FxHashMap<usize, ContainerQueryGeometry>> =
                Vec::with_capacity(MAX_CONTAINER_QUERY_PASSES + 1);
            for pass in 0..=MAX_CONTAINER_QUERY_PASSES {
                let (raw_sizes, new_states) =
                    collect_container_query_geometry(self.fragment_tree.borrow().as_deref());
                self.has_size_containers.set(!new_states.is_empty());
                let changed_ids =
                    diff_container_query_states(&self.container_query_states.borrow(), &new_states);
                self.stylist.device().set_container_sizes(raw_sizes);
                *self.container_query_states.borrow_mut() = new_states.clone();

                if changed_ids.is_empty() || pass == MAX_CONTAINER_QUERY_PASSES {
                    break;
                }
                if !self.stylist.has_container_rules() && !self.device().used_container_queries() {
                    break;
                }
                if seen_snapshots.iter().any(|prev| prev == &new_states) {
                    break;
                }
                seen_snapshots.push(new_states);

                if !mark_container_subtrees_for_restyle(root_node, &changed_ids) {
                    break;
                }

                let pass_snapshot_map = SnapshotMap::new();
                let pass_guards = StylesheetGuards {
                    author: &shared_locks.author.read(),
                    ua_or_user: &shared_locks.ua_or_user.read(),
                };
                let pass_context = LayoutContext {
                    style_context: self.build_shared_style_context(
                        pass_guards,
                        &pass_snapshot_map,
                        reflow_request.animation_timeline_value,
                        &reflow_request.animations,
                        TraversalFlags::empty(),
                    ),
                    font_context: self.font_context.clone(),
                    iframe_sizes: Mutex::default(),
                    allow_parallel_layout: rayon_pool.is_some(),
                    image_resolver: image_resolver.clone(),
                    painter_id: self.webview_id.into(),
                    parallelism_job_count_minimum: pref!(layout_parallelism_job_count_minimum)
                        as usize,
                    parallelism_job_size_minimum: pref!(layout_parallelism_job_size_minimum)
                        as usize,
                    device_size: reflow_request.viewport_details.device_size.cast_unit(),
                    has_size_containers: std::sync::atomic::AtomicBool::new(false),
                    has_content_visibility_auto: std::sync::atomic::AtomicBool::new(false),
                    remembered_intrinsic_sizes: self.remembered_intrinsic_sizes.clone(),
                };

                let pass_dirty_root = {
                    let recalc_style_traversal = RecalcStyle::new(&pass_context);
                    let token = {
                        let shared = DomTraversal::<ServoDangerousStyleElement>::shared_context(
                            &recalc_style_traversal,
                        );
                        RecalcStyle::pre_traverse(dangerous_root_element, shared)
                    };
                    if !token.should_traverse() {
                        break;
                    }
                    driver::traverse_dom(&recalc_style_traversal, token, rayon_pool).as_node()
                };

                if pass_context.has_size_containers.load(Ordering::Relaxed) {
                    self.has_size_containers.set(true);
                }

                let pass_ran_layout = self.run_box_damage_and_layout(
                    &pass_context,
                    pass_dirty_root.layout_node(),
                    root_node,
                    LayoutDamage::empty(),
                    false,
                    rayon_pool,
                    accessibility_damage.as_mut().map(|map| &mut **map),
                );
                iframe_sizes.extend(std::mem::take(&mut *pass_context.iframe_sizes.lock()));
                if !pass_ran_layout {
                    break;
                }
            }
        }

        if self.debug.is_enabled(DiagnosticsLoggingOption::StyleTree) {
            println!(
                "{:?}",
                ShowSubtreeDataAndPrimaryValues(dangerous_root_element.as_node())
            );
        }
        if self.debug.is_enabled(DiagnosticsLoggingOption::RuleTree) {
            let guards = StylesheetGuards {
                author: &shared_locks.author.read(),
                ua_or_user: &shared_locks.ua_or_user.read(),
            };
            self.stylist.rule_tree().dump_stdout(&guards);
        }

        // GC the rule tree if some heuristics are met.
        self.stylist.rule_tree().maybe_gc();

        (ReflowPhasesRun::RanLayout, iframe_sizes, changed_web_fonts)
    }

    #[expect(clippy::too_many_arguments)]
    fn refresh_scroll_driven_animations<'dom>(
        &mut self,
        reflow_request: &ReflowRequest,
        document: ServoDangerousStyleDocument<'_>,
        root_element: ServoLayoutElement<'dom>,
        image_resolver: &Arc<ImageResolver>,
        mut accessibility_damage: Option<&mut AccessibilityDamageMap<'dom>>,
        iframe_sizes: &mut IFrameSizes,
    ) -> bool {
        self.scroll_driven_update_pending.set(false);
        if !reflow_request.animations.has_scroll_driven_animations() {
            return false;
        }

        if (self.stacking_context_tree.borrow().is_none() ||
            self.need_new_stacking_context_tree.get()) &&
            self.fragment_tree.borrow().is_some()
        {
            self.need_new_display_list.set(true);
            self.build_stacking_context_tree(reflow_request.viewport_details);
        }

        let updates = {
            let fragment_tree = self.fragment_tree.borrow();
            let stacking_context_tree = self.stacking_context_tree.borrow();
            let (Some(fragment_tree), Some(stacking_context_tree)) =
                (fragment_tree.as_deref(), stacking_context_tree.as_ref())
            else {
                return false;
            };
            crate::scroll_driven_animations::compute_scroll_driven_updates(
                fragment_tree,
                &stacking_context_tree.paint_info.scroll_tree,
                self.id,
                &reflow_request.animations,
            )
        };

        let changed_nodes = reflow_request
            .animations
            .update_scroll_driven_progress(&updates);
        if changed_nodes.is_empty() {
            return false;
        }

        let changed_ids: FxHashSet<usize> = changed_nodes.iter().map(|node| node.0).collect();
        let root_node = root_element.as_node();
        if !mark_scroll_driven_nodes_for_restyle(root_node, &changed_ids) {
            return false;
        }

        let rayon_pool = STYLE_THREAD_POOL.lock();
        let rayon_pool = rayon_pool.pool();
        let rayon_pool = rayon_pool.as_ref();
        let dangerous_root_element = unsafe { root_element.dangerous_style_element() };
        let shared_locks = document.shared_style_locks();

        let pass_snapshot_map = SnapshotMap::new();
        let pass_guards = StylesheetGuards {
            author: &shared_locks.author.read(),
            ua_or_user: &shared_locks.ua_or_user.read(),
        };
        let pass_context = LayoutContext {
            style_context: self.build_shared_style_context(
                pass_guards,
                &pass_snapshot_map,
                reflow_request.animation_timeline_value,
                &reflow_request.animations,
                TraversalFlags::empty(),
            ),
            font_context: self.font_context.clone(),
            iframe_sizes: Mutex::default(),
            allow_parallel_layout: rayon_pool.is_some(),
            image_resolver: image_resolver.clone(),
            painter_id: self.webview_id.into(),
            parallelism_job_count_minimum: pref!(layout_parallelism_job_count_minimum) as usize,
            parallelism_job_size_minimum: pref!(layout_parallelism_job_size_minimum) as usize,
            device_size: reflow_request.viewport_details.device_size.cast_unit(),
            has_size_containers: std::sync::atomic::AtomicBool::new(false),
            has_content_visibility_auto: std::sync::atomic::AtomicBool::new(false),
            remembered_intrinsic_sizes: self.remembered_intrinsic_sizes.clone(),
        };

        let pass_dirty_root = {
            let recalc_style_traversal = RecalcStyle::new(&pass_context);
            let token = {
                let shared = DomTraversal::<ServoDangerousStyleElement>::shared_context(
                    &recalc_style_traversal,
                );
                RecalcStyle::pre_traverse(dangerous_root_element, shared)
            };
            if !token.should_traverse() {
                return false;
            }
            driver::traverse_dom(&recalc_style_traversal, token, rayon_pool).as_node()
        };

        let pass_ran_layout = self.run_box_damage_and_layout(
            &pass_context,
            pass_dirty_root.layout_node(),
            root_node,
            LayoutDamage::empty(),
            false,
            rayon_pool,
            accessibility_damage.as_mut().map(|map| &mut **map),
        );
        iframe_sizes.extend(std::mem::take(&mut *pass_context.iframe_sizes.lock()));
        if pass_ran_layout || self.need_new_stacking_context_tree.get() {
            self.need_new_display_list.set(true);
            self.build_stacking_context_tree(reflow_request.viewport_details);
        }
        true
    }

    #[expect(clippy::too_many_arguments)]
    fn run_box_damage_and_layout<'dom>(
        &self,
        layout_context: &LayoutContext<'_>,
        dirty_root: ServoLayoutNode<'dom>,
        root_node: ServoLayoutNode<'dom>,
        damage_from_environment: LayoutDamage,
        effective_device_changed: bool,
        rayon_pool: Option<&rayon::ThreadPool>,
        mut accessibility_damage: Option<&mut AccessibilityDamageMap<'dom>>,
    ) -> bool {
        let mut box_tree = self.box_tree.borrow_mut();
        let mut layout_roots = Vec::new();
        let damage = {
            let box_tree = &mut *box_tree;
            let mut compute_damage_and_build_box_tree = || {
                compute_damage_and_rebuild_box_tree(
                    box_tree,
                    layout_context,
                    dirty_root,
                    root_node,
                    damage_from_environment,
                    &mut layout_roots,
                )
            };

            if let Some(pool) = rayon_pool {
                pool.install(compute_damage_and_build_box_tree)
            } else {
                compute_damage_and_build_box_tree()
            }
        };
        let damage = if effective_device_changed {
            damage |
                LayoutDamage::Relayout |
                LayoutDamage::RebuildStackingContextTree |
                LayoutDamage::Repaint
        } else {
            damage
        };

        if damage.contains(LayoutDamage::RebuildStackingContextTree) {
            self.need_new_stacking_context_tree.set(true);
        }
        if damage.contains(LayoutDamage::Repaint) {
            self.need_new_display_list.set(true);
        }

        let mut insert_accessibility_damage_if_necessary = |node: ServoLayoutNode<'dom>| {
            if let Some(map) = accessibility_damage.as_mut() {
                map.entry(node.opaque())
                    .or_insert((node, AccessibilityDamage::empty()))
                    .1
                    .insert(AccessibilityDamage::Layout);
            }
        };

        if !damage.contains(LayoutDamage::Relayout) {
            if damage.contains(LayoutDamage::RecalculateOverflow) {
                assert!(self.need_new_display_list.get());
                assert!(self.need_new_stacking_context_tree.get());
                self.fragment_tree
                    .borrow()
                    .as_ref()
                    .expect("Should always have a FragmentTree when layout unnecessary")
                    .clear_scrollable_overflow();
            }

            if !damage.contains(LayoutDamage::DescendantCollectedAsLayoutRoot) {
                return false;
            }

            debug_assert!(!layout_roots.is_empty());

            for layout_root in &layout_roots {
                insert_accessibility_damage_if_necessary(layout_root.node());
            }

            if layout_roots
                .iter()
                .all(|layout_root| layout_root.try_layout(layout_context))
            {
                return true;
            }

            // LayoutRoot layout has failed and now the layout root and descendants may have
            // been only partially laid out. As the next step is to do a full `FragmentTree`
            // layout, we need to ensure that none of the partial layout results corrupt
            // the upcoming full layout.
            for layout_root in layout_roots {
                layout_root.handle_failed_layout_root_layout();
            }
        }

        insert_accessibility_damage_if_necessary(root_node);

        let box_tree = &*box_tree;
        let viewport_size = self.stylist.device().au_viewport_size();
        let run_layout = || {
            box_tree
                .as_ref()
                .unwrap()
                .layout(layout_context, viewport_size)
        };
        let fragment_tree = Rc::new(if let Some(pool) = rayon_pool {
            pool.install(run_layout)
        } else {
            run_layout()
        });

        *self.fragment_tree.borrow_mut() = Some(fragment_tree);
        true
    }

    fn ensure_stacking_context_tree_if_dirty(&self) {
        if !self.need_new_stacking_context_tree.get() {
            return;
        }
        if self.fragment_tree.borrow().is_none() {
            return;
        }
        let Some(viewport_details) = self
            .stacking_context_tree
            .borrow()
            .as_ref()
            .map(|tree| tree.paint_info.viewport_details)
        else {
            return;
        };
        self.need_new_display_list.set(true);
        self.build_stacking_context_tree(viewport_details);
    }

    fn build_stacking_context_tree_for_reflow(&self, reflow_request: &ReflowRequest) -> bool {
        if !ReflowPhases::necessary(&reflow_request.reflow_goal)
            .contains(ReflowPhases::StackingContextTreeConstruction)
        {
            return false;
        }
        if !self.need_new_stacking_context_tree.get() {
            return false;
        }

        self.build_stacking_context_tree(reflow_request.viewport_details)
    }

    #[servo_tracing::instrument(name = "Stacking Context Tree Construction", skip_all)]
    fn build_stacking_context_tree(&self, viewport_details: ViewportDetails) -> bool {
        let Some(fragment_tree) = &*self.fragment_tree.borrow() else {
            return false;
        };

        let mut stacking_context_tree = self.stacking_context_tree.borrow_mut();
        let old_scroll_offsets = stacking_context_tree
            .as_ref()
            .map(|tree| tree.paint_info.scroll_tree.scroll_offsets());

        // This will be done during `StackingContextTree::new` below
        self.need_containing_block_calculation.set(false);

        // Build the StackingContextTree. This turns the `FragmentTree` into a
        // tree of fragments in CSS painting order and also creates all
        // applicable spatial and clip nodes.
        let mut new_stacking_context_tree = StackingContextTree::new(
            fragment_tree,
            viewport_details,
            self.id.into(),
            !self.have_ever_generated_display_list.get(),
            &self.debug,
        );

        // When a new StackingContextTree is built, it contains a freshly built
        // ScrollTree. We want to preserve any existing scroll offsets in that tree,
        // adjusted by any new scroll constraints.
        if let Some(old_scroll_offsets) = old_scroll_offsets {
            new_stacking_context_tree
                .paint_info
                .scroll_tree
                .set_all_scroll_offsets(&old_scroll_offsets);
        }

        let snapped_updates = new_stacking_context_tree
            .paint_info
            .scroll_tree
            .snap_mandatory_nodes();
        for (external_scroll_id, offset) in snapped_updates {
            self.paint_api.scroll_node_by_delta(
                self.webview_id,
                self.id.into(),
                offset,
                external_scroll_id,
            );
            if self.accessibility_active() &&
                let Some(accessibility_tree) = self.accessibility_tree.borrow_mut().as_mut()
            {
                accessibility_tree.add_pending_scroll_update(external_scroll_id, offset);
                self.set_force_accessibility_update_if_active();
            }
        }

        if self.debug.is_enabled(DiagnosticsLoggingOption::ScrollTree) {
            new_stacking_context_tree
                .paint_info
                .scroll_tree
                .debug_print();
        }

        *stacking_context_tree = Some(new_stacking_context_tree);

        // The stacking context tree is up-to-date again.
        self.need_new_stacking_context_tree.set(false);
        assert!(self.need_new_display_list.get());

        true
    }

    /// Build the display list for the current layout and send it to the renderer. If no display
    /// list is built, returns false.
    #[servo_tracing::instrument(name = "Display List Construction", skip_all)]
    fn build_display_list(
        &self,
        reflow_request: &ReflowRequest,
        image_resolver: &Arc<ImageResolver>,
        reflow_statistics: &mut ReflowStatistics,
    ) -> bool {
        if !ReflowPhases::necessary(&reflow_request.reflow_goal)
            .contains(ReflowPhases::DisplayListConstruction)
        {
            return false;
        }
        let Some(fragment_tree) = &*self.fragment_tree.borrow() else {
            return false;
        };
        let mut stacking_context_tree = self.stacking_context_tree.borrow_mut();
        let Some(stacking_context_tree) = stacking_context_tree.as_mut() else {
            return false;
        };

        // If a non-display-list-generating reflow updated layout in a previous refow, we
        // cannot skip display list generation here the next time a display list is
        // requested.
        if !self.need_new_display_list.get() {
            return false;
        }

        // TODO: Eventually this should be set when `paint_info` is created, but that requires
        // ensuring that the Epoch is passed to any method that can creates `StackingContextTree`.
        stacking_context_tree.paint_info.epoch = reflow_request.epoch;

        let mut paint_timing_handler = self.paint_timing_handler.borrow_mut();
        // This ensures that we only create the PaintTimingHandler once per layout thread.
        let paint_timing_handler = match paint_timing_handler.as_mut() {
            Some(paint_timing_handler) => paint_timing_handler,
            None => {
                *paint_timing_handler = Some(PaintTimingHandler::new(
                    stacking_context_tree
                        .paint_info
                        .viewport_details
                        .layout_size(),
                ));
                paint_timing_handler.as_mut().unwrap()
            },
        };

        let active_band = self.viewport_active_band.get();
        let mut culled_display_items = 0u64;
        let built_display_list = DisplayListBuilder::build(
            stacking_context_tree,
            fragment_tree,
            image_resolver.clone(),
            self.device().device_pixel_ratio(),
            reflow_request.highlighted_dom_node,
            &self.debug,
            paint_timing_handler,
            reflow_statistics,
            reflow_request.frame_focused,
            self.is_iframe,
            active_band,
            &mut culled_display_items,
        );
        self.last_display_list_cull_band.set(active_band);
        self.culled_display_items_count.set(culled_display_items);

        stacking_context_tree.paint_info.paint_timing_info = reflow_request.paint_timing_info;
        stacking_context_tree.paint_info.paint_timing_report = paint_timing_handler
            .mark_paint_timing(
                reflow_request.paint_timing_eligible,
                reflow_request.halt_lcp,
            );

        if let Some(lcp_candidate) = paint_timing_handler.largest_contentful_paint_candidate() {
            stacking_context_tree.paint_info.lcp_candidate =
                Some((lcp_candidate.id, lcp_candidate.area));
        } else {
            stacking_context_tree.paint_info.lcp_candidate = None;
        }

        // Paint only needs the IDs in order to attach a paint time to them; the records
        // themselves go to script on the `ReflowResult`.
        let container_timing_records = paint_timing_handler.take_container_timing_records();
        stacking_context_tree.paint_info.container_timing_candidates = container_timing_records
            .iter()
            .map(|record| record.id)
            .collect();
        *self.pending_container_timing_records.borrow_mut() = container_timing_records;

        self.paint_api.send_display_list(
            self.webview_id,
            &stacking_context_tree.paint_info,
            built_display_list,
        );

        let (keys, instance_keys) = self
            .font_context
            .collect_unused_webrender_resources(false /* all */);
        self.paint_api
            .remove_unused_font_resources(self.webview_id.into(), keys, instance_keys);
        self.last_display_list_was_empty.set(false);
        self.have_ever_generated_display_list.set(true);
        self.need_new_display_list.set(false);
        self.previously_highlighted_dom_node
            .set(reflow_request.highlighted_dom_node);
        true
    }

    fn set_scroll_offset_from_script(
        &self,
        external_scroll_id: ExternalScrollId,
        offset: LayoutVector2D,
        intent: SnapScrollIntent,
    ) -> bool {
        let mut stacking_context_tree = self.stacking_context_tree.borrow_mut();
        let Some(stacking_context_tree) = stacking_context_tree.as_mut() else {
            return false;
        };

        let snapped_offset = stacking_context_tree
            .paint_info
            .scroll_tree
            .compute_snapped_offset_for_node(external_scroll_id, offset, intent);

        if let Some(offset) = stacking_context_tree
            .paint_info
            .scroll_tree
            .set_scroll_offset_for_node_with_external_scroll_id(
                external_scroll_id,
                snapped_offset,
                ScrollType::Script,
            )
        {
            self.paint_api.scroll_node_by_delta(
                self.webview_id,
                self.id.into(),
                offset,
                external_scroll_id,
            );

            if self.accessibility_active() &&
                let Some(accessibility_tree) = self.accessibility_tree.borrow_mut().as_mut()
            {
                accessibility_tree.add_pending_scroll_update(external_scroll_id, offset);

                // Ensure the scroll updates are applied in the accessibility tree and sent to the
                // embedder, even if there are no other changes which affect the accessibility tree.
                self.set_force_accessibility_update_if_active();
            }
            true
        } else {
            false
        }
    }

    /// Returns profiling information which is passed to the time profiler.
    fn profiler_metadata(&self) -> Option<TimerMetadata> {
        Some(TimerMetadata {
            url: self.url.to_string(),
            iframe: if self.is_iframe {
                TimerMetadataFrameType::IFrame
            } else {
                TimerMetadataFrameType::RootWindow
            },
            incremental: if self.have_ever_generated_display_list.get() {
                TimerMetadataReflowType::Incremental
            } else {
                TimerMetadataReflowType::FirstReflow
            },
        })
    }

    /// Clear all cached layout trees and send an empty display list to paint (if necessary).
    fn maybe_clear_layout_trees_and_send_empty_display_list(
        &self,
        reflow_request: &ReflowRequest,
    ) -> Option<ReflowResult> {
        // Clear layout trees.
        self.box_tree.borrow_mut().take();
        self.fragment_tree.borrow_mut().take();
        self.stacking_context_tree.borrow_mut().take();
        self.need_new_display_list.set(false);
        self.need_box_tree_and_layout.set(false);
        self.pending_device_has_changed_for_layout.set(false);

        // If the last display list was also empty a new one is not necessary.
        if self.last_display_list_was_empty.get() {
            return None;
        }

        // Send empty display list.
        let paint_info = PaintDisplayListInfo::new(
            reflow_request.viewport_details,
            Size2D::zero(),
            self.id.into(),
            reflow_request.epoch,
            AxesScrollSensitivity {
                x: ScrollType::InputEvents | ScrollType::Script,
                y: ScrollType::InputEvents | ScrollType::Script,
            },
            !self.have_ever_generated_display_list.get(),
        );
        let mut builder = webrender_api::DisplayListBuilder::new(paint_info.pipeline_id);
        builder.begin();
        let (_, empty_display_list) = builder.end();

        self.paint_api
            .send_display_list(self.webview_id, &paint_info, empty_display_list);
        self.last_display_list_was_empty.set(true);
        self.have_ever_generated_display_list.set(true);

        Some(ReflowResult {
            reflow_phases_run: ReflowPhasesRun::BuiltDisplayList,
            ..Default::default()
        })
    }

    pub(crate) fn ensure_containing_block_calculation(&self) {
        if !self.need_containing_block_calculation.get() {
            return;
        }
        let fragment_tree = self.fragment_tree.borrow();
        fragment_tree.as_ref().expect("missing fragment tree").find(
            |fragment, _level, content_rect| {
                fragment.set_cumulative_content_rect(content_rect);
                None::<()>
            },
        );
        self.need_containing_block_calculation.set(false)
    }
}

fn to_accessibility_damage_map<'dom>(
    damage_from_dom: Option<Vec<(TrustedNodeAddress, AccessibilityDamage)>>,
) -> Option<AccessibilityDamageMap<'dom>> {
    damage_from_dom.map(|vec| {
        vec.into_iter()
            .map(|(address, damage)| {
                let node = unsafe { ServoLayoutNode::new(&address) };
                (node.opaque(), (node, damage))
            })
            .collect()
    })
}

fn get_ua_stylesheets(shared_lock: &SharedRwLock) -> Rc<UserAgentStylesheets> {
    // There is an assumption here that there is only a single ScriptThread per thread, which
    // is currently the case in Servo. If this were to change, these user agent stylesheets
    // would need to be managed by the ScriptThread instance.
    thread_local! {
        static USER_AGENT_STYLESHEETS: OnceCell<Rc<UserAgentStylesheets>> = const { OnceCell::new() };
    }

    fn parse_ua_stylesheet(
        shared_lock: &SharedRwLock,
        filename: &str,
        content: &[u8],
    ) -> DocumentStyleSheet {
        let url = Url::parse(&format!("chrome://resources/{filename}")).unwrap_or_else(|_| {
            panic!("Could not parse user stylesheet URL: {filename}");
        });
        DocumentStyleSheet::new(ServoArc::new(Stylesheet::from_bytes(
            content,
            url.into(),
            None,
            None,
            Origin::UserAgent,
            ServoArc::new(shared_lock.wrap(MediaList::empty())),
            shared_lock.clone(),
            None,
            None,
            QuirksMode::NoQuirks,
        )))
    }

    USER_AGENT_STYLESHEETS.with(|user_stylesheets| {
        user_stylesheets
            .get_or_init(|| {
                // FIXME: presentational-hints.css should be at author origin with zero specificity.
                //        (Does it make a difference?)
                let user_agent_stylesheets = vec![
                    parse_ua_stylesheet(shared_lock, "user-agent.css", USER_AGENT_CSS),
                    parse_ua_stylesheet(shared_lock, "servo.css", SERVO_CSS),
                    parse_ua_stylesheet(
                        shared_lock,
                        "presentational-hints.css",
                        PRESENTATIONAL_HINTS_CSS,
                    ),
                ];

                let html_mode_stylesheet =
                    parse_ua_stylesheet(shared_lock, "html-mode.css", HTML_MODE_CSS);

                let quirks_mode_stylesheet =
                    parse_ua_stylesheet(shared_lock, "quirks-mode.css", QUIRKS_MODE_CSS);

                let iso_8859_8_stylesheet =
                    parse_ua_stylesheet(shared_lock, "iso-8859-8.css", ISO_8859_8_CSS);

                Rc::new(UserAgentStylesheets {
                    user_agent_stylesheets,
                    html_mode_stylesheet,
                    quirks_mode_stylesheet,
                    iso_8859_8_stylesheet,
                })
            })
            .clone()
    })
}

/// Returns the lazily-parsed MathML Core user-agent stylesheet (parsed only once
/// `mathml_core_enabled` and `layout.css.math-properties.enabled` are active).
fn get_mathml_ua_stylesheet(shared_lock: &SharedRwLock) -> DocumentStyleSheet {
    thread_local! {
        static MATHML_UA_STYLESHEET: OnceCell<DocumentStyleSheet> = const { OnceCell::new() };
    }
    MATHML_UA_STYLESHEET.with(|cell| {
        cell.get_or_init(|| {
            let url = Url::parse("chrome://resources/mathml.css")
                .expect("Could not parse user stylesheet URL: mathml.css");
            DocumentStyleSheet::new(ServoArc::new(Stylesheet::from_bytes(
                MATHML_CSS,
                url.into(),
                None,
                None,
                Origin::UserAgent,
                ServoArc::new(shared_lock.wrap(MediaList::empty())),
                shared_lock.clone(),
                None,
                None,
                QuirksMode::NoQuirks,
            )))
        })
        .clone()
    })
}

/// This structure holds the user-agent stylesheets.
pub struct UserAgentStylesheets {
    /// The user agent stylesheets.
    pub user_agent_stylesheets: Vec<DocumentStyleSheet>,
    /// The user agent stylesheet for HTML documents.
    pub html_mode_stylesheet: DocumentStyleSheet,
    /// The quirks mode stylesheet.
    pub quirks_mode_stylesheet: DocumentStyleSheet,
    /// The user agent stylesheet for documents that use the ISO-8859-8 encoding.
    pub iso_8859_8_stylesheet: DocumentStyleSheet,
}

struct RegisteredPainterImpl {
    painter: Box<dyn Painter>,
    name: Atom,
    // FIXME: Should be a PrecomputedHashMap.
    properties: style::FxHashMap<Atom, PropertyId>,
}

impl SpeculativePainter for RegisteredPainterImpl {
    fn speculatively_draw_a_paint_image(
        &self,
        properties: Vec<(Atom, String)>,
        arguments: Vec<String>,
    ) {
        self.painter
            .speculatively_draw_a_paint_image(properties, arguments);
    }
}

impl RegisteredSpeculativePainter for RegisteredPainterImpl {
    fn properties(&self) -> &style::FxHashMap<Atom, PropertyId> {
        &self.properties
    }
    fn name(&self) -> Atom {
        self.name.clone()
    }
}

impl Painter for RegisteredPainterImpl {
    fn draw_a_paint_image(
        &self,
        size: Size2D<f32, CSSPixel>,
        device_pixel_ratio: Scale<f32, CSSPixel, DevicePixel>,
        properties: Vec<(Atom, String)>,
        arguments: Vec<String>,
    ) -> Result<DrawAPaintImageResult, PaintWorkletError> {
        self.painter
            .draw_a_paint_image(size, device_pixel_ratio, properties, arguments)
    }
}

struct RegisteredPaintersImpl(HashMap<Atom, RegisteredPainterImpl>);

impl RegisteredSpeculativePainters for RegisteredPaintersImpl {
    fn get(&self, name: &Atom) -> Option<&dyn RegisteredSpeculativePainter> {
        self.0
            .get(name)
            .map(|painter| painter as &dyn RegisteredSpeculativePainter)
    }
}

struct LayoutFontMetricsProvider(Arc<FontContext>);

impl FontMetricsProvider for LayoutFontMetricsProvider {
    fn query_font_metrics(
        &self,
        _vertical: bool,
        font: &Font,
        base_size: CSSPixelLength,
        _flags: QueryFontMetricsFlags,
    ) -> FontMetrics {
        let font_context = &self.0;
        let font_group = self
            .0
            .font_group_with_size(ServoArc::new(font.clone()), base_size.into());

        let Some(first_font_metrics) = font_group
            .first(font_context)
            .map(|font| font.metrics().clone())
        else {
            return Default::default();
        };

        // Only use the x-height of this font if it is non-zero. Some fonts return
        // inaccurate metrics, which shouldn't be used.
        let x_height = Some(first_font_metrics.x_height)
            .filter(|x_height| !x_height.is_zero())
            .map(CSSPixelLength::from);

        let zero_advance_measure = first_font_metrics
            .zero_horizontal_advance
            .or_else(|| {
                font_group
                    .find_by_codepoint(font_context, '0', None, Language::UNKNOWN)?
                    .metrics()
                    .zero_horizontal_advance
            })
            .map(CSSPixelLength::from);

        let ic_width = first_font_metrics
            .ic_horizontal_advance
            .or_else(|| {
                font_group
                    .find_by_codepoint(font_context, '\u{6C34}', None, Language::UNKNOWN)?
                    .metrics()
                    .ic_horizontal_advance
            })
            .map(CSSPixelLength::from);

        FontMetrics {
            x_height,
            zero_advance_measure,
            cap_height: None,
            ic_width,
            ascent: first_font_metrics.ascent.into(),
            script_percent_scale_down: None,
            script_script_percent_scale_down: None,
        }
    }

    fn base_size_for_generic(&self, generic: GenericFontFamily) -> Length {
        Length::new(match generic {
            GenericFontFamily::Monospace => pref!(fonts_default_monospace_size),
            _ => pref!(fonts_default_size),
        } as f32)
        .max(Length::new(0.0))
    }
}

impl Debug for LayoutFontMetricsProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("LayoutFontMetricsProvider").finish()
    }
}

fn mark_dirty_descendants_up_to_root(start: ServoLayoutNode<'_>) {
    let mut current = Some(start);
    while let Some(node) = current {
        if let Some(el) = node.as_element() {
            let style_el = unsafe { el.dangerous_style_element() };
            if !style_el.has_dirty_descendants() {
                unsafe { style_el.set_dirty_descendants() };
            }
        }
        current = unsafe { node.dangerous_flat_tree_parent() };
    }
}

fn on_relative_selector_invalidated_in_layout(
    anchor: ServoDangerousStyleElement<'_>,
    result: &InvalidationResult,
) {
    if result.has_invalidated_self() ||
        result.has_invalidated_descendants() ||
        result.has_invalidated_siblings()
    {
        mark_dirty_descendants_up_to_root(anchor.as_node().layout_node());
        if result.has_invalidated_siblings() &&
            let Some(parent) = anchor.as_node().parent_element_or_host()
        {
            mark_dirty_descendants_up_to_root(parent.as_node().layout_node());
        }
    }
}

fn propagate_dirty_descendants_to_root(
    node: ServoLayoutNode<'_>,
    root_node: ServoLayoutNode<'_>,
) {
    let mut ancestors = Vec::new();
    let mut current = Some(node);
    let mut reached_root = false;
    while let Some(n) = current {
        ancestors.push(n);
        if n == root_node {
            reached_root = true;
            break;
        }
        current = unsafe { n.dangerous_flat_tree_parent() };
    }
    if reached_root {
        for ancestor in ancestors {
            if let Some(el) = ancestor.as_element() {
                let style_el = unsafe { el.dangerous_style_element() };
                if !style_el.has_dirty_descendants() {
                    unsafe { style_el.set_dirty_descendants() };
                }
            }
        }
    }
}

fn collect_container_query_geometry(
    fragment_tree: Option<&FragmentTree>,
) -> (
    style::FxHashMap<usize, UntypedSize2D<Au>>,
    FxHashMap<usize, ContainerQueryGeometry>,
) {
    fn visit_box_fragment(
        box_fragment: &BoxFragment,
        raw_sizes: &mut style::FxHashMap<usize, UntypedSize2D<Au>>,
        states: &mut FxHashMap<usize, ContainerQueryGeometry>,
    ) {
        if let Some(tag) = box_fragment.base.tag &&
            tag.pseudo_element_chain.is_empty()
        {
            let flags = box_fragment.base.flags;
            let style = box_fragment.style();
            if style.contains_inline_size(flags) {
                let size = box_fragment.content_rect().size;
                let constrained = if style.contains_block_size(flags) {
                    UntypedSize2D::new(Some(size.width), Some(size.height))
                } else if style.writing_mode.is_horizontal() {
                    UntypedSize2D::new(Some(size.width), None)
                } else {
                    UntypedSize2D::new(None, Some(size.height))
                };
                raw_sizes
                    .entry(tag.node.0)
                    .or_insert_with(|| UntypedSize2D::new(size.width, size.height));
                states
                    .entry(tag.node.0)
                    .or_insert(ContainerQueryGeometry { size: constrained });
            }
        }
        for child in &box_fragment.children {
            visit_fragment(child, raw_sizes, states);
        }
    }

    fn visit_fragment(
        fragment: &Fragment,
        raw_sizes: &mut style::FxHashMap<usize, UntypedSize2D<Au>>,
        states: &mut FxHashMap<usize, ContainerQueryGeometry>,
    ) {
        match fragment {
            Fragment::Box(box_fragment) | Fragment::Float(box_fragment) => {
                visit_box_fragment(box_fragment, raw_sizes, states);
            },
            Fragment::LayoutRoot(layout_root) => {
                let box_fragment = layout_root.inner_box_fragment();
                visit_box_fragment(&box_fragment, raw_sizes, states);
            },
            Fragment::Positioning(positioning) => {
                for child in &positioning.children {
                    visit_fragment(child, raw_sizes, states);
                }
            },
            Fragment::AbsoluteOrFixedPositionedPlaceholder(_) |
            Fragment::Text(_) |
            Fragment::Image(_) |
            Fragment::IFrame(_) => {},
        }
    }

    let mut raw_sizes = style::FxHashMap::default();
    let mut states = FxHashMap::default();
    if let Some(tree) = fragment_tree {
        for fragment in &tree.root_fragments {
            visit_fragment(fragment, &mut raw_sizes, &mut states);
        }
    }
    (raw_sizes, states)
}

fn diff_container_query_states(
    previous: &FxHashMap<usize, ContainerQueryGeometry>,
    current: &FxHashMap<usize, ContainerQueryGeometry>,
) -> FxHashSet<usize> {
    let mut changed = FxHashSet::default();
    for (&id, state) in current {
        if previous.get(&id) != Some(state) {
            changed.insert(id);
        }
    }
    for &id in previous.keys() {
        if !current.contains_key(&id) {
            changed.insert(id);
        }
    }
    changed
}

fn mark_scroll_driven_nodes_for_restyle<'dom>(
    root_node: ServoLayoutNode<'dom>,
    changed_ids: &FxHashSet<usize>,
) -> bool {
    if changed_ids.is_empty() {
        return false;
    }
    let mut stack = vec![root_node];
    let mut remaining = changed_ids.len();
    let mut any_marked = false;
    while let Some(node) = stack.pop() {
        if changed_ids.contains(&node.opaque().0) {
            if let Some(el) = node.as_element() {
                let style_el = unsafe { el.dangerous_style_element() };
                if let Some(mut data) = style_el.mutate_data() {
                    data.hint.insert(
                        RestyleHint::RESTYLE_SELF | RestyleHint::RESTYLE_PSEUDOS,
                    );
                    any_marked = true;
                }
                propagate_dirty_descendants_to_root(node, root_node);
            }
            remaining -= 1;
            if remaining == 0 {
                break;
            }
        }
        stack.extend(node.flat_tree_children());
    }
    any_marked
}

fn mark_container_subtrees_for_restyle<'dom>(
    root_node: ServoLayoutNode<'dom>,
    changed_ids: &FxHashSet<usize>,
) -> bool {
    if changed_ids.is_empty() {
        return false;
    }
    let mut stack = vec![root_node];
    let mut remaining = changed_ids.len();
    let mut any_marked = false;
    while let Some(node) = stack.pop() {
        if changed_ids.contains(&node.opaque().0) {
            if let Some(el) = node.as_element() {
                let style_el = unsafe { el.dangerous_style_element() };
                if let Some(mut data) = style_el.mutate_data() {
                    data.hint
                        .insert(RestyleHint::RESTYLE_DESCENDANTS | RestyleHint::RESTYLE_PSEUDOS);
                    any_marked = true;
                }
                propagate_dirty_descendants_to_root(node, root_node);
            }
            remaining -= 1;
            if remaining == 0 {
                break;
            }
        }
        stack.extend(node.flat_tree_children());
    }
    any_marked
}

fn transfer_dirty_descendants_to_layout(node: ServoLayoutNode<'_>, force_recurse: bool) {
    let mut stack = vec![node];
    while let Some(current) = stack.pop() {
        let Some(element) = current.as_element() else {
            continue;
        };
        let style_el = unsafe { element.dangerous_style_element() };
        let had_dirty_descendants = style_el.has_dirty_descendants();
        let has_damage = element
            .style_data()
            .is_some_and(|d| !d.element_data.borrow().damage.is_empty());
        if !force_recurse && !had_dirty_descendants && !has_damage {
            continue;
        }
        if had_dirty_descendants {
            unsafe { style_el.unset_dirty_descendants() };
        }
        if element.style_data().is_some() {
            element.set_has_dirty_layout_descendants();
        }
        for child in current.flat_tree_children() {
            if child.as_element().is_some() {
                stack.push(child);
            }
        }
    }
}

fn is_element_unstyled_or_display_none(element: ServoLayoutElement<'_>) -> bool {
    element.style_data().is_none() || element.element_data().styles.is_display_none()
}

fn svg_has_element_grandchildren(svg_node: ServoLayoutNode<'_>) -> bool {
    svg_node
        .flat_tree_children()
        .filter(|child| child.as_element().is_some())
        .any(|child| {
            child
                .flat_tree_children()
                .any(|grandchild| grandchild.as_element().is_some())
        })
}

fn queue_outermost_svgs_in_subtree<'dom>(
    root: ServoLayoutNode<'dom>,
    image_resolver: &ImageResolver,
    only_with_grandchildren: bool,
    visited: &mut FxHashSet<OpaqueNode>,
    queued: &mut FxHashSet<OpaqueNode>,
) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if !visited.insert(node.opaque()) {
            continue;
        }
        if node
            .as_element()
            .is_some_and(is_element_unstyled_or_display_none)
        {
            continue;
        }
        if node.as_svg().is_some() {
            if (!only_with_grandchildren || svg_has_element_grandchildren(node)) &&
                queued.insert(node.opaque())
            {
                image_resolver.queue_svg_element_for_serialization(node);
            }
            continue;
        }
        for child in node.flat_tree_children() {
            if child.as_element().is_some() {
                stack.push(child);
            }
        }
    }
}

struct SnapshotSetter<'dom> {
    elements_with_snapshot: Vec<ServoLayoutElement<'dom>>,
}

impl SnapshotSetter<'_> {
    fn new(restyle: &mut ReflowRequestRestyle, snapshot_map: &mut SnapshotMap) -> Self {
        debug!("Draining restyles: {}", restyle.pending_restyles.len());
        let restyles = std::mem::take(&mut restyle.pending_restyles);

        let elements_with_snapshot: Vec<_> = restyles
            .iter()
            .filter(|r| r.1.snapshot.is_some())
            .map(|r| unsafe { ServoLayoutNode::new(&r.0).as_element().unwrap() })
            .collect();

        for (element, restyle) in restyles {
            let element = unsafe { ServoLayoutNode::new(&element).as_element().unwrap() };

            // If we haven't styled this node yet, we don't need to track a
            // restyle, unless an ancestor/earlier-sibling `:has()` searched across it
            // (e.g. inside a `display: none` subtree).
            let Some(mut style_data) = element
                .style_data()
                .map(|data| data.element_data.borrow_mut())
            else {
                if let Some(s) = restyle.snapshot {
                    let style_el = unsafe { element.dangerous_style_element() };
                    if !style_el.relative_selector_search_direction().is_empty() {
                        element.set_has_snapshot();
                        snapshot_map.insert(element.as_node().opaque(), s);
                        continue;
                    }
                }
                element.unset_snapshot_flags();
                continue;
            };

            debug!("Noting restyle for {:?}: {:?}", element, style_data);
            if let Some(s) = restyle.snapshot {
                element.set_has_snapshot();
                snapshot_map.insert(element.as_node().opaque(), s);
            }

            // Stash the data on the element for processing by the style system.
            style_data.hint.insert(restyle.hint);
            style_data.damage |= restyle.damage;
        }
        Self {
            elements_with_snapshot,
        }
    }
}

impl Drop for SnapshotSetter<'_> {
    fn drop(&mut self) {
        for element in &self.elements_with_snapshot {
            element.unset_snapshot_flags();
        }
    }
}

bitflags! {
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct ReflowPhases: u8 {
        const Layout = 1 << 0;
        const StackingContextTreeConstruction = 1 << 1;
        const DisplayListConstruction = 1 << 2;
    }
}

impl ReflowPhases {
    /// Return the necessary phases of layout for the given [`ReflowGoal`].
    fn necessary(reflow_goal: &ReflowGoal) -> Self {
        let is_inset_longhand = |longhand: LonghandId| {
            matches!(
                longhand,
                LonghandId::Top |
                    LonghandId::Right |
                    LonghandId::Bottom |
                    LonghandId::Left |
                    LonghandId::InsetInlineStart |
                    LonghandId::InsetInlineEnd |
                    LonghandId::InsetBlockStart |
                    LonghandId::InsetBlockEnd
            )
        };

        let is_inset_property =
            |property: NonCustomPropertyId| match property.longhand_or_shorthand() {
                Ok(longhand) => is_inset_longhand(longhand),
                // Special case for the `All` shorthand as it has many longhands.
                Err(ShorthandId::All) => true,
                Err(shorthand) => shorthand.longhands().any(is_inset_longhand),
            };

        match reflow_goal {
            ReflowGoal::LayoutQuery(query) => match query {
                QueryMsg::ResolvedStyleQuery(property)
                    if !QueryMsg::resolved_style_needs_layout(property) =>
                {
                    Self::empty()
                },
                // Resolving insets requires the creation of the stacking context, but other style properties
                // do not. This should be kept in sync with `LayoutThread::query_resolved_style()`.
                QueryMsg::ResolvedStyleQuery(PropertyId::NonCustom(non_custom_property_id))
                    if is_inset_property(*non_custom_property_id) =>
                {
                    Self::Layout | Self::StackingContextTreeConstruction
                },
                QueryMsg::ResolvedStyleQuery(_) => Self::Layout,
                QueryMsg::NodesFromPointQuery => {
                    Self::Layout |
                        Self::StackingContextTreeConstruction |
                        Self::DisplayListConstruction
                },
                QueryMsg::AccessKitNodeQuery |
                QueryMsg::BoxArea |
                QueryMsg::BoxAreas |
                QueryMsg::ElementsFromPoint |
                QueryMsg::FlushForUpdateTheRenderingQuery |
                QueryMsg::OffsetParentQuery |
                QueryMsg::ScrollingAreaOrOffsetQuery |
                QueryMsg::TextIndexOrSegmentQuery => {
                    Self::Layout | Self::StackingContextTreeConstruction
                },
                QueryMsg::ClientRectQuery |
                QueryMsg::CurrentCSSZoomQuery |
                QueryMsg::EffectiveOverflow |
                QueryMsg::ElementInnerOuterTextQuery |
                QueryMsg::InnerWindowDimensionsQuery |
                QueryMsg::PaddingQuery |
                QueryMsg::ScrollParentQuery => Self::Layout,
                QueryMsg::ResolvedFontStyleQuery | QueryMsg::StyleQuery => Self::empty(),
            },
            ReflowGoal::UpdateScrollNode(..) | ReflowGoal::UpdateTheRendering => {
                Self::Layout |
                    Self::StackingContextTreeConstruction |
                    Self::DisplayListConstruction
            },
        }
    }
}

/// Summarizes changes after flushing stylesheets on the `Stylist`.
struct StylistStylesheetUpdate {
    /// Information about what kind of selectors changed.
    invalidation_set: StylesheetInvalidationSet,
    /// A list of changes to the set of web fonts.
    changed_web_fonts: WebFontSetDifference,
}
