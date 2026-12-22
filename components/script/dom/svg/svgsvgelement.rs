/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};

use app_units::Au;
use atomic_refcell::AtomicRefCell;
use base64::Engine as _;
use bytes::Bytes;
use cssparser::Parser;
use dom_struct::dom_struct;
use euclid::default::{Point2D, Rect, Size2D, Transform2D, Transform3D};
use html5ever::{LocalName, Namespace, Prefix, QualName, local_name, ns};
use js::context::{JSContext, NoGC};
use js::rust::HandleObject;
use layout_api::{SVGElementData, TrustedNodeAddress};
use net_traits::image_cache::ImageCacheResult;
use net_traits::request::{CorsSettings, Destination, RequestId};
use net_traits::{
    FetchMetadata, FetchResponseMsg, FilteredMetadata, Metadata, NetworkError,
    ResourceFetchTiming, ResourceTimingType,
};
use rustc_hash::{FxHashMap, FxHashSet};
use script_bindings::num::Finite;
use script_traits::DocumentActivity;
use servo_arc::Arc as ServoArc;
use servo_base::id::PipelineId;
use servo_canvas_traits::canvas::Path;
use servo_url::ServoUrl;
use style::attr::AttrValue;
use style::color::AbsoluteColor;
use style::custom_properties;
use style::dom::OpaqueNode;
use style::parser::ParserContext;
use style::properties::{
    ComputedValues, LonghandId, PropertyDeclarationId, parse_style_attribute,
};
use style::rule_tree::CascadeOrigin;
use style::shared_lock::StylesheetGuards;
use style::stylesheets::{CssRuleType, Origin, UrlExtraData};
use style::url::ComputedUrl;
use style::values::computed::basic_shape::{BasicShape, ClipPath};
use style::values::computed::transform::Matrix3D;
use style::values::computed::url::UrlOrNone;
use style::values::computed::{
    CSSPixelLength, ColorInterpolation, DProperty, FillRule, Image as ComputedImage,
    LengthPercentage as ComputedLengthPercentage, NonNegativeLengthPercentageOrAuto, SVGOpacity,
    SVGPaint, SVGPaintKind, SVGPaintOrder, SVGStrokeDashArray, SVGWidth, ShapeRendering, Size,
    StrokeLinecap, StrokeLinejoin, TextAnchor, TransformBox, VectorEffect,
};
use style::values::generics::basic_shape::FillRule as StyleFillRule;
use style::values::generics::svg::GenericSVGLength;
use style::values::generics::transform::{GenericRotate, GenericScale, GenericTranslate};
use style::values::specified::{Color as SpecifiedColor, LengthPercentage};
use style_traits::{CssWriter, ParsingMode, ToCss};
use stylo_atoms::Atom;
use uuid::Uuid;
use xml5ever::serialize::TraversalScope;

use crate::dom::bindings::codegen::Bindings::DOMMatrixBinding::DOMMatrix2DInit;
use crate::dom::bindings::codegen::Bindings::DocumentBinding::{
    DocumentMethods, DocumentReadyState,
};
use crate::dom::bindings::codegen::Bindings::DocumentFragmentBinding::DocumentFragmentMethods;
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::codegen::Bindings::SVGSVGElementBinding::SVGSVGElementMethods;
use crate::dom::bindings::error::Fallible;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, LayoutDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::csp::{GlobalCspReporting, Violation};
use crate::dom::document::{Document, HasBrowsingContext, IsHTMLDocument};
use crate::dom::documentfragment::DocumentFragment;
use crate::dom::dommatrixreadonly::dommatrix2dinit_to_matrix;
use crate::dom::element::attributes::storage::AttrRef;
use crate::dom::element::{
    AttributeMutation, CustomElementCreationMode, Element, ElementCreator, cors_setting_for_element,
};
use crate::dom::globalscope::GlobalScope;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{
    BindContext, ChildrenMutation, CloneChildrenFlag, Node, NodeDamage, NodeTraits, UnbindContext,
};
use crate::dom::performance::performanceresourcetiming::InitiatorType;
use crate::dom::servoparser::ServoParser;
use crate::dom::svg::svgelement::SVGElement;
use crate::dom::svg::svggeometryelement::{SVGGeometryElement, parse_svg_path_length_attr};
use crate::dom::svg::svggraphicselement::{SVGGraphicsElement, parse_view_box};
use crate::dom::svg::svgtransform::SVGTransform;
use crate::dom::svg::svgtransformlist::parse_transform_attribute;
use crate::event_loop::document_loader::DocumentLoader;
use crate::event_loop::script_thread::SharedRwLocks;
use crate::fetch::fetch::{RequestWithGlobalScope, create_a_potential_cors_request};
use crate::fetch::network_listener::{self, FetchResponseListener, ResourceTimingListener};

const RETAINED_SERIALIZED_URLS_CAP: usize = 2;
const LARGE_SVG_DATA_URL_THRESHOLD_BYTES: usize = 64 * 1024;
const MAX_EXTERNAL_SVG_SPRITES_PER_THREAD: usize = 64;
const MAX_EXTERNAL_SVG_SPRITE_BYTES: usize = 4 * 1024 * 1024;
const MAX_EXTERNAL_SPRITE_AUX_DEFS: usize = 16;
const MAX_EXTERNAL_SVG_IMAGES_PER_THREAD: usize = 128;
const MAX_EXTERNAL_SVG_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_EXTERNAL_SVG_IMAGES_TOTAL_BYTES: usize = 32 * 1024 * 1024;

enum ExternalSvgSpriteState {
    Loading {
        waiters: Vec<(OpaqueNode, Trusted<SVGSVGElement>)>,
    },
    Loaded {
        elements_by_id: FxHashMap<String, String>,
    },
    Failed,
}

enum ExternalSpriteLookup {
    Hit(String),
    MissingId,
    Loading,
    StartFetch,
    Failed,
}

thread_local! {
    static EXTERNAL_SVG_SPRITE_CACHE: RefCell<FxHashMap<(PipelineId, ServoUrl), ExternalSvgSpriteState>> =
        RefCell::new(FxHashMap::default());
    static EXTERNAL_SVG_SPRITE_ORDER: RefCell<VecDeque<(PipelineId, ServoUrl)>> =
        const { RefCell::new(VecDeque::new()) };
}

fn lookup_or_register_external_svg_sprite(
    pipeline_id: PipelineId,
    sprite_url: &ServoUrl,
    target_id: &str,
    waiter: &SVGSVGElement,
) -> ExternalSpriteLookup {
    let key = (pipeline_id, sprite_url.clone());
    EXTERNAL_SVG_SPRITE_CACHE.with(|cache_cell| {
        let mut cache = cache_cell.borrow_mut();
        match cache.get_mut(&key) {
            Some(ExternalSvgSpriteState::Loaded { elements_by_id }) => {
                match elements_by_id.get(target_id) {
                    Some(xml) => ExternalSpriteLookup::Hit(xml.clone()),
                    None => ExternalSpriteLookup::MissingId,
                }
            },
            Some(ExternalSvgSpriteState::Loading { waiters }) => {
                let opaque = waiter.upcast::<Node>().to_opaque();
                if !waiters.iter().any(|(existing, _)| *existing == opaque) {
                    waiters.push((opaque, Trusted::new(waiter)));
                }
                ExternalSpriteLookup::Loading
            },
            Some(ExternalSvgSpriteState::Failed) => ExternalSpriteLookup::Failed,
            None => {
                EXTERNAL_SVG_SPRITE_ORDER.with(|order_cell| {
                    let mut order = order_cell.borrow_mut();
                    while order.len() >= MAX_EXTERNAL_SVG_SPRITES_PER_THREAD {
                        if let Some(oldest) = order.pop_front() {
                            if !matches!(
                                cache.get(&oldest),
                                Some(ExternalSvgSpriteState::Loading { .. })
                            ) {
                                cache.remove(&oldest);
                            }
                        }
                    }
                    order.push_back(key.clone());
                });
                let opaque = waiter.upcast::<Node>().to_opaque();
                cache.insert(
                    key,
                    ExternalSvgSpriteState::Loading {
                        waiters: vec![(opaque, Trusted::new(waiter))],
                    },
                );
                ExternalSpriteLookup::StartFetch
            },
        }
    })
}

fn lookup_loaded_external_svg_sprite_id(
    pipeline_id: PipelineId,
    sprite_url: &ServoUrl,
    target_id: &str,
) -> Option<String> {
    let key = (pipeline_id, sprite_url.clone());
    EXTERNAL_SVG_SPRITE_CACHE.with(|cache_cell| {
        let cache = cache_cell.borrow();
        match cache.get(&key) {
            Some(ExternalSvgSpriteState::Loaded { elements_by_id }) => {
                elements_by_id.get(target_id).cloned()
            },
            _ => None,
        }
    })
}

fn parse_svg_xml_into_inactive_document(
    cx: &mut JSContext,
    host_doc: &Document,
    url: &ServoUrl,
    xml_source: &str,
) -> DomRoot<Document> {
    let loader = DocumentLoader::new(&host_doc.loader());
    let sprite_doc = Document::new(
        cx,
        host_doc.window(),
        HasBrowsingContext::No,
        Some(url.clone()),
        None,
        host_doc.origin().clone(),
        IsHTMLDocument::NonHTMLDocument,
        "image/svg+xml".parse().ok(),
        None,
        DocumentActivity::Inactive,
        loader,
        None,
        None,
        false,
        false,
        Some(host_doc.insecure_requests_policy()),
        host_doc.has_trustworthy_ancestor_or_current_origin(),
        host_doc.custom_element_reaction_stack(),
        host_doc.creation_sandboxing_flag_set(),
        host_doc.pipeline_id(),
        host_doc.image_cache(),
    );
    ServoParser::parse_xml_document(
        cx,
        &sprite_doc,
        Some(DOMString::from(xml_source)),
        url.clone(),
        None,
    );
    sprite_doc.update_the_current_document_readiness(cx, DocumentReadyState::Complete);
    sprite_doc
}

struct ExternalSvgSpriteFetchListener {
    pipeline_id: PipelineId,
    document: Trusted<Document>,
    url: ServoUrl,
    payload: Vec<u8>,
    response_ok: bool,
    too_large: bool,
}

impl FetchResponseListener for ExternalSvgSpriteFetchListener {
    fn process_request_body(&mut self, _: &GlobalScope, _: RequestId) {}

    fn process_response(
        &mut self,
        _: &mut JSContext,
        _: &GlobalScope,
        _: RequestId,
        metadata: Result<FetchMetadata, NetworkError>,
    ) {
        let Ok(fetch_meta) = metadata else {
            self.response_ok = false;
            return;
        };
        if matches!(
            fetch_meta,
            FetchMetadata::Filtered {
                filtered: FilteredMetadata::Opaque | FilteredMetadata::OpaqueRedirect(_),
                ..
            }
        ) {
            self.response_ok = false;
            return;
        }
        let status = &fetch_meta.metadata().status;
        self.response_ok = status.is_success() ||
            (!matches!(self.url.scheme(), "http" | "https") && status.is_error());
    }

    fn process_response_chunk(
        &mut self,
        _: &mut JSContext,
        _: &GlobalScope,
        _: RequestId,
        payload: Bytes,
    ) {
        if !self.response_ok || self.too_large {
            return;
        }
        if self.payload.len().saturating_add(payload.len()) > MAX_EXTERNAL_SVG_SPRITE_BYTES {
            self.too_large = true;
            self.payload.clear();
            return;
        }
        self.payload.extend_from_slice(&payload);
    }

    fn process_response_eof(
        self,
        cx: &mut JSContext,
        global: &GlobalScope,
        _: RequestId,
        status: Result<(), NetworkError>,
        timing: ResourceFetchTiming,
    ) {
        network_listener::submit_timing(cx, global, &self, &status, &timing);
        let doc = self.document.root();
        let next_state = if status.is_ok() &&
            self.response_ok &&
            !self.too_large &&
            !self.payload.is_empty()
        {
            if let Ok(raw_text) = std::str::from_utf8(&self.payload) {
                let text = raw_text.strip_prefix('\u{feff}').unwrap_or(raw_text);
                let sprite_doc = parse_svg_xml_into_inactive_document(cx, &doc, &self.url, text);
                let mut elements_by_id = FxHashMap::default();
                for node in sprite_doc.upcast::<Node>().traverse_preorder(ShadowIncluding::No) {
                    let Some(elem) = node.downcast::<Element>() else {
                        continue;
                    };
                    if elem.local_name() == &local_name!("script") ||
                        elem.local_name() == &local_name!("foreignObject")
                    {
                        continue;
                    }
                    if !elem.has_attribute(&local_name!("id")) {
                        continue;
                    }
                    let id_attr = elem.get_string_attribute(&local_name!("id"));
                    let trimmed = id_attr.str().trim().to_owned();
                    if trimmed.is_empty() || elements_by_id.contains_key(&trimmed) {
                        continue;
                    }
                    if let Ok(serialized) = node.xml_serialize(TraversalScope::IncludeNode) {
                        elements_by_id.insert(trimmed, String::from(serialized));
                    }
                }
                ExternalSvgSpriteState::Loaded { elements_by_id }
            } else {
                ExternalSvgSpriteState::Failed
            }
        } else {
            ExternalSvgSpriteState::Failed
        };

        let is_loaded = matches!(next_state, ExternalSvgSpriteState::Loaded { .. });
        let key = (self.pipeline_id, self.url.clone());
        let waiters = EXTERNAL_SVG_SPRITE_CACHE.with(|cache_cell| {
            let mut cache = cache_cell.borrow_mut();
            match cache.insert(key, next_state) {
                Some(ExternalSvgSpriteState::Loading { waiters }) => waiters,
                _ => Vec::new(),
            }
        });

        if is_loaded {
            for (_, waiter) in waiters {
                let svg = waiter.root();
                if svg.upcast::<Node>().is_connected() {
                    svg.force_dirty_for_reserialization(cx.no_gc());
                    doc.note_pending_svg_dirty_node(svg.upcast::<SVGElement>());
                }
            }
        }
    }

    fn process_csp_violations(
        &mut self,
        cx: &mut JSContext,
        global: &GlobalScope,
        _: RequestId,
        violations: Vec<Violation>,
    ) {
        global.report_csp_violations(cx, violations, None, None);
    }

    fn should_invoke(&self) -> bool {
        true
    }
}

impl ResourceTimingListener for ExternalSvgSpriteFetchListener {
    fn resource_timing_information(&self) -> (InitiatorType, ServoUrl) {
        (InitiatorType::LocalName("use".into()), self.url.clone())
    }
}

fn start_external_svg_sprite_fetch(document: &Document, sprite_url: ServoUrl) {
    let is_same_origin = sprite_url.origin() == *document.origin().immutable();
    let (cors_setting, same_origin_fallback) = if is_same_origin {
        (None, Some(true))
    } else {
        (Some(CorsSettings::Anonymous), None)
    };
    let global = document.window().as_global_scope();
    let request = create_a_potential_cors_request(
        Some(document.webview_id()),
        sprite_url.clone(),
        Destination::Image,
        cors_setting,
        same_origin_fallback,
        global.get_referrer(),
    )
    .with_global_scope(global);
    let listener = ExternalSvgSpriteFetchListener {
        pipeline_id: document.pipeline_id(),
        document: Trusted::new(document),
        url: sprite_url,
        payload: Vec::new(),
        response_ok: false,
        too_large: false,
    };
    document.fetch_background(request, listener);
}

fn parse_external_svg_element_snippet(
    cx: &mut JSContext,
    document: &Document,
    sprite_url: &ServoUrl,
    element_xml: &str,
) -> Option<DomRoot<Node>> {
    let wrapped = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" xmlns:xlink=\"http://www.w3.org/1999/xlink\">{element_xml}</svg>"
    );
    let temp_doc = parse_svg_xml_into_inactive_document(cx, document, sprite_url, &wrapped);
    let svg_root = temp_doc.GetDocumentElement()?;
    svg_root
        .upcast::<Node>()
        .children()
        .find(|child| child.is::<Element>())
}

fn collect_url_fragment_ids_in_subtree(root: &Node) -> Vec<String> {
    let ref_attrs = [
        local_name!("fill"),
        local_name!("stroke"),
        local_name!("clip-path"),
        local_name!("mask"),
        local_name!("filter"),
        local_name!("marker-start"),
        local_name!("marker-mid"),
        local_name!("marker-end"),
        local_name!("style"),
    ];
    let mut ids = Vec::new();
    for node in root.traverse_preorder(ShadowIncluding::No) {
        let Some(elem) = node.downcast::<Element>() else {
            continue;
        };
        for attr in &ref_attrs {
            if !elem.has_attribute(attr) {
                continue;
            }
            let raw = elem.get_string_attribute(attr);
            let s = raw.str();
            let mut rest = &*s;
            while let Some(pos) = rest.find("url(") {
                rest = &rest[pos + 4..];
                let Some(end) = rest.find(')') else {
                    break;
                };
                let inner = rest[..end]
                    .trim()
                    .trim_matches(|c| c == '"' || c == '\'')
                    .trim();
                if let Some(frag) = inner.strip_prefix('#') &&
                    !frag.is_empty() &&
                    !ids.iter().any(|existing| existing == frag)
                {
                    ids.push(frag.to_owned());
                }
                rest = &rest[end + 1..];
            }
        }
    }
    ids
}

enum ExternalSvgImageState {
    Loading {
        waiters: Vec<(OpaqueNode, Trusted<SVGSVGElement>)>,
    },
    Loaded {
        data_uri: String,
    },
    Failed,
}

enum ExternalSvgImageLookup {
    Hit(String),
    Loading,
    StartFetch,
    Failed,
}

thread_local! {
    static EXTERNAL_SVG_IMAGE_CACHE: RefCell<FxHashMap<(PipelineId, ServoUrl), ExternalSvgImageState>> =
        RefCell::new(FxHashMap::default());
    static EXTERNAL_SVG_IMAGE_ORDER: RefCell<VecDeque<(PipelineId, ServoUrl)>> =
        const { RefCell::new(VecDeque::new()) };
    static EXTERNAL_SVG_IMAGE_TOTAL_BYTES: Cell<usize> = const { Cell::new(0) };
}

fn sniff_external_svg_image_mime(data: &[u8]) -> Option<&'static str> {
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

fn evict_external_svg_images_if_needed(
    cache: &mut FxHashMap<(PipelineId, ServoUrl), ExternalSvgImageState>,
    protected: Option<&(PipelineId, ServoUrl)>,
) {
    EXTERNAL_SVG_IMAGE_ORDER.with(|order_cell| {
        let mut order = order_cell.borrow_mut();
        let mut scanned = 0usize;
        let max_scan = order.len();
        while scanned < max_scan &&
            (order.len() >= MAX_EXTERNAL_SVG_IMAGES_PER_THREAD ||
                EXTERNAL_SVG_IMAGE_TOTAL_BYTES.with(|b| b.get()) >
                    MAX_EXTERNAL_SVG_IMAGES_TOTAL_BYTES)
        {
            scanned += 1;
            let Some(oldest) = order.pop_front() else {
                break;
            };
            if protected.is_some_and(|p| *p == oldest) ||
                matches!(cache.get(&oldest), Some(ExternalSvgImageState::Loading { .. }))
            {
                order.push_back(oldest);
                continue;
            }
            if let Some(ExternalSvgImageState::Loaded { data_uri }) = cache.remove(&oldest) {
                EXTERNAL_SVG_IMAGE_TOTAL_BYTES.with(|b| {
                    b.set(b.get().saturating_sub(data_uri.len()));
                });
            }
        }
    });
}

fn lookup_or_register_external_svg_image(
    pipeline_id: PipelineId,
    image_url: &ServoUrl,
    waiter: &SVGSVGElement,
) -> ExternalSvgImageLookup {
    let key = (pipeline_id, image_url.clone());
    EXTERNAL_SVG_IMAGE_CACHE.with(|cache_cell| {
        let mut cache = cache_cell.borrow_mut();
        match cache.get_mut(&key) {
            Some(ExternalSvgImageState::Loaded { data_uri }) => {
                ExternalSvgImageLookup::Hit(data_uri.clone())
            },
            Some(ExternalSvgImageState::Loading { waiters }) => {
                let opaque = waiter.upcast::<Node>().to_opaque();
                if !waiters.iter().any(|(existing, _)| *existing == opaque) {
                    waiters.push((opaque, Trusted::new(waiter)));
                }
                ExternalSvgImageLookup::Loading
            },
            Some(ExternalSvgImageState::Failed) => ExternalSvgImageLookup::Failed,
            None => {
                evict_external_svg_images_if_needed(&mut cache, None);
                EXTERNAL_SVG_IMAGE_ORDER.with(|order_cell| {
                    order_cell.borrow_mut().push_back(key.clone());
                });
                let opaque = waiter.upcast::<Node>().to_opaque();
                cache.insert(
                    key,
                    ExternalSvgImageState::Loading {
                        waiters: vec![(opaque, Trusted::new(waiter))],
                    },
                );
                ExternalSvgImageLookup::StartFetch
            },
        }
    })
}

struct ExternalSvgImageFetchListener {
    pipeline_id: PipelineId,
    document: Trusted<Document>,
    url: ServoUrl,
    payload: Vec<u8>,
    response_ok: bool,
    too_large: bool,
}

impl FetchResponseListener for ExternalSvgImageFetchListener {
    fn process_request_body(&mut self, _: &GlobalScope, _: RequestId) {}

    fn process_response(
        &mut self,
        _: &mut JSContext,
        _: &GlobalScope,
        _: RequestId,
        metadata: Result<FetchMetadata, NetworkError>,
    ) {
        let Ok(fetch_meta) = metadata else {
            self.response_ok = false;
            return;
        };
        let status = &fetch_meta.metadata().status;
        self.response_ok = status.is_success() ||
            (!matches!(self.url.scheme(), "http" | "https") && status.is_error());
    }

    fn process_response_chunk(
        &mut self,
        _: &mut JSContext,
        _: &GlobalScope,
        _: RequestId,
        payload: Bytes,
    ) {
        if !self.response_ok || self.too_large {
            return;
        }
        if self.payload.len().saturating_add(payload.len()) > MAX_EXTERNAL_SVG_IMAGE_BYTES {
            self.too_large = true;
            self.payload.clear();
            return;
        }
        self.payload.extend_from_slice(&payload);
    }

    fn process_response_eof(
        self,
        cx: &mut JSContext,
        global: &GlobalScope,
        _: RequestId,
        status: Result<(), NetworkError>,
        timing: ResourceFetchTiming,
    ) {
        network_listener::submit_timing(cx, global, &self, &status, &timing);
        let doc = self.document.root();
        let next_state = if status.is_ok() &&
            self.response_ok &&
            !self.too_large &&
            !self.payload.is_empty() &&
            let Some(mime) = sniff_external_svg_image_mime(&self.payload)
        {
            let b64 = base64::engine::general_purpose::STANDARD.encode(&self.payload);
            let data_uri = format!("data:{mime};base64,{b64}");
            EXTERNAL_SVG_IMAGE_TOTAL_BYTES.with(|b| {
                b.set(b.get().saturating_add(data_uri.len()));
            });
            ExternalSvgImageState::Loaded { data_uri }
        } else {
            ExternalSvgImageState::Failed
        };

        let is_loaded = matches!(next_state, ExternalSvgImageState::Loaded { .. });
        let key = (self.pipeline_id, self.url.clone());
        let waiters = EXTERNAL_SVG_IMAGE_CACHE.with(|cache_cell| {
            let mut cache = cache_cell.borrow_mut();
            let prev = cache.insert(key.clone(), next_state);
            evict_external_svg_images_if_needed(&mut cache, Some(&key));
            match prev {
                Some(ExternalSvgImageState::Loading { waiters }) => waiters,
                _ => Vec::new(),
            }
        });

        if is_loaded {
            for (_, waiter) in waiters {
                let svg = waiter.root();
                if svg.upcast::<Node>().is_connected() {
                    svg.force_dirty_for_reserialization(cx.no_gc());
                    doc.note_pending_svg_dirty_node(svg.upcast::<SVGElement>());
                }
            }
        }
    }

    fn process_csp_violations(
        &mut self,
        cx: &mut JSContext,
        global: &GlobalScope,
        _: RequestId,
        violations: Vec<Violation>,
    ) {
        global.report_csp_violations(cx, violations, None, None);
    }

    fn should_invoke(&self) -> bool {
        true
    }
}

impl ResourceTimingListener for ExternalSvgImageFetchListener {
    fn resource_timing_information(&self) -> (InitiatorType, ServoUrl) {
        (InitiatorType::LocalName("image".into()), self.url.clone())
    }
}

fn start_external_svg_image_fetch(
    document: &Document,
    image_elem: &Element,
    image_url: ServoUrl,
) {
    let global = document.window().as_global_scope();
    let request = create_a_potential_cors_request(
        Some(document.webview_id()),
        image_url.clone(),
        Destination::Image,
        cors_setting_for_element(image_elem),
        None,
        global.get_referrer(),
    )
    .with_global_scope(global);
    let listener = ExternalSvgImageFetchListener {
        pipeline_id: document.pipeline_id(),
        document: Trusted::new(document),
        url: image_url,
        payload: Vec::new(),
        response_ok: false,
        too_large: false,
    };
    document.fetch_background(request, listener);
}

fn deterministic_128bit_hash(bytes: &[u8]) -> (u64, u64) {
    let mut h1: u64 = 0xcbf29ce484222325;
    let mut h2: u64 = 0x9e3779b97f4a7c15 ^ (bytes.len() as u64);
    for (idx, &byte) in bytes.iter().enumerate() {
        h1 ^= byte as u64;
        h1 = h1.wrapping_mul(0x100000001b3);
        h2 ^= (byte as u64).wrapping_add((idx as u64).rotate_left(13));
        h2 = h2.wrapping_mul(0xff51afd7ed558ccd);
    }
    let mix = |mut x: u64| {
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
        x ^ (x >> 31)
    };
    (mix(h1), mix(h2))
}

#[dom_struct]
pub(crate) struct SVGSVGElement {
    svggraphicselement: SVGGraphicsElement,
    #[no_trace]
    uuid: Uuid,
    // The XML source of subtree rooted at this SVG element, serialized into
    // a base64 encoded `data:` url. This is cached to avoid recomputation
    // on each layout and must be invalidated when the subtree changes.
    #[no_trace]
    cached_serialized_data_url: AtomicRefCell<Option<Result<ServoUrl, ()>>>,
    #[no_trace]
    retained_serialized_urls: AtomicRefCell<VecDeque<ServoUrl>>,
    needs_reserialization: Cell<bool>,
    skip_layout_requeue: AtomicBool,
    current_scale: Cell<f32>,
    /// Whether visual re-rasterization of this `<svg>` is paused outside the bidirectional active band.
    viewport_paused: Cell<bool>,
}

impl SVGSVGElement {
    fn new_inherited(
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> SVGSVGElement {
        SVGSVGElement {
            svggraphicselement: SVGGraphicsElement::new_inherited(local_name, prefix, document),
            uuid: Uuid::new_v4(),
            cached_serialized_data_url: Default::default(),
            retained_serialized_urls: Default::default(),
            needs_reserialization: Cell::new(true),
            skip_layout_requeue: AtomicBool::new(false),
            current_scale: Cell::new(1.0),
            viewport_paused: Cell::new(false),
        }
    }

    #[cfg_attr(crown, allow(crown::unrooted_must_root))]
    pub(crate) fn new(
        cx: &mut js::context::JSContext,
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
    ) -> DomRoot<SVGSVGElement> {
        Node::reflect_node_with_proto(
            cx,
            Box::new(SVGSVGElement::new_inherited(local_name, prefix, document)),
            document,
            proto,
        )
    }

    pub(crate) fn set_skip_layout_requeue(&self, skip: bool) {
        self.skip_layout_requeue.store(skip, Ordering::Release);
    }

    pub(crate) fn needs_reserialization(&self) -> bool {
        self.needs_reserialization.get()
    }

    pub(crate) fn is_viewport_paused(&self) -> bool {
        self.viewport_paused.get()
    }

    pub(crate) fn set_viewport_paused(&self, paused: bool, no_gc: &NoGC) -> bool {
        let was_paused = self.viewport_paused.replace(paused);
        if was_paused && !paused && self.needs_reserialization.get() {
            self.force_dirty_for_reserialization(no_gc);
            return true;
        }
        was_paused != paused
    }

    pub(crate) fn mark_subtree_dirty(&self, no_gc: &NoGC) {
        self.skip_layout_requeue.store(false, Ordering::Release);
        if self.viewport_paused.get() {
            self.needs_reserialization.set(true);
            return;
        }
        if !self.needs_reserialization.replace(true) {
            self.upcast::<Node>().dirty(no_gc, NodeDamage::Other);
        }
    }

    pub(crate) fn force_dirty_for_reserialization(&self, no_gc: &NoGC) {
        self.skip_layout_requeue.store(false, Ordering::Release);
        self.needs_reserialization.set(true);
        if self.viewport_paused.get() {
            return;
        }
        self.upcast::<Node>().dirty(no_gc, NodeDamage::Other);
    }

    fn is_outermost_svg_element(&self) -> bool {
        !self
            .upcast::<Node>()
            .GetParentNode()
            .and_then(DomRoot::downcast::<Element>)
            .is_some_and(|parent_elem| *parent_elem.namespace() == ns!(svg))
    }

    fn is_document_root_svg(&self) -> bool {
        self.owner_document()
            .GetDocumentElement()
            .as_deref()
            .is_some_and(|root| std::ptr::eq(root, self.upcast::<Element>()))
    }

    pub(crate) fn serialize_and_cache_subtree(&self, cx: &mut js::context::JSContext) -> bool {
        let self_elem = self.upcast::<Element>();
        if self_elem.is_display_none() {
            self.needs_reserialization.set(true);
            return false;
        }
        self.needs_reserialization.set(false);
        let document_fragment = self.owner_document().CreateDocumentFragment(cx);
        let cloned_node = clone_subtree_for_svg_serialization(cx, self.upcast());
        if document_fragment
            .upcast::<Node>()
            .AppendChild(cx, &cloned_node)
            .is_err()
        {
            error!("Unable to clone SVG tree");
            *self.cached_serialized_data_url.borrow_mut() = Some(Err(()));
            return false;
        }

        let doc = self.owner_document();
        let owner_window = self.owner_window();
        let doc_url = doc.url();
        let style_locks = doc.shared_style_locks();
        let url = doc_url.clone().into_url().into();
        let parser_context = ParserContext::new(
            Origin::Author,
            &url,
            None,
            ParsingMode::DEFAULT,
            doc.quirks_mode(),
            /* namespaces = */ Default::default(),
            None,
            None,
            /* attr_taint = */ Default::default(),
        );
        let root_style = owner_window.resolve_style_without_reflow(self_elem);
        let root_zoom = root_style
            .as_deref()
            .map_or(1.0, |s| s.effective_zoom.value());
        let root_zoom_f64 = if root_zoom > 0.0 {
            root_zoom as f64
        } else {
            1.0
        };
        let has_root_viewbox = get_attr_value_ci(self_elem, &local_name!("viewBox"))
            .and_then(|raw| parse_view_box(&raw))
            .is_some_and(|(_, _, w, h)| w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0);
        let root_layout_box = if !has_root_viewbox {
            owner_window
                .box_area_query_without_reflow(self.upcast(), layout_api::BoxAreaType::Content, true)
                .and_then(|rect| {
                    let w = rect.size.width.to_f64_px() / root_zoom_f64;
                    let h = rect.size.height.to_f64_px() / root_zoom_f64;
                    (w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0).then_some((w, h))
                })
        } else {
            None
        };
        let base_root_viewport = root_layout_box.map_or_else(SvgViewport::default_root, |(w, h)| {
            SvgViewport {
                vb_x: 0.0,
                vb_y: 0.0,
                vb_w: w,
                vb_h: h,
                vw: w,
                vh: h,
            }
        });
        let root_viewport = compute_svg_viewport(
            self.upcast(),
            root_style.as_deref(),
            base_root_viewport,
        );

        let mut pre_resolved_styles = FxHashMap::default();
        batch_resolve_unstyled_svg_styles(
            &owner_window,
            self.upcast(),
            false,
            &mut pre_resolved_styles,
        );

        let mut use_element_styles = Vec::new();
        let mut next_clip_id = 0usize;
        let mut has_non_scaling_stroke = false;
        let mut style_ctx = SubtreeStyleContext {
            document: &doc,
            root_cloned_node: &cloned_node,
            pre_resolved_styles: &pre_resolved_styles,
            doc_url: &doc_url,
            parser_context: &parser_context,
            style_locks,
            fallback_style: None,
            in_use_clone: false,
            use_element_styles: &mut use_element_styles,
            next_clip_id: &mut next_clip_id,
            has_non_scaling_stroke: &mut has_non_scaling_stroke,
            root_layout_box,
        };
        resolve_subtree_styles(
            cx,
            self.upcast(),
            &cloned_node,
            &mut style_ctx,
            None,
            true,
            root_viewport,
        );

        let root_fallback_style = root_style
            .clone()
            .or_else(|| effective_computed_style(self.upcast(), None));
        self.process_use_elements(
            cx,
            &cloned_node,
            &doc,
            &owner_window,
            &doc_url,
            &parser_context,
            style_locks,
            &mut pre_resolved_styles,
            &use_element_styles,
            root_fallback_style.as_ref(),
            &mut next_clip_id,
            &mut has_non_scaling_stroke,
        );
        normalize_xlink_href_in_subtree(cx, &cloned_node);
        self.process_external_svg_images(cx, &cloned_node, &doc);
        if has_non_scaling_stroke {
            apply_non_scaling_strokes(cx, &doc, &cloned_node, root_style.as_deref());
        }
        if self.is_document_root_svg() {
            let current_scale = self.current_scale.get();
            if current_scale.is_finite() && current_scale != 1.0 {
                wrap_svg_root_children_with_scale(cx, &doc, &cloned_node, current_scale as f64);
            }
        }

        let Ok(xml_source) = cloned_node.xml_serialize(TraversalScope::IncludeNode) else {
            *self.cached_serialized_data_url.borrow_mut() = Some(Err(()));
            return false;
        };

        let xml_source: String = xml_source.into();
        let data_url = if xml_source.len() > LARGE_SVG_DATA_URL_THRESHOLD_BYTES {
            let (h1, h2) = deterministic_128bit_hash(xml_source.as_bytes());
            format!(
                "data:image/svg+xml;charset=utf-8;svgid={};len={};h={:016x}{:016x},",
                self.uuid,
                xml_source.len(),
                h1,
                h2
            )
        } else {
            let base64_encoded_source = base64::engine::general_purpose::STANDARD.encode(&xml_source);
            format!("data:image/svg+xml;base64,{base64_encoded_source}")
        };
        match ServoUrl::parse(&data_url) {
            Ok(new_url) => {
                let prev_url = self.cached_serialized_data_url.borrow().clone();
                if let Some(Ok(old_url)) = prev_url {
                    if old_url == new_url {
                        return false;
                    }
                    let mut retained = self.retained_serialized_urls.borrow_mut();
                    if let Some(pos) = retained.iter().position(|u| *u == new_url) {
                        retained.remove(pos);
                    }
                    retained.push_back(old_url);
                    while retained.len() > RETAINED_SERIALIZED_URLS_CAP {
                        if let Some(stale_url) = retained.pop_front() {
                            owner_window.layout_mut().remove_cached_image(&stale_url);
                            owner_window.image_cache().evict_completed_image(
                                &stale_url,
                                owner_window.origin().immutable(),
                                &None,
                            );
                        }
                    }
                }
                let image_cache = owner_window.image_cache();
                let origin_ref = owner_window.origin();
                let origin = origin_ref.immutable();
                if let ImageCacheResult::ReadyForRequest(pending_id) =
                    image_cache.get_cached_image_status(new_url.clone(), origin, None)
                {
                    let request_id = RequestId(Uuid::new_v4());
                    let mut metadata = Metadata::default(new_url.clone());
                    metadata.set_content_type(Some(&mime::IMAGE_SVG));
                    image_cache.notify_pending_response(
                        pending_id,
                        FetchResponseMsg::ProcessResponse(
                            request_id,
                            Ok(FetchMetadata::Unfiltered(metadata)),
                        ),
                    );
                    image_cache.notify_pending_response(
                        pending_id,
                        FetchResponseMsg::ProcessResponseChunk(
                            request_id,
                            Bytes::from(xml_source.into_bytes()),
                        ),
                    );
                    image_cache.notify_pending_response(
                        pending_id,
                        FetchResponseMsg::ProcessResponseEOF(
                            request_id,
                            Ok(()),
                            ResourceFetchTiming::new(ResourceTimingType::Resource),
                        ),
                    );
                }
                *self.cached_serialized_data_url.borrow_mut() = Some(Ok(new_url));
                doc.mark_svg_serialized_in_reflow();
                true
            },
            Err(error) => {
                error!("Unable to parse serialized SVG data url: {error}");
                *self.cached_serialized_data_url.borrow_mut() = Some(Err(()));
                false
            },
        }
    }

    fn process_external_svg_images(
        &self,
        cx: &mut JSContext,
        root_node: &Node,
        document: &Document,
    ) {
        let base_url = document.base_url();
        let pipeline_id = document.pipeline_id();
        for node in root_node.traverse_preorder(ShadowIncluding::No) {
            let Some(elem) = node.downcast::<Element>() else {
                continue;
            };
            if elem.local_name() != &local_name!("image") {
                continue;
            }
            if !elem.has_attribute(&local_name!("href")) {
                continue;
            }
            let raw_href = elem.get_string_attribute(&local_name!("href"));
            let trimmed = raw_href.str().trim().to_owned();
            if trimmed.is_empty() ||
                trimmed.starts_with('#') ||
                trimmed
                    .get(..5)
                    .is_some_and(|p| p.eq_ignore_ascii_case("data:"))
            {
                continue;
            }
            let Ok(resolved_url) = base_url.join(&trimmed) else {
                continue;
            };
            if !matches!(resolved_url.scheme(), "http" | "https" | "file" | "blob") {
                continue;
            }
            match lookup_or_register_external_svg_image(pipeline_id, &resolved_url, self) {
                ExternalSvgImageLookup::Hit(data_uri) => {
                    set_element_href_attr(cx, elem, &data_uri);
                },
                ExternalSvgImageLookup::StartFetch => {
                    start_external_svg_image_fetch(document, elem, resolved_url);
                },
                ExternalSvgImageLookup::Loading | ExternalSvgImageLookup::Failed => {},
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn process_use_elements(
        &self,
        cx: &mut JSContext,
        root_node: &Node,
        document: &Document,
        owner_window: &crate::dom::window::Window,
        doc_url: &ServoUrl,
        parser_context: &ParserContext<'_>,
        style_locks: &SharedRwLocks,
        pre_resolved_styles: &mut FxHashMap<usize, ServoArc<ComputedValues>>,
        use_element_styles: &[PendingUseElement],
        root_fallback_style: Option<&ServoArc<ComputedValues>>,
        next_clip_id: &mut usize,
        has_non_scaling_stroke: &mut bool,
    ) {
        let mut use_ctx = UseExpansionContext::new(root_node);
        for entry in use_element_styles {
            let orig_scope_node = entry.orig_use.upcast::<Node>();
            let fallback_style = entry.fallback_style.as_ref().or(root_fallback_style);
            self.process_single_use_element(
                cx,
                &entry.cloned_use,
                orig_scope_node,
                root_node,
                document,
                owner_window,
                doc_url,
                None,
                parser_context,
                style_locks,
                pre_resolved_styles,
                fallback_style,
                entry.viewport,
                &mut use_ctx,
                next_clip_id,
                has_non_scaling_stroke,
                0,
            );
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn process_single_use_element(
        &self,
        cx: &mut JSContext,
        use_element: &Element,
        orig_scope_node: &Node,
        root_node: &Node,
        document: &Document,
        owner_window: &crate::dom::window::Window,
        doc_url: &ServoUrl,
        external_sprite_url: Option<&ServoUrl>,
        parser_context: &ParserContext<'_>,
        style_locks: &SharedRwLocks,
        pre_resolved_styles: &mut FxHashMap<usize, ServoArc<ComputedValues>>,
        fallback_style: Option<&ServoArc<ComputedValues>>,
        viewport: SvgViewport,
        use_ctx: &mut UseExpansionContext,
        next_clip_id: &mut usize,
        has_non_scaling_stroke: &mut bool,
        depth: usize,
    ) {
        const MAX_USE_DEPTH: usize = 16;
        let Some(href) = get_use_href(use_element) else {
            return;
        };
        normalize_element_href_attr(cx, use_element, &href);
        let trimmed_href = href.trim();
        let Some((url_part, raw_id)) = trimmed_href.split_once('#') else {
            return;
        };
        if raw_id.is_empty() || depth >= MAX_USE_DEPTH {
            return;
        }

        let resolved_external_url: Option<ServoUrl> = if !url_part.is_empty() {
            let base = external_sprite_url
                .cloned()
                .unwrap_or_else(|| document.base_url());
            let Ok(mut joined) = base.join(url_part) else {
                return;
            };
            joined.set_fragment(None);
            if !matches!(joined.scheme(), "http" | "https" | "file") {
                return;
            }
            let mut doc_without_frag = doc_url.clone();
            doc_without_frag.set_fragment(None);
            if joined == doc_without_frag {
                None
            } else {
                Some(joined)
            }
        } else {
            external_sprite_url.cloned()
        };

        let visited_key = match &resolved_external_url {
            Some(sprite_url) => format!("{sprite_url}#{raw_id}"),
            None => raw_id.to_owned(),
        };
        if use_ctx.visited_ids.iter().any(|visited| visited == &visited_key) {
            return;
        }

        if let Some(sprite_url) = resolved_external_url {
            let element_xml = match lookup_or_register_external_svg_sprite(
                document.pipeline_id(),
                &sprite_url,
                raw_id,
                self,
            ) {
                ExternalSpriteLookup::Hit(xml) => xml,
                ExternalSpriteLookup::StartFetch => {
                    start_external_svg_sprite_fetch(document, sprite_url);
                    return;
                },
                ExternalSpriteLookup::Loading |
                ExternalSpriteLookup::MissingId |
                ExternalSpriteLookup::Failed => return,
            };

            let Some(external_target_node) =
                parse_external_svg_element_snippet(cx, document, &sprite_url, &element_xml)
            else {
                return;
            };

            let cloned_target =
                clone_subtree_for_svg_serialization_into_doc(cx, &external_target_node, Some(document));
            let mut nested_use_styles = Vec::new();
            let mut nested_style_ctx = SubtreeStyleContext {
                document,
                root_cloned_node: root_node,
                pre_resolved_styles: &*pre_resolved_styles,
                doc_url,
                parser_context,
                style_locks,
                fallback_style,
                in_use_clone: true,
                use_element_styles: &mut nested_use_styles,
                next_clip_id,
                has_non_scaling_stroke,
                root_layout_box: None,
            };
            resolve_subtree_styles(
                cx,
                &external_target_node,
                &cloned_target,
                &mut nested_style_ctx,
                None,
                false,
                viewport,
            );

            let aux_ids = collect_url_fragment_ids_in_subtree(&cloned_target);
            let target_id = deduplicate_cloned_target_ids(
                cx,
                &cloned_target,
                raw_id,
                &mut use_ctx.next_id,
                &mut use_ctx.existing_ids,
            );
            set_element_href_attr(cx, use_element, &format!("#{target_id}"));

            let defs_node = use_ctx.get_or_create_defs(cx, root_node, document);
            let _ = defs_node.AppendChild(cx, &cloned_target);

            for aux_id in aux_ids.into_iter().take(MAX_EXTERNAL_SPRITE_AUX_DEFS) {
                if use_ctx.existing_ids.contains(&aux_id) {
                    continue;
                }
                let Some(aux_xml) =
                    lookup_loaded_external_svg_sprite_id(document.pipeline_id(), &sprite_url, &aux_id)
                else {
                    continue;
                };
                if let Some(aux_node) =
                    parse_external_svg_element_snippet(cx, document, &sprite_url, &aux_xml)
                {
                    let cloned_aux = clone_subtree_for_svg_serialization_into_doc(
                        cx,
                        &aux_node,
                        Some(document),
                    );
                    use_ctx.existing_ids.insert(aux_id);
                    let _ = defs_node.AppendChild(cx, &cloned_aux);
                }
            }

            use_ctx.visited_ids.push(visited_key);
            for nested in &nested_use_styles {
                self.process_single_use_element(
                    cx,
                    &nested.cloned_use,
                    nested.orig_use.upcast::<Node>(),
                    root_node,
                    document,
                    owner_window,
                    doc_url,
                    Some(&sprite_url),
                    parser_context,
                    style_locks,
                    pre_resolved_styles,
                    nested.fallback_style.as_ref().or(fallback_style),
                    nested.viewport,
                    use_ctx,
                    next_clip_id,
                    has_non_scaling_stroke,
                    depth + 1,
                );
            }
            use_ctx.visited_ids.pop();
            return;
        }

        // If the target already exists inside the enclosing `root_node` during recursive `<use>`
        // expansion, it was cloned together with the outer subtree and needs no second clone.
        if depth > 0 && find_id_in_subtree(root_node, raw_id) {
            if !url_part.is_empty() {
                set_element_href_attr(cx, use_element, &format!("#{raw_id}"));
            }
            return;
        }

        let Some(referenced_element) =
            resolve_element_by_id_in_scope(cx, orig_scope_node, document, DOMString::from(raw_id))
        else {
            return;
        };
        let referenced_node = referenced_element.upcast::<Node>();

        // Don't use this node if it doesn't have an `<svg>` ancestor.
        if !referenced_node
            .inclusive_ancestors_unrooted(cx.no_gc(), ShadowIncluding::No)
            .any(|ancestor| ancestor.is::<SVGSVGElement>())
        {
            return;
        }

        // If the target already exists within the same `<svg>` element, `root_node` already
        // contains it; do not clone it a second time.
        if referenced_node
            .inclusive_ancestors_unrooted(cx.no_gc(), ShadowIncluding::No)
            .any(|ancestor| *ancestor == self.upcast())
        {
            if !url_part.is_empty() {
                set_element_href_attr(cx, use_element, &format!("#{raw_id}"));
            }
            return;
        }

        batch_resolve_unstyled_svg_styles(
            owner_window,
            referenced_node,
            true,
            pre_resolved_styles,
        );
        let cloned_target = clone_subtree_for_svg_serialization(cx, referenced_node);
        let mut nested_use_styles = Vec::new();
        let mut nested_style_ctx = SubtreeStyleContext {
            document,
            root_cloned_node: root_node,
            pre_resolved_styles: &*pre_resolved_styles,
            doc_url,
            parser_context,
            style_locks,
            fallback_style,
            in_use_clone: true,
            use_element_styles: &mut nested_use_styles,
            next_clip_id,
            has_non_scaling_stroke,
            root_layout_box: None,
        };
        resolve_subtree_styles(
            cx,
            referenced_node,
            &cloned_target,
            &mut nested_style_ctx,
            None,
            false,
            viewport,
        );

        let target_id = deduplicate_cloned_target_ids(
            cx,
            &cloned_target,
            raw_id,
            &mut use_ctx.next_id,
            &mut use_ctx.existing_ids,
        );
        if !url_part.is_empty() || target_id != raw_id {
            set_element_href_attr(cx, use_element, &format!("#{target_id}"));
        }

        let defs_node = use_ctx.get_or_create_defs(cx, root_node, document);
        let _ = defs_node.AppendChild(cx, &cloned_target);

        use_ctx.visited_ids.push(visited_key);
        for nested in &nested_use_styles {
            self.process_single_use_element(
                cx,
                &nested.cloned_use,
                nested.orig_use.upcast::<Node>(),
                root_node,
                document,
                owner_window,
                doc_url,
                None,
                parser_context,
                style_locks,
                pre_resolved_styles,
                nested.fallback_style.as_ref().or(fallback_style),
                nested.viewport,
                use_ctx,
                next_clip_id,
                has_non_scaling_stroke,
                depth + 1,
            );
        }
        use_ctx.visited_ids.pop();
    }

    pub(crate) fn invalidate_cached_serialized_subtree_and_rasterization_result(
        &self,
        no_gc: &NoGC,
    ) {
        let owner_window = self.owner_window();
        owner_window
            .image_cache()
            .evict_rasterized_image(&self.uuid);
        if let Some(Ok(url)) = &*self.cached_serialized_data_url.borrow() {
            owner_window.layout_mut().remove_cached_image(url);
            owner_window.image_cache().evict_completed_image(
                url,
                owner_window.origin().immutable(),
                &None,
            );
        }
        for url in self.retained_serialized_urls.borrow_mut().drain(..) {
            owner_window.layout_mut().remove_cached_image(&url);
            owner_window.image_cache().evict_completed_image(
                &url,
                owner_window.origin().immutable(),
                &None,
            );
        }

        *self.cached_serialized_data_url.borrow_mut() = None;
        self.needs_reserialization.set(true);
        self.skip_layout_requeue.store(false, Ordering::Release);
        self.upcast::<Node>().dirty(no_gc, NodeDamage::Other);
    }
}

impl<'dom> LayoutDom<'dom, SVGSVGElement> {
    pub(crate) fn take_skip_layout_requeue(self) -> bool {
        self.unsafe_get()
            .skip_layout_requeue
            .swap(false, Ordering::AcqRel)
    }

    pub(crate) fn data(self) -> SVGElementData<'dom> {
        let svg_id = self.unsafe_get().uuid;
        let element = self.upcast::<Element>();
        let width = element.get_attr_for_layout(&ns!(), &local_name!("width"));
        let height = element.get_attr_for_layout(&ns!(), &local_name!("height"));
        let view_box = element.get_attr_for_layout(&ns!(), &local_name!("viewBox"));
        let preserve_aspect_ratio =
            element.get_attr_for_layout(&ns!(), &local_name!("preserveAspectRatio"));
        SVGElementData {
            source: self
                .unsafe_get()
                .cached_serialized_data_url
                .borrow()
                .clone(),
            needs_serialization: self.unsafe_get().needs_reserialization.get(),
            width,
            height,
            view_box,
            preserve_aspect_ratio,
            svg_id,
        }
    }
}

impl SVGSVGElementMethods<crate::DomTypeHolder> for SVGSVGElement {
    /// <https://svgwg.org/svg2-draft/struct.html#__svg__SVGSVGElement__currentScale>
    fn CurrentScale(&self) -> Finite<f32> {
        if !self.is_outermost_svg_element() {
            return Finite::wrap(1.0);
        }
        Finite::wrap(self.current_scale.get())
    }

    /// <https://svgwg.org/svg2-draft/struct.html#__svg__SVGSVGElement__currentScale>
    fn SetCurrentScale(&self, cx: &mut JSContext, value: Finite<f32>) {
        if !self.is_outermost_svg_element() {
            return;
        }
        let scale = *value;
        let prev = self.current_scale.replace(scale);
        if prev != scale && self.is_document_root_svg() {
            self.force_dirty_for_reserialization(cx.no_gc());
        }
    }

    /// <https://svgwg.org/svg2-draft/struct.html#__svg__SVGSVGElement__createSVGTransform>
    fn CreateSVGTransform(&self, cx: &mut JSContext) -> DomRoot<SVGTransform> {
        SVGTransform::new(cx, &self.global())
    }

    /// <https://svgwg.org/svg2-draft/struct.html#__svg__SVGSVGElement__createSVGTransformFromMatrix>
    fn CreateSVGTransformFromMatrix(
        &self,
        cx: &mut JSContext,
        matrix: &DOMMatrix2DInit,
    ) -> Fallible<DomRoot<SVGTransform>> {
        let m = dommatrix2dinit_to_matrix(matrix)?;
        Ok(SVGTransform::new_with_matrix(cx, &self.global(), m))
    }

    /// <https://svgwg.org/svg2-draft/struct.html#__svg__SVGSVGElement__suspendRedraw>
    fn SuspendRedraw(&self, _max_wait_milliseconds: u32) -> u32 {
        1
    }

    /// <https://svgwg.org/svg2-draft/struct.html#__svg__SVGSVGElement__unsuspendRedraw>
    fn UnsuspendRedraw(&self, _suspend_handle_id: u32) {}

    /// <https://svgwg.org/svg2-draft/struct.html#__svg__SVGSVGElement__unsuspendRedrawAll>
    fn UnsuspendRedrawAll(&self) {}

    /// <https://svgwg.org/svg2-draft/struct.html#__svg__SVGSVGElement__forceRedraw>
    fn ForceRedraw(&self) {}
}

impl VirtualMethods for SVGSVGElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<SVGGraphicsElement>() as &dyn VirtualMethods)
    }

    fn attribute_mutated(
        &self,
        cx: &mut js::context::JSContext,
        attr: AttrRef<'_>,
        mutation: AttributeMutation,
    ) {
        self.skip_layout_requeue.store(false, Ordering::Release);
        self.super_type()
            .unwrap()
            .attribute_mutated(cx, attr, mutation);
        if *attr.namespace() == ns!() &&
            (matches!(
                attr.local_name(),
                &local_name!("viewBox") |
                    &local_name!("preserveAspectRatio") |
                    &local_name!("width") |
                    &local_name!("height")
            ) || str::eq_ignore_ascii_case(attr.local_name(), "viewbox") ||
                str::eq_ignore_ascii_case(attr.local_name(), "preserveaspectratio"))
        {
            self.upcast::<Node>().dirty(cx.no_gc(), NodeDamage::Other);
        }
    }

    fn attribute_affects_presentational_hints(&self, attr: AttrRef<'_>) -> bool {
        match attr.local_name() {
            &local_name!("width") | &local_name!("height") => true,
            _ => self
                .super_type()
                .unwrap()
                .attribute_affects_presentational_hints(attr),
        }
    }

    fn parse_plain_attribute(&self, name: &LocalName, value: DOMString) -> AttrValue {
        match *name {
            local_name!("width") | local_name!("height") => {
                let value = &value.str();
                let parser = &mut Parser::new(value);
                let doc = self.owner_document();
                let url = doc.url().into_url().into();
                let context = ParserContext::new(
                    Origin::Author,
                    &url,
                    None,
                    ParsingMode::ALLOW_UNITLESS_LENGTH,
                    doc.quirks_mode(),
                    /* namespaces = */ Default::default(),
                    None,
                    None,
                    /* attr_taint = */ Default::default(),
                );
                let val = LengthPercentage::parse_non_negative_quirky(
                    &context,
                    parser,
                    style::values::specified::AllowQuirks::Always,
                );
                AttrValue::LengthPercentage(value.to_string(), val.ok())
            },
            _ => self
                .super_type()
                .unwrap()
                .parse_plain_attribute(name, value),
        }
    }

    fn children_changed(&self, cx: &mut JSContext, mutation: &ChildrenMutation) {
        if let Some(super_type) = self.super_type() {
            super_type.children_changed(cx, mutation);
        }
    }

    fn bind_to_tree(&self, cx: &mut js::context::JSContext, context: &BindContext) {
        if let Some(s) = self.super_type() {
            s.bind_to_tree(cx, context);
        }
        if context.tree_connected && self.is_outermost_svg_element() {
            self.owner_document().register_svg_element(self);
        }
    }

    fn unbind_from_tree(&self, cx: &mut js::context::JSContext, context: &UnbindContext<'_>) {
        if let Some(s) = self.super_type() {
            s.unbind_from_tree(cx, context);
        }

        self.viewport_paused.set(false);
        self.owner_document().unregister_svg_element(self);
        self.invalidate_cached_serialized_subtree_and_rasterization_result(cx.no_gc());
    }
}

const MAX_VAR_DEPTH: usize = 8;

#[derive(Clone, PartialEq)]
enum ResolvedSvgPaint {
    None,
    Color(AbsoluteColor),
    Url(String),
}

#[derive(Clone, Copy)]
pub(super) struct SvgViewport {
    pub(super) vb_x: f64,
    pub(super) vb_y: f64,
    pub(super) vb_w: f64,
    pub(super) vb_h: f64,
    pub(super) vw: f64,
    pub(super) vh: f64,
}

impl SvgViewport {
    fn default_root() -> Self {
        Self {
            vb_x: 0.0,
            vb_y: 0.0,
            vb_w: 300.0,
            vb_h: 150.0,
            vw: 300.0,
            vh: 150.0,
        }
    }

    fn diagonal(&self) -> f64 {
        ((self.vb_w * self.vb_w + self.vb_h * self.vb_h) * 0.5).sqrt()
    }
}

#[derive(Clone)]
struct PendingUseElement {
    cloned_use: DomRoot<Element>,
    orig_use: DomRoot<Element>,
    fallback_style: Option<ServoArc<ComputedValues>>,
    viewport: SvgViewport,
}

struct UseExpansionContext {
    defs_node: Option<DomRoot<Node>>,
    next_id: usize,
    existing_ids: FxHashSet<String>,
    visited_ids: Vec<String>,
}

impl UseExpansionContext {
    fn new(root_node: &Node) -> Self {
        let mut existing_ids = FxHashSet::default();
        for node in root_node.traverse_preorder(ShadowIncluding::No) {
            if let Some(el) = node.downcast::<Element>() &&
                el.has_attribute(&local_name!("id"))
            {
                let id_val = el.get_string_attribute(&local_name!("id"));
                let trimmed = id_val.str().trim().to_owned();
                if !trimmed.is_empty() {
                    existing_ids.insert(trimmed);
                }
            }
        }
        Self {
            defs_node: find_direct_defs_child(root_node),
            next_id: 0,
            existing_ids,
            visited_ids: Vec::new(),
        }
    }

    fn get_or_create_defs(
        &mut self,
        cx: &mut JSContext,
        root_node: &Node,
        document: &Document,
    ) -> DomRoot<Node> {
        if let Some(ref defs) = self.defs_node {
            return defs.clone();
        }
        let defs_node = ensure_defs_child(cx, root_node, document);
        self.defs_node = Some(defs_node.clone());
        defs_node
    }
}

fn wrap_svg_root_children_with_scale(
    cx: &mut JSContext,
    document: &Document,
    root_node: &Node,
    scale: f64,
) {
    let children_to_wrap: Vec<DomRoot<Node>> = root_node
        .children()
        .filter(|child| {
            !child.downcast::<Element>().is_some_and(|el| {
                let name = el.local_name();
                is_svg_template_container(name) ||
                    name == &local_name!("style") ||
                    name == &local_name!("title") ||
                    name == &local_name!("desc") ||
                    name == &local_name!("metadata")
            })
        })
        .collect();
    if children_to_wrap.is_empty() {
        return;
    }
    let group_elem = Element::create(
        cx,
        QualName::new(None, ns!(svg), local_name!("g")),
        None,
        document,
        ElementCreator::ScriptCreated,
        CustomElementCreationMode::Asynchronous,
        None,
    );
    group_elem.set_attribute(
        cx,
        &local_name!("transform"),
        AttrValue::String(format!("scale({})", format_svg_f64(scale))),
    );
    let group_node = DomRoot::upcast::<Node>(group_elem);
    for child in children_to_wrap {
        let _ = group_node.AppendChild(cx, &child);
    }
    let _ = root_node.AppendChild(cx, &group_node);
}

fn ensure_defs_child(cx: &mut JSContext, root_node: &Node, document: &Document) -> DomRoot<Node> {
    if let Some(existing) = find_direct_defs_child(root_node) {
        return existing;
    }
    let defs_elem = Element::create(
        cx,
        QualName::new(None, ns!(svg), local_name!("defs")),
        None,
        document,
        ElementCreator::ScriptCreated,
        CustomElementCreationMode::Asynchronous,
        None,
    );
    let defs_node = DomRoot::upcast::<Node>(defs_elem);
    let _ = root_node.InsertBefore(cx, &defs_node, root_node.GetFirstChild().as_deref());
    defs_node
}

fn find_direct_defs_child(root_node: &Node) -> Option<DomRoot<Node>> {
    root_node.children().find(|child| {
        child
            .downcast::<Element>()
            .is_some_and(|el| el.local_name() == &local_name!("defs"))
    })
}

fn alloc_unique_use_id(next_id: &mut usize, existing_ids: &mut FxHashSet<String>) -> String {
    loop {
        let candidate = format!("__rovelo_use_{}", *next_id);
        *next_id += 1;
        if existing_ids.insert(candidate.clone()) {
            return candidate;
        }
    }
}

fn find_id_in_subtree(root: &Node, target_id: &str) -> bool {
    root.traverse_preorder(ShadowIncluding::No).any(|node| {
        node.downcast::<Element>().is_some_and(|el| {
            el.has_attribute(&local_name!("id")) &&
                el.get_string_attribute(&local_name!("id")).str().trim() == target_id
        })
    })
}

pub(super) fn get_use_href(element: &Element) -> Option<String> {
    if element.has_attribute(&local_name!("href")) {
        let href = element.get_string_attribute(&local_name!("href"));
        let raw = href.str();
        if !raw.trim().is_empty() {
            return Some(raw.to_owned());
        }
    }
    element
        .get_attribute_string_value_with_namespace(&ns!(xlink), &local_name!("href"))
        .filter(|s| !s.trim().is_empty())
}

fn set_element_href_attr(cx: &mut JSContext, element: &Element, value: &str) {
    // `Element::set_attribute` matches by local name across all namespaces and would mutate an
    // existing `xlink:href` in place before `remove_attribute(ns!(xlink), ...)` deletes it.
    element.set_attribute_with_namespace(
        cx,
        local_name!("href"),
        AttrValue::String(value.to_owned()),
        local_name!("href"),
        ns!(),
        None,
    );
    element.remove_attribute(cx, &ns!(xlink), &local_name!("href"));
}

fn normalize_element_href_attr(cx: &mut JSContext, element: &Element, href: &str) {
    let has_non_empty_href = element.has_attribute(&local_name!("href")) &&
        !element
            .get_string_attribute(&local_name!("href"))
            .str()
            .trim()
            .is_empty();
    if !has_non_empty_href {
        set_element_href_attr(cx, element, href);
    } else {
        element.remove_attribute(cx, &ns!(xlink), &local_name!("href"));
    }
}

fn normalize_xlink_href_in_subtree(cx: &mut JSContext, root_node: &Node) {
    for node in root_node.traverse_preorder(ShadowIncluding::No) {
        let Some(element) = node.downcast::<Element>() else {
            continue;
        };
        if let Some(value) =
            element.get_attribute_string_value_with_namespace(&ns!(xlink), &local_name!("href"))
        {
            normalize_element_href_attr(cx, element, &value);
        }
    }
}

pub(super) fn resolve_element_by_id_in_scope(
    cx: &mut JSContext,
    scope_node: &Node,
    document: &Document,
    id: DOMString,
) -> Option<DomRoot<Element>> {
    if let Some(shadow_root) = scope_node.containing_shadow_root() &&
        let Some(element) = shadow_root
            .upcast::<DocumentFragment>()
            .GetElementById(cx, id.clone())
    {
        return Some(element);
    }
    document.GetElementById(cx, id)
}

fn rewrite_url_id_refs(value: &str, id_map: &FxHashMap<String, String>) -> String {
    let mut result = value.to_owned();
    for (old_id, new_id) in id_map {
        let old_url = format!("url(#{old_id})");
        let new_url = format!("url(#{new_id})");
        if result.contains(&old_url) {
            result = result.replace(&old_url, &new_url);
        }
        let old_quoted_dq = format!("url(\"#{old_id}\")");
        if result.contains(&old_quoted_dq) {
            result = result.replace(&old_quoted_dq, &new_url);
        }
        let old_quoted_sq = format!("url('#{old_id}')");
        if result.contains(&old_quoted_sq) {
            result = result.replace(&old_quoted_sq, &new_url);
        }
        if result.trim() == format!("#{old_id}") {
            result = format!("#{new_id}");
        }
    }
    result
}

fn set_cloned_style_attribute(cx: &mut JSContext, elem: &Element, value: String) {
    let doc = elem.owner_document();
    let shared_lock = doc.style_shared_author_lock();
    let block = parse_style_attribute(
        &value,
        &UrlExtraData(doc.base_url().get_arc()),
        None,
        doc.quirks_mode(),
        CssRuleType::Style,
    );
    elem.set_attribute(
        cx,
        &local_name!("style"),
        AttrValue::Declaration {
            block: ServoArc::new(shared_lock.wrap(block)),
            lock: shared_lock.clone(),
            serialization: value.into(),
        },
    );
}

fn deduplicate_cloned_target_ids(
    cx: &mut JSContext,
    cloned_target: &Node,
    orig_id: &str,
    next_id: &mut usize,
    existing_ids: &mut FxHashSet<String>,
) -> String {
    let target_id = if existing_ids.insert(orig_id.to_owned()) {
        orig_id.to_owned()
    } else {
        alloc_unique_use_id(next_id, existing_ids)
    };
    if let Some(target_elem) = cloned_target.downcast::<Element>() &&
        target_id != orig_id
    {
        target_elem.set_attribute(
            cx,
            &local_name!("id"),
            AttrValue::Atom(Atom::from(target_id.as_str())),
        );
    }

    let mut id_map = FxHashMap::default();
    for node in cloned_target.traverse_preorder(ShadowIncluding::No).skip(1) {
        let Some(elem) = node.downcast::<Element>() else {
            continue;
        };
        if elem.has_attribute(&local_name!("id")) {
            let raw = elem.get_string_attribute(&local_name!("id"));
            let old = raw.str().trim().to_owned();
            if !old.is_empty() {
                if !existing_ids.insert(old.clone()) {
                    let new_id = alloc_unique_use_id(next_id, existing_ids);
                    elem.set_attribute(
                        cx,
                        &local_name!("id"),
                        AttrValue::Atom(Atom::from(new_id.as_str())),
                    );
                    id_map.insert(old, new_id);
                }
            }
        }
    }

    if !id_map.is_empty() {
        let ref_attrs = [
            local_name!("fill"),
            local_name!("stroke"),
            local_name!("clip-path"),
            local_name!("mask"),
            local_name!("filter"),
            local_name!("marker-start"),
            local_name!("marker-mid"),
            local_name!("marker-end"),
            local_name!("href"),
            local_name!("style"),
        ];
        for node in cloned_target.traverse_preorder(ShadowIncluding::No) {
            let Some(elem) = node.downcast::<Element>() else {
                continue;
            };
            for attr in &ref_attrs {
                if elem.has_attribute(attr) {
                    let raw = elem.get_string_attribute(attr);
                    let updated = rewrite_url_id_refs(&raw.str(), &id_map);
                    if updated != *raw.str() {
                        if attr == &local_name!("style") {
                            set_cloned_style_attribute(cx, elem, updated);
                        } else {
                            elem.set_attribute_with_namespace(
                                cx,
                                attr.clone(),
                                AttrValue::String(updated),
                                attr.clone(),
                                ns!(),
                                None,
                            );
                        }
                    }
                }
            }
            if let Some(raw) =
                elem.get_attribute_string_value_with_namespace(&ns!(xlink), &local_name!("href"))
            {
                let updated = rewrite_url_id_refs(&raw, &id_map);
                normalize_element_href_attr(cx, elem, &updated);
            }
        }
    }

    target_id
}

#[derive(Clone)]
struct ParentResolvedState {
    color: AbsoluteColor,
    fill: Option<ResolvedSvgPaint>,
    stroke: Option<ResolvedSvgPaint>,
}

struct SubtreeStyleContext<'a> {
    document: &'a Document,
    root_cloned_node: &'a Node,
    pre_resolved_styles: &'a FxHashMap<usize, ServoArc<ComputedValues>>,
    doc_url: &'a ServoUrl,
    parser_context: &'a ParserContext<'a>,
    style_locks: &'a SharedRwLocks,
    fallback_style: Option<&'a ServoArc<ComputedValues>>,
    in_use_clone: bool,
    use_element_styles: &'a mut Vec<PendingUseElement>,
    next_clip_id: &'a mut usize,
    has_non_scaling_stroke: &'a mut bool,
    root_layout_box: Option<(f64, f64)>,
}

fn node_address_key(node: &Node) -> usize {
    node.to_trusted_node_address().0 as usize
}

fn collect_unstyled_svg_element_addresses(
    root: &Node,
    include_root: bool,
    skip_existing: &FxHashMap<usize, ServoArc<ComputedValues>>,
    seen: &mut FxHashSet<usize>,
    out: &mut Vec<TrustedNodeAddress>,
) {
    let mut stack = Vec::new();
    if include_root {
        stack.push(DomRoot::from_ref(root));
    } else {
        for child in root.rev_children() {
            stack.push(child);
        }
    }
    while let Some(node) = stack.pop() {
        let Some(elem) = node.downcast::<Element>() else {
            continue;
        };
        if elem.local_name() == &local_name!("foreignObject") ||
            elem.local_name() == &local_name!("script")
        {
            continue;
        }
        if node.is_connected() && elem.style_without_reflow().is_none() {
            let addr = node.to_trusted_node_address();
            let key = addr.0 as usize;
            if !skip_existing.contains_key(&key) && seen.insert(key) {
                out.push(addr);
            }
        }
        for child in node.rev_children() {
            stack.push(child);
        }
    }
}

fn batch_resolve_unstyled_svg_styles(
    owner_window: &crate::dom::window::Window,
    root: &Node,
    include_root: bool,
    pre_resolved_styles: &mut FxHashMap<usize, ServoArc<ComputedValues>>,
) {
    let mut seen = FxHashSet::default();
    let mut batch_addrs = Vec::new();
    collect_unstyled_svg_element_addresses(
        root,
        include_root,
        pre_resolved_styles,
        &mut seen,
        &mut batch_addrs,
    );
    if batch_addrs.is_empty() {
        return;
    }
    let resolved = owner_window.resolve_styles_without_reflow(&batch_addrs);
    for (addr, style_opt) in batch_addrs.into_iter().zip(resolved) {
        if let Some(style) = style_opt {
            pre_resolved_styles.insert(addr.0 as usize, style);
        }
    }
}

/// Returns the computed style of `node`, or its nearest styled ancestor (or `fallback`
/// for unstyled `<use>` targets inside `display: none` sprites) without triggering reflow.
pub(super) fn effective_computed_style(
    node: &Node,
    fallback: Option<&ServoArc<ComputedValues>>,
) -> Option<ServoArc<ComputedValues>> {
    for ancestor in node.inclusive_ancestors(ShadowIncluding::No) {
        if let Some(element) = ancestor.downcast::<Element>() &&
            let Some(style) = element.style_without_reflow()
        {
            return Some(style);
        }
    }
    fallback.cloned()
}

fn format_srgb_legacy(color: AbsoluteColor) -> String {
    color.into_srgb_legacy().to_css_string()
}

fn format_svg_f64(v: f64) -> String {
    let clean = if !v.is_finite() || v == 0.0 { 0.0 } else { v };
    format!("{clean}")
}

fn format_svg_f32(v: f32) -> String {
    let clean = if !v.is_finite() || v == 0.0 { 0.0 } else { v };
    format!("{clean}")
}

fn format_svg_computed_url(url: &ComputedUrl, doc_url: &ServoUrl) -> String {
    if let Some(resolved) = url.url() &&
        let Some(fragment) = resolved.fragment() &&
        (resolved.as_str().starts_with('#') ||
            (resolved.origin() == doc_url.as_url().origin() &&
                resolved.path() == doc_url.as_url().path() &&
                resolved.query() == doc_url.as_url().query()))
    {
        return format!("url(#{fragment})");
    }
    url.to_css_string()
}

fn format_url_or_none(value: &UrlOrNone, doc_url: &ServoUrl) -> String {
    match value {
        UrlOrNone::None => String::from("none"),
        UrlOrNone::Url(url) => format_svg_computed_url(url, doc_url),
    }
}

fn resolve_svg_paint(
    paint: &SVGPaint,
    current_color: &AbsoluteColor,
    doc_url: &ServoUrl,
) -> Option<ResolvedSvgPaint> {
    match &paint.kind {
        SVGPaintKind::None => Some(ResolvedSvgPaint::None),
        SVGPaintKind::Color(color) => Some(ResolvedSvgPaint::Color(
            color.resolve_to_absolute(current_color),
        )),
        SVGPaintKind::PaintServer(url) => {
            Some(ResolvedSvgPaint::Url(format_svg_computed_url(url, doc_url)))
        },
        _ => None,
    }
}

fn paint_to_attr_string(paint: ResolvedSvgPaint) -> String {
    match paint {
        ResolvedSvgPaint::None => String::from("none"),
        ResolvedSvgPaint::Color(color) => format_srgb_legacy(color),
        ResolvedSvgPaint::Url(url) => url,
    }
}

pub(super) fn resolve_lp(lp: &ComputedLengthPercentage, basis: f64, zoom: f32) -> f64 {
    let zoom_f64 = if zoom > 0.0 { zoom as f64 } else { 1.0 };
    lp.to_pixel_length(Au::from_f64_px(basis * zoom_f64)).px() as f64 / zoom_f64
}

fn parse_svg_length_with_sign(raw: &str, basis: f64, allow_negative: bool) -> Option<f64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(pct) = trimmed.strip_suffix('%') {
        let val = pct.trim().parse::<f64>().ok()?;
        return (val.is_finite() && (allow_negative || val >= 0.0))
            .then_some(basis * (val / 100.0));
    }
    let numeric = trimmed.strip_suffix("px").unwrap_or(trimmed).trim();
    let val = numeric.parse::<f64>().ok()?;
    (val.is_finite() && (allow_negative || val >= 0.0)).then_some(val)
}

pub(super) fn parse_simple_svg_length(raw: &str, basis: f64) -> Option<f64> {
    parse_svg_length_with_sign(raw, basis, false)
}

pub(super) fn parse_signed_svg_length(raw: &str, basis: f64) -> Option<f64> {
    parse_svg_length_with_sign(raw, basis, true)
}

fn needs_svg_root_length_resolution(raw: &str) -> bool {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() || trimmed.ends_with('%') {
        return false;
    }
    trimmed.contains("var(") ||
        trimmed.contains("calc(") ||
        trimmed.contains("min(") ||
        trimmed.contains("max(") ||
        trimmed.contains("clamp(") ||
        trimmed.ends_with("rem") ||
        trimmed.ends_with("em") ||
        trimmed.ends_with("ch") ||
        trimmed.ends_with("ex") ||
        trimmed.ends_with("vw") ||
        trimmed.ends_with("vh") ||
        trimmed.ends_with("vmin") ||
        trimmed.ends_with("vmax")
}

pub(super) fn get_attr_value_ci(element: &Element, name: &LocalName) -> Option<String> {
    if let Some(value) = element.get_attribute_string_value_with_namespace(&ns!(), name) {
        return Some(value);
    }
    let lower = name.to_ascii_lowercase();
    if lower != *name {
        return element.get_attribute_string_value_with_namespace(&ns!(), &lower);
    }
    None
}

fn compute_svg_viewport(
    svg_elem: &Element,
    style: Option<&ComputedValues>,
    parent: SvgViewport,
) -> SvgViewport {
    compute_svg_viewport_with_zero(svg_elem, style, parent, false)
}

pub(super) fn compute_svg_viewport_with_zero(
    svg_elem: &Element,
    style: Option<&ComputedValues>,
    parent: SvgViewport,
    allow_zero_size: bool,
) -> SvgViewport {
    let zoom = style.map_or(1.0, |s| s.effective_zoom.value());
    let resolve_dim = |size: Option<&Size>, attr_name: &LocalName, fallback: f64| -> f64 {
        let valid = |v: f64| v.is_finite() && if allow_zero_size { v >= 0.0 } else { v > 0.0 };
        if let Some(Size::LengthPercentage(lp)) = size {
            let px = resolve_lp(&lp.0, fallback, zoom);
            if valid(px) {
                return px;
            }
        }
        get_attr_value_ci(svg_elem, attr_name)
            .and_then(|raw| parse_simple_svg_length(&raw, fallback))
            .filter(|v| valid(*v))
            .unwrap_or(fallback)
    };
    let vw = resolve_dim(
        style.map(|s| &s.get_position().width),
        &local_name!("width"),
        parent.vw,
    );
    let vh = resolve_dim(
        style.map(|s| &s.get_position().height),
        &local_name!("height"),
        parent.vh,
    );
    let (vb_x, vb_y, vb_w, vb_h) = get_attr_value_ci(svg_elem, &local_name!("viewBox"))
        .and_then(|raw| parse_view_box(&raw))
        .filter(|(_, _, w, h)| w.is_finite() && h.is_finite() && *w > 0.0 && *h > 0.0)
        .unwrap_or((0.0, 0.0, vw, vh));
    SvgViewport {
        vb_x,
        vb_y,
        vb_w,
        vb_h,
        vw,
        vh,
    }
}

fn format_color_interpolation(val: ColorInterpolation) -> &'static str {
    match val {
        ColorInterpolation::Auto => "auto",
        ColorInterpolation::Srgb => "sRGB",
        ColorInterpolation::Linearrgb => "linearRGB",
    }
}

fn format_shape_rendering(val: ShapeRendering) -> &'static str {
    match val {
        ShapeRendering::Auto => "auto",
        ShapeRendering::Optimizespeed => "optimizeSpeed",
        ShapeRendering::Crispedges => "crispEdges",
        ShapeRendering::Geometricprecision => "geometricPrecision",
    }
}

fn format_text_anchor(val: TextAnchor) -> &'static str {
    match val {
        TextAnchor::Start => "start",
        TextAnchor::Middle => "middle",
        TextAnchor::End => "end",
    }
}

fn format_fill_rule(val: FillRule) -> &'static str {
    match val {
        FillRule::Nonzero => "nonzero",
        FillRule::Evenodd => "evenodd",
    }
}

fn format_stroke_linecap(val: StrokeLinecap) -> &'static str {
    match val {
        StrokeLinecap::Butt => "butt",
        StrokeLinecap::Round => "round",
        StrokeLinecap::Square => "square",
    }
}

fn format_stroke_linejoin(val: StrokeLinejoin) -> &'static str {
    match val {
        StrokeLinejoin::Miter => "miter",
        StrokeLinejoin::Round => "round",
        StrokeLinejoin::Bevel => "bevel",
    }
}

fn format_clip_path(clip_path: &ClipPath, doc_url: &ServoUrl) -> Option<String> {
    match clip_path {
        ClipPath::None => Some(String::from("none")),
        ClipPath::Url(url) => Some(format_svg_computed_url(url, doc_url)),
        _ => None,
    }
}

fn format_mask_image(images: &[ComputedImage], doc_url: &ServoUrl) -> Option<String> {
    match images.first()? {
        ComputedImage::None => Some(String::from("none")),
        ComputedImage::Url(url) => Some(format_svg_computed_url(url, doc_url)),
        _ => None,
    }
}

pub(super) fn svg_element_transform_ref_box(
    elem: &Element,
    transform_box: TransformBox,
    viewbox: (f64, f64, f64, f64),
) -> (f64, f64, f64, f64) {
    thread_local! {
        static ACTIVE_TRANSFORM_REF_BOXES: std::cell::RefCell<Vec<usize>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }
    struct ReentrancyGuard;
    impl Drop for ReentrancyGuard {
        fn drop(&mut self) {
            ACTIVE_TRANSFORM_REF_BOXES.with(|active| {
                active.borrow_mut().pop();
            });
        }
    }

    let elem_ptr = elem as *const Element as usize;
    let is_reentrant = ACTIVE_TRANSFORM_REF_BOXES.with(|active| {
        let mut stack = active.borrow_mut();
        if stack.contains(&elem_ptr) {
            true
        } else {
            stack.push(elem_ptr);
            false
        }
    });
    if is_reentrant {
        return viewbox;
    }
    let _guard = ReentrancyGuard;

    match transform_box {
        TransformBox::FillBox |
        TransformBox::ContentBox |
        TransformBox::BorderBox |
        TransformBox::StrokeBox => elem
            .downcast::<SVGGraphicsElement>()
            .and_then(|g| g.bounding_box())
            .filter(|(x, y, w, h)| {
                x.is_finite() && y.is_finite() && w.is_finite() && h.is_finite()
            })
            .unwrap_or(viewbox),
        TransformBox::ViewBox => viewbox,
    }
}

pub(super) fn compute_css_transform_affine(
    style: &ComputedValues,
    ref_box: (f64, f64, f64, f64),
    attr_transform: Option<[f64; 6]>,
    use_zero_origin: bool,
) -> Option<[f64; 6]> {
    let box_style = style.get_box();
    let transform_list = &box_style.transform;
    let translate = style.get_translate();
    let scale = style.get_scale();
    let rotate = style.get_rotate();

    let has_transform_list = !transform_list.0.is_empty();
    let has_individual = !matches!(translate, GenericTranslate::None) ||
        !matches!(scale, GenericScale::None) ||
        !matches!(rotate, GenericRotate::None);
    if !has_transform_list && !has_individual {
        return attr_transform;
    }

    let (ref_x, ref_y, ref_w, ref_h) = ref_box;
    let zoom = style.effective_zoom.value();
    let zoom_f64 = if zoom > 0.0 { zoom as f64 } else { 1.0 };

    let base_transform = if has_transform_list {
        let ref_rect = Rect::new(
            Point2D::new(
                CSSPixelLength::new((ref_x * zoom_f64) as f32),
                CSSPixelLength::new((ref_y * zoom_f64) as f32),
            ),
            Size2D::new(
                CSSPixelLength::new((ref_w * zoom_f64) as f32),
                CSSPixelLength::new((ref_h * zoom_f64) as f32),
            ),
        );

        let (transform, is_3d) = transform_list
            .to_transform_3d_matrix(Some(&ref_rect))
            .or_else(|_| {
                let zero_rect = Rect::new(
                    Point2D::new(CSSPixelLength::new(0.0), CSSPixelLength::new(0.0)),
                    Size2D::new(CSSPixelLength::new(0.0), CSSPixelLength::new(0.0)),
                );
                transform_list.to_transform_3d_matrix(Some(&zero_rect))
            })
            .ok()?;

        let matrix = Matrix3D::from(transform);
        if !is_3d {
            let m2d = matrix.into_2d().ok()?;
            [
                m2d.a as f64,
                m2d.b as f64,
                m2d.c as f64,
                m2d.d as f64,
                m2d.e as f64 / zoom_f64,
                m2d.f as f64 / zoom_f64,
            ]
        } else {
            [
                matrix.m11 as f64,
                matrix.m12 as f64,
                matrix.m21 as f64,
                matrix.m22 as f64,
                matrix.m41 as f64 / zoom_f64,
                matrix.m42 as f64 / zoom_f64,
            ]
        }
    } else {
        attr_transform.unwrap_or(IDENTITY_AFFINE)
    };

    let scale_m = match scale {
        GenericScale::Scale(sx, sy, _) => [*sx as f64, 0.0, 0.0, *sy as f64, 0.0, 0.0],
        GenericScale::None => IDENTITY_AFFINE,
    };

    let rotate_m = match rotate {
        GenericRotate::None => IDENTITY_AFFINE,
        GenericRotate::Rotate(angle) => {
            let (sin, cos) = (angle.radians() as f64).sin_cos();
            [cos, sin, -sin, cos, 0.0, 0.0]
        },
        GenericRotate::Rotate3D(x, y, z, angle) => {
            let (x, y, z) = (*x as f64, *y as f64, *z as f64);
            let len = (x * x + y * y + z * z).sqrt();
            if len == 0.0 {
                IDENTITY_AFFINE
            } else {
                let m = Transform3D::rotation(
                    x / len,
                    y / len,
                    z / len,
                    euclid::Angle::radians(angle.radians() as f64),
                );
                [m.m11, m.m12, m.m21, m.m22, 0.0, 0.0]
            }
        },
    };

    let translate_m = match translate {
        GenericTranslate::None => IDENTITY_AFFINE,
        GenericTranslate::Translate(x, y, _) => [
            1.0,
            0.0,
            0.0,
            1.0,
            resolve_lp(x, ref_w, zoom),
            resolve_lp(y, ref_h, zoom),
        ],
    };

    let combined = mul_affine(
        translate_m,
        mul_affine(rotate_m, mul_affine(scale_m, base_transform)),
    );

    let (ox, oy) = if use_zero_origin {
        (0.0, 0.0)
    } else {
        let origin = &box_style.transform_origin;
        (
            ref_x + resolve_lp(&origin.horizontal, ref_w, zoom),
            ref_y + resolve_lp(&origin.vertical, ref_h, zoom),
        )
    };
    let [a, b, c, d, tx, ty] = combined;
    let e = tx + ox - a * ox - c * oy;
    let f = ty + oy - b * ox - d * oy;

    if !a.is_finite() ||
        !b.is_finite() ||
        !c.is_finite() ||
        !d.is_finite() ||
        !e.is_finite() ||
        !f.is_finite()
    {
        return None;
    }

    Some([a, b, c, d, e, f])
}

fn compute_css_transform_attr(
    cloned_elem: &Element,
    style: &ComputedValues,
    viewport: SvgViewport,
    allow_attr_base: bool,
    style_locks: &SharedRwLocks,
) -> Option<String> {
    let has_transform = !style.get_box().transform.0.is_empty();
    let has_individual = !matches!(style.get_translate(), GenericTranslate::None) ||
        !matches!(style.get_scale(), GenericScale::None) ||
        !matches!(style.get_rotate(), GenericRotate::None);
    if !has_transform && !has_individual {
        return None;
    }
    let attr_opt = if !has_transform && allow_attr_base {
        let attr_m = parse_elem_transform_affine(cloned_elem);
        (attr_m != IDENTITY_AFFINE).then_some(attr_m)
    } else {
        None
    };
    let ref_box = svg_element_transform_ref_box(
        cloned_elem,
        style.get_box().transform_box,
        (viewport.vb_x, viewport.vb_y, viewport.vb_w, viewport.vb_h),
    );
    let use_zero_origin = !has_matching_rule_declaration(
        style,
        style_locks,
        LonghandId::TransformOrigin,
        |origin| !matches!(origin, CascadeOrigin::UA),
    );
    let [a, b, c, d, e, f] =
        compute_css_transform_affine(style, ref_box, attr_opt, use_zero_origin)?;
    Some(format!(
        "matrix({} {} {} {} {} {})",
        format_svg_f64(a),
        format_svg_f64(b),
        format_svg_f64(c),
        format_svg_f64(d),
        format_svg_f64(e),
        format_svg_f64(f),
    ))
}

fn strip_css_properties_from_style(raw_style: &str, props_to_strip: &[&str]) -> String {
    if props_to_strip.is_empty() {
        return raw_style.to_owned();
    }
    let mut kept = Vec::new();
    for decl in split_css_declarations(raw_style) {
        if let Some((name, _)) = split_css_declaration(decl) {
            let trimmed_name = name.trim();
            if props_to_strip
                .iter()
                .any(|prop| trimmed_name.eq_ignore_ascii_case(prop))
            {
                continue;
            }
        }
        kept.push(decl.to_owned());
    }
    kept.join("; ")
}

pub(super) fn has_matching_rule_declaration(
    style: &ComputedValues,
    style_locks: &SharedRwLocks,
    longhand: LonghandId,
    origin_matches: impl Fn(CascadeOrigin) -> bool,
) -> bool {
    let Some(rule_node) = style.rules.as_ref() else {
        return false;
    };
    let author_guard = style_locks.author.read();
    let ua_or_user_guard = style_locks.ua_or_user.read();
    let guards = StylesheetGuards {
        author: &author_guard,
        ua_or_user: &ua_or_user_guard,
    };
    let prop_id = PropertyDeclarationId::Longhand(longhand);
    for rn in rule_node.self_and_ancestors() {
        let level = rn.cascade_level();
        if !origin_matches(level.origin()) {
            continue;
        }
        if let Some(source) = rn.style_source() &&
            source.read(level.guard(&guards)).contains(prop_id)
        {
            return true;
        }
    }
    false
}

fn sanitize_cloned_svg_element_attrs(cx: &mut JSContext, elem: &Element) {
    let strip_attrs: Vec<(Namespace, LocalName)> = elem
        .attrs()
        .borrow()
        .iter()
        .filter_map(|attr| {
            let ns_val = attr.namespace();
            let name_str: &str = &attr.local_name();
            let bytes = name_str.as_bytes();
            let is_inline_event_handler = bytes.len() > 2 &&
                bytes[0].eq_ignore_ascii_case(&b'o') &&
                bytes[1].eq_ignore_ascii_case(&b'n') &&
                bytes[2].is_ascii_lowercase();
            // `xml5ever::serialize::XmlSerializer` automatically emits `xmlns="..."` from each
            // element's `QualName.ns` and drops attribute prefixes when serializing `attrs()`.
            // Stripping explicit `xmlns` / `ns!(xmlns)` declarations prevents duplicate `xmlns`
            // attributes and malformed `xlink="http://www.w3.org/1999/xlink"` attributes;
            // `xlink:href` references are normalized to SVG 2 `href` before serialization.
            let is_xmlns_decl = *ns_val == ns!(xmlns) ||
                name_str == "xmlns" ||
                name_str.starts_with("xmlns:");
            if is_inline_event_handler || is_xmlns_decl {
                Some((ns_val.clone(), attr.local_name().clone()))
            } else {
                None
            }
        })
        .collect();
    for (ns_val, local) in strip_attrs {
        elem.remove_attribute(cx, &ns_val, &local);
    }
}

fn remove_attr_ci(cx: &mut JSContext, elem: &Element, name: &LocalName) {
    elem.remove_attribute(cx, &ns!(), name);
    let lower = name.to_ascii_lowercase();
    if lower != *name {
        elem.remove_attribute(cx, &ns!(), &lower);
    }
}

fn clone_subtree_for_svg_serialization(cx: &mut JSContext, node: &Node) -> DomRoot<Node> {
    clone_subtree_for_svg_serialization_into_doc(cx, node, None)
}

fn clone_subtree_for_svg_serialization_into_doc(
    cx: &mut JSContext,
    node: &Node,
    target_doc: Option<&Document>,
) -> DomRoot<Node> {
    let cloned = Node::clone(
        cx,
        node,
        target_doc,
        CloneChildrenFlag::DoNotCloneChildren,
        None,
    );
    let skip_children = if let Some(elem) = cloned.downcast::<Element>() {
        sanitize_cloned_svg_element_attrs(cx, elem);
        elem.local_name() == &local_name!("foreignObject") ||
            elem.local_name() == &local_name!("script")
    } else {
        false
    };
    if !skip_children {
        for child in node.children() {
            let child_clone = clone_subtree_for_svg_serialization_into_doc(cx, &child, target_doc);
            let _ = cloned.AppendChild(cx, &child_clone);
        }
    }
    cloned
}

/// Resolves CSS `var(...)`, `currentColor`, and Stylo-computed SVG properties/transforms
/// onto `cloned_node` by reading computed styles from the parallel live DOM `orig_node`.
fn resolve_subtree_styles(
    cx: &mut JSContext,
    orig_node: &Node,
    cloned_node: &Node,
    style_ctx: &mut SubtreeStyleContext<'_>,
    parent_state: Option<&ParentResolvedState>,
    is_root: bool,
    viewport: SvgViewport,
) {
    let mut next_state: Option<ParentResolvedState> = parent_state.cloned();
    let mut child_viewport = viewport;
    let mut own_style_opt: Option<ServoArc<ComputedValues>> = None;
    let mut effective_style_opt: Option<ServoArc<ComputedValues>> = None;
    let mut stripped_style_props: Vec<&'static str> = Vec::new();
    let mut path_length_style_overrides: Vec<(&'static str, String)> = Vec::new();
    let mut has_css_transform = false;
    let mut has_css_transform_decl = false;

    if let (Some(orig_elem), Some(cloned_elem)) = (
        orig_node.downcast::<Element>(),
        cloned_node.downcast::<Element>(),
    ) {
        if orig_elem.local_name() == &local_name!("foreignObject") ||
            orig_elem.local_name() == &local_name!("script")
        {
            return;
        }
        let own_style = orig_elem.style_without_reflow().or_else(|| {
            style_ctx
                .pre_resolved_styles
                .get(&node_address_key(orig_node))
                .cloned()
        });
        let effective_style = own_style
            .as_ref()
            .cloned()
            .or_else(|| effective_computed_style(orig_node, style_ctx.fallback_style));

        let ignore_nested_svg_css_size = !is_root &&
            orig_elem.local_name() == &local_name!("svg") &&
            !style_ctx.document.is_html_document();
        if !is_root && orig_elem.local_name() == &local_name!("svg") {
            // Per SVG WG PR #1059, CSS `width`/`height` properties do not apply to nested `<svg>`
            // in standalone SVG documents (no HTML ICB); compute its viewport from XML attributes.
            let vp_style = if ignore_nested_svg_css_size {
                None
            } else {
                effective_style.as_deref()
            };
            child_viewport = compute_svg_viewport(orig_elem, vp_style, viewport);
        }

        if cloned_elem.local_name() == &local_name!("use") {
            style_ctx.use_element_styles.push(PendingUseElement {
                cloned_use: DomRoot::from_ref(cloned_elem),
                orig_use: DomRoot::from_ref(orig_elem),
                fallback_style: effective_style.clone(),
                viewport: child_viewport,
            });
        }

        if let Some(style) = effective_style.as_deref() {
            let has_css_decl = |longhand: LonghandId| -> bool {
                has_matching_rule_declaration(style, style_ctx.style_locks, longhand, |origin| {
                    !matches!(origin, CascadeOrigin::UA | CascadeOrigin::PresHints)
                })
            };

            let has_own_color =
                has_css_decl(LonghandId::Color) || orig_elem.has_attribute(&local_name!("color"));
            let computed_color = if style_ctx.in_use_clone &&
                parent_state.is_none() &&
                !has_own_color &&
                let Some(fallback) = style_ctx.fallback_style
            {
                fallback.get_inherited_text().color
            } else {
                style.get_inherited_text().color
            };
            let current_color_css = format_srgb_legacy(computed_color);
            let lookup_var = |raw_name: &str| -> Option<String> {
                let stripped = custom_properties::parse_name(raw_name.trim()).ok()?;
                let name = Atom::from(stripped);
                style
                    .custom_properties()
                    .get_for_cssom(&name)
                    .map(|val| val.to_css_string())
            };

            resolve_element_presentation_attrs(
                cx,
                cloned_elem,
                &lookup_var,
                Some(computed_color),
                Some(current_color_css.as_str()),
                style_ctx.parser_context,
            );

            let style_flags = if cloned_elem.has_attribute(&local_name!("style")) {
                let raw_style = cloned_elem.get_string_attribute(&local_name!("style"));
                let (resolved_style, flags) = resolve_style_attribute(
                    &raw_style.str(),
                    &lookup_var,
                    Some(computed_color),
                    Some(current_color_css.as_str()),
                    style_ctx.parser_context,
                );
                if resolved_style != *raw_style.str() {
                    set_cloned_style_attribute(cx, cloned_elem, resolved_style);
                }
                flags
            } else {
                InlineStyleColorFlags::default()
            };

            let has_css_color = has_css_decl(LonghandId::Color);
            let has_resolved_color_attr = if cloned_elem.has_attribute(&local_name!("color")) {
                let color_attr = cloned_elem.get_string_attribute(&local_name!("color"));
                let color_str = color_attr.str();
                let trimmed = color_str.trim();
                !contains_unresolved_var(trimmed) && !trimmed.eq_ignore_ascii_case("inherit")
            } else {
                false
            };
            if has_css_color ||
                (!has_resolved_color_attr &&
                    !style_flags.has_color &&
                    (is_root || parent_state.is_some_and(|p| p.color != computed_color)))
            {
                cloned_elem.set_attribute(
                    cx,
                    &local_name!("color"),
                    AttrValue::String(current_color_css),
                );
                if has_css_color {
                    stripped_style_props.push("color");
                }
            }

            let svg_inherited = style.get_inherited_svg();
            let svg_reset = style.get_svg();
            let resolved_fill =
                resolve_svg_paint(&svg_inherited.fill, &computed_color, style_ctx.doc_url);
            let resolved_stroke =
                resolve_svg_paint(&svg_inherited.stroke, &computed_color, style_ctx.doc_url);

            if own_style.is_some() {
                let zoom = style.effective_zoom.value();
                let diag = child_viewport.diagonal();
                let root_inherited_ok = is_root && !style_ctx.in_use_clone;

                // Resolve root `<svg>` width/height when non-percentage relative CSS units
                // (e.g. `em`, `rem`, `calc(...)`, `vw`) are present, or when no `viewBox` is set
                // and root dimensions are missing/percentage so `usvg` renders at the laid-out
                // CSS pixel viewport instead of stretching a default 100x100 square.
                if is_root {
                    let has_valid_viewbox = get_attr_value_ci(orig_elem, &local_name!("viewBox"))
                        .and_then(|raw| parse_view_box(&raw))
                        .is_some_and(|(_, _, w, h)| {
                            w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0
                        });
                    for (attr_name, size, basis, layout_dim) in [
                        (
                            local_name!("width"),
                            &style.get_position().width,
                            style_ctx.root_layout_box.map_or(300.0, |(w, _)| w),
                            style_ctx.root_layout_box.map(|(w, _)| w),
                        ),
                        (
                            local_name!("height"),
                            &style.get_position().height,
                            style_ctx.root_layout_box.map_or(150.0, |(_, h)| h),
                            style_ctx.root_layout_box.map(|(_, h)| h),
                        ),
                    ] {
                        if cloned_elem.has_attribute(&attr_name) {
                            let raw = cloned_elem.get_string_attribute(&attr_name);
                            if has_valid_viewbox && raw.str().trim().ends_with('%') {
                                cloned_elem.remove_attribute(cx, &ns!(), &attr_name);
                            } else if !has_valid_viewbox &&
                                raw.str().trim().ends_with('%') &&
                                let Some(px) = layout_dim
                            {
                                let attr_value = cloned_elem.parse_attribute(
                                    &ns!(),
                                    &attr_name,
                                    DOMString::from(format_svg_f64(px)),
                                );
                                cloned_elem.set_attribute(cx, &attr_name, attr_value);
                            } else if needs_svg_root_length_resolution(&raw.str()) &&
                                let Size::LengthPercentage(lp) = size
                            {
                                let px = resolve_lp(&lp.0, basis, zoom);
                                if px.is_finite() && px >= 0.0 {
                                    let attr_value = cloned_elem.parse_attribute(
                                        &ns!(),
                                        &attr_name,
                                        DOMString::from(format_svg_f64(px)),
                                    );
                                    cloned_elem.set_attribute(cx, &attr_name, attr_value);
                                }
                            }
                        } else if !has_valid_viewbox && let Some(px) = layout_dim {
                            let attr_value = cloned_elem.parse_attribute(
                                &ns!(),
                                &attr_name,
                                DOMString::from(format_svg_f64(px)),
                            );
                            cloned_elem.set_attribute(cx, &attr_name, attr_value);
                        }
                    }
                }

                // Display / visibility / opacity
                if style.get_box().display.is_none() &&
                    has_matching_rule_declaration(
                        style,
                        style_ctx.style_locks,
                        LonghandId::Display,
                        |origin| origin != CascadeOrigin::UA,
                    )
                {
                    cloned_elem.set_attribute(
                        cx,
                        &local_name!("display"),
                        AttrValue::String(String::from("none")),
                    );
                } else if !style.get_box().display.is_none() &&
                    cloned_elem.has_attribute(&local_name!("display")) &&
                    cloned_elem
                        .get_string_attribute(&local_name!("display"))
                        .str()
                        .trim()
                        .eq_ignore_ascii_case("none")
                {
                    cloned_elem.set_attribute(
                        cx,
                        &local_name!("display"),
                        AttrValue::String(String::from("inline")),
                    );
                }

                if style.get_inherited_box().visibility !=
                    style::computed_values::visibility::T::Visible &&
                    !cloned_elem.has_attribute(&local_name!("visibility"))
                {
                    cloned_elem.set_attribute(
                        cx,
                        &local_name!("visibility"),
                        AttrValue::String(String::from("hidden")),
                    );
                } else if has_css_decl(LonghandId::Visibility) {
                    let vis_str = match style.get_inherited_box().visibility {
                        style::computed_values::visibility::T::Visible => "visible",
                        style::computed_values::visibility::T::Hidden => "hidden",
                        style::computed_values::visibility::T::Collapse => "collapse",
                    };
                    cloned_elem.set_attribute(
                        cx,
                        &local_name!("visibility"),
                        AttrValue::String(String::from(vis_str)),
                    );
                    stripped_style_props.push("visibility");
                }

                let opacity = style.get_effects().opacity;
                if has_css_decl(LonghandId::Opacity) ||
                    (opacity < 1.0 && !cloned_elem.has_attribute(&local_name!("opacity")))
                {
                    cloned_elem.set_attribute(
                        cx,
                        &local_name!("opacity"),
                        AttrValue::String(format_svg_f32(opacity.clamp(0.0, 1.0))),
                    );
                    if has_css_decl(LonghandId::Opacity) {
                        stripped_style_props.push("opacity");
                    }
                }

                // Fill / Stroke
                let parent_fill = if is_root {
                    Some(ResolvedSvgPaint::Color(AbsoluteColor::BLACK))
                } else {
                    parent_state.and_then(|p| p.fill.clone())
                };
                let has_css_fill = has_css_decl(LonghandId::Fill);
                if has_css_fill ||
                    (!style_flags.has_fill &&
                        !style_ctx.in_use_clone &&
                        !cloned_elem.has_attribute(&local_name!("fill")) &&
                        resolved_fill.is_some() &&
                        resolved_fill != parent_fill)
                {
                    if let Some(fill) = resolved_fill.clone() {
                        cloned_elem.set_attribute(
                            cx,
                            &local_name!("fill"),
                            AttrValue::String(paint_to_attr_string(fill)),
                        );
                        if has_css_fill {
                            stripped_style_props.push("fill");
                        }
                    }
                }

                let parent_stroke = if is_root {
                    Some(ResolvedSvgPaint::None)
                } else {
                    parent_state.and_then(|p| p.stroke.clone())
                };
                let has_css_stroke = has_css_decl(LonghandId::Stroke);
                if has_css_stroke ||
                    (!style_flags.has_stroke &&
                        !style_ctx.in_use_clone &&
                        !cloned_elem.has_attribute(&local_name!("stroke")) &&
                        resolved_stroke.is_some() &&
                        resolved_stroke != parent_stroke)
                {
                    if let Some(stroke) = resolved_stroke.clone() {
                        cloned_elem.set_attribute(
                            cx,
                            &local_name!("stroke"),
                            AttrValue::String(paint_to_attr_string(stroke)),
                        );
                        if has_css_stroke {
                            stripped_style_props.push("stroke");
                        }
                    }
                }

                // Inherited SVG stroke/fill/rendering/marker/text properties
                let mut set_propagated =
                    |attr_name: LocalName, prop_name: &'static str, value: String| {
                        let attr_value = cloned_elem.parse_attribute(
                            &ns!(),
                            &attr_name,
                            DOMString::from(value),
                        );
                        cloned_elem.set_attribute(cx, &attr_name, attr_value);
                        stripped_style_props.push(prop_name);
                    };

                if let SVGWidth::LengthPercentage(ref lp) = svg_inherited.stroke_width {
                    let px = resolve_lp(&lp.0, diag, zoom).max(0.0);
                    let has_css = has_css_decl(LonghandId::StrokeWidth);
                    if has_css ||
                        (root_inherited_ok &&
                            !cloned_elem.has_attribute(&local_name!("stroke-width")) &&
                            (px - 1.0).abs() > 1e-6)
                    {
                        set_propagated(
                            local_name!("stroke-width"),
                            "stroke-width",
                            format_svg_f64(px),
                        );
                    }
                }

                if has_css_decl(LonghandId::StrokeLinecap) ||
                    (root_inherited_ok &&
                        !cloned_elem.has_attribute(&local_name!("stroke-linecap")) &&
                        svg_inherited.stroke_linecap != StrokeLinecap::Butt)
                {
                    set_propagated(
                        local_name!("stroke-linecap"),
                        "stroke-linecap",
                        String::from(format_stroke_linecap(svg_inherited.stroke_linecap)),
                    );
                }

                if has_css_decl(LonghandId::StrokeLinejoin) ||
                    (root_inherited_ok &&
                        !cloned_elem.has_attribute(&local_name!("stroke-linejoin")) &&
                        svg_inherited.stroke_linejoin != StrokeLinejoin::Miter)
                {
                    set_propagated(
                        local_name!("stroke-linejoin"),
                        "stroke-linejoin",
                        String::from(format_stroke_linejoin(svg_inherited.stroke_linejoin)),
                    );
                }

                enum PathLengthScaling {
                    None,
                    Zero,
                    Factor(f64),
                }

                let mut clear_path_length = false;
                let path_length_scaling = if let Some(geom_elem) =
                    orig_elem.downcast::<SVGGeometryElement>() &&
                    let Some(path_length) = parse_svg_path_length_attr(orig_elem)
                {
                    clear_path_length = true;
                    if path_length == 0.0 {
                        PathLengthScaling::Zero
                    } else {
                        let actual_len = geom_elem.total_length_for_usvg_with_style_and_viewport(
                            Some(style),
                            child_viewport.vb_w,
                            child_viewport.vb_h,
                        );
                        if actual_len.is_finite() && actual_len > 0.0 {
                            PathLengthScaling::Factor(actual_len / path_length)
                        } else {
                            PathLengthScaling::None
                        }
                    }
                } else {
                    PathLengthScaling::None
                };

                if let SVGStrokeDashArray::Values(ref vals) = svg_inherited.stroke_dasharray {
                    let has_css = has_css_decl(LonghandId::StrokeDasharray);
                    let scaled_by_path_length =
                        !matches!(path_length_scaling, PathLengthScaling::None);
                    let zero_infinite_solid = matches!(
                        path_length_scaling,
                        PathLengthScaling::Zero
                    ) && vals
                        .first()
                        .is_some_and(|v| resolve_lp(&v.0, diag, zoom).max(0.0) > 0.0);
                    if has_css ||
                        (scaled_by_path_length && !vals.is_empty()) ||
                        (root_inherited_ok &&
                            !cloned_elem.has_attribute(&local_name!("stroke-dasharray")) &&
                            !vals.is_empty())
                    {
                        let scale = match path_length_scaling {
                            PathLengthScaling::Factor(s) => s,
                            PathLengthScaling::None | PathLengthScaling::Zero => 1.0,
                        };
                        let formatted = if vals.is_empty() || zero_infinite_solid {
                            String::from("none")
                        } else {
                            vals.iter()
                                .map(|v| {
                                    format_svg_f64((resolve_lp(&v.0, diag, zoom) * scale).max(0.0))
                                })
                                .collect::<Vec<_>>()
                                .join(" ")
                        };
                        if scaled_by_path_length && has_css {
                            path_length_style_overrides
                                .push(("stroke-dasharray", formatted.clone()));
                        }
                        set_propagated(
                            local_name!("stroke-dasharray"),
                            "stroke-dasharray",
                            formatted,
                        );
                    }
                }

                if let GenericSVGLength::LengthPercentage(ref lp) = svg_inherited.stroke_dashoffset
                {
                    let px = resolve_lp(lp, diag, zoom);
                    let has_css = has_css_decl(LonghandId::StrokeDashoffset);
                    let scaled_by_path_length =
                        !matches!(path_length_scaling, PathLengthScaling::None);
                    let zero_infinite_solid = matches!(
                        path_length_scaling,
                        PathLengthScaling::Zero
                    ) && matches!(
                        svg_inherited.stroke_dasharray,
                        SVGStrokeDashArray::Values(ref vals)
                            if vals.first().is_some_and(|v| resolve_lp(&v.0, diag, zoom).max(0.0) > 0.0)
                    );
                    let scaled_px = if zero_infinite_solid {
                        0.0
                    } else if let PathLengthScaling::Factor(scale) = path_length_scaling {
                        px * scale
                    } else {
                        px
                    };
                    if has_css ||
                        (scaled_by_path_length &&
                            (px.abs() > 1e-6 ||
                                zero_infinite_solid ||
                                cloned_elem.has_attribute(&local_name!("stroke-dashoffset")))) ||
                        (root_inherited_ok &&
                            !cloned_elem.has_attribute(&local_name!("stroke-dashoffset")) &&
                            px.abs() > 1e-6)
                    {
                        let formatted = format_svg_f64(scaled_px);
                        if scaled_by_path_length && has_css {
                            path_length_style_overrides
                                .push(("stroke-dashoffset", formatted.clone()));
                        }
                        set_propagated(
                            local_name!("stroke-dashoffset"),
                            "stroke-dashoffset",
                            formatted,
                        );
                    }
                }

                let miter = svg_inherited.stroke_miterlimit.0.max(1.0);
                if has_css_decl(LonghandId::StrokeMiterlimit) ||
                    (root_inherited_ok &&
                        !cloned_elem.has_attribute(&local_name!("stroke-miterlimit")) &&
                        (miter - 4.0).abs() > 1e-6)
                {
                    set_propagated(
                        local_name!("stroke-miterlimit"),
                        "stroke-miterlimit",
                        format_svg_f32(miter),
                    );
                }

                if let SVGOpacity::Opacity(opacity) = svg_inherited.stroke_opacity {
                    let clamped = opacity.clamp(0.0, 1.0);
                    if has_css_decl(LonghandId::StrokeOpacity) ||
                        (root_inherited_ok &&
                            !cloned_elem.has_attribute(&local_name!("stroke-opacity")) &&
                            clamped < 1.0)
                    {
                        set_propagated(
                            local_name!("stroke-opacity"),
                            "stroke-opacity",
                            format_svg_f32(clamped),
                        );
                    }
                }

                if let SVGOpacity::Opacity(opacity) = svg_inherited.fill_opacity {
                    let clamped = opacity.clamp(0.0, 1.0);
                    if has_css_decl(LonghandId::FillOpacity) ||
                        (root_inherited_ok &&
                            !cloned_elem.has_attribute(&local_name!("fill-opacity")) &&
                            clamped < 1.0)
                    {
                        set_propagated(
                            local_name!("fill-opacity"),
                            "fill-opacity",
                            format_svg_f32(clamped),
                        );
                    }
                }

                if has_css_decl(LonghandId::FillRule) ||
                    (root_inherited_ok &&
                        !cloned_elem.has_attribute(&local_name!("fill-rule")) &&
                        svg_inherited.fill_rule != FillRule::Nonzero)
                {
                    set_propagated(
                        local_name!("fill-rule"),
                        "fill-rule",
                        String::from(format_fill_rule(svg_inherited.fill_rule)),
                    );
                }

                if has_css_decl(LonghandId::ClipRule) ||
                    (root_inherited_ok &&
                        !cloned_elem.has_attribute(&local_name!("clip-rule")) &&
                        svg_inherited.clip_rule != FillRule::Nonzero)
                {
                    set_propagated(
                        local_name!("clip-rule"),
                        "clip-rule",
                        String::from(format_fill_rule(svg_inherited.clip_rule)),
                    );
                }

                if has_css_decl(LonghandId::PaintOrder) ||
                    (root_inherited_ok &&
                        !cloned_elem.has_attribute(&local_name!("paint-order")) &&
                        svg_inherited.paint_order != SVGPaintOrder::normal())
                {
                    set_propagated(
                        local_name!("paint-order"),
                        "paint-order",
                        svg_inherited.paint_order.to_css_string(),
                    );
                }

                if has_css_decl(LonghandId::VectorEffect) {
                    let ve = if svg_reset.vector_effect == VectorEffect::NONE {
                        "none"
                    } else {
                        *style_ctx.has_non_scaling_stroke = true;
                        "non-scaling-stroke"
                    };
                    set_propagated(
                        local_name!("vector-effect"),
                        "vector-effect",
                        String::from(ve),
                    );
                } else if cloned_elem
                    .get_attribute_string_value_with_namespace(
                        &ns!(),
                        &local_name!("vector-effect"),
                    )
                    .is_some_and(|v| v.trim().eq_ignore_ascii_case("non-scaling-stroke"))
                {
                    *style_ctx.has_non_scaling_stroke = true;
                }

                if has_css_decl(LonghandId::StopColor) {
                    let resolved = svg_reset.stop_color.resolve_to_absolute(&computed_color);
                    set_propagated(
                        local_name!("stop-color"),
                        "stop-color",
                        format_srgb_legacy(resolved),
                    );
                }

                if has_css_decl(LonghandId::StopOpacity) {
                    set_propagated(
                        local_name!("stop-opacity"),
                        "stop-opacity",
                        format_svg_f32(svg_reset.stop_opacity.clamp(0.0, 1.0)),
                    );
                }

                if has_css_decl(LonghandId::FloodColor) {
                    let resolved = svg_reset.flood_color.resolve_to_absolute(&computed_color);
                    set_propagated(
                        local_name!("flood-color"),
                        "flood-color",
                        format_srgb_legacy(resolved),
                    );
                }

                if has_css_decl(LonghandId::FloodOpacity) {
                    set_propagated(
                        local_name!("flood-opacity"),
                        "flood-opacity",
                        format_svg_f32(svg_reset.flood_opacity.clamp(0.0, 1.0)),
                    );
                }

                if has_css_decl(LonghandId::LightingColor) {
                    let resolved = svg_reset.lighting_color.resolve_to_absolute(&computed_color);
                    set_propagated(
                        local_name!("lighting-color"),
                        "lighting-color",
                        format_srgb_legacy(resolved),
                    );
                }

                if has_css_decl(LonghandId::TextAnchor) ||
                    (root_inherited_ok &&
                        !cloned_elem.has_attribute(&local_name!("text-anchor")) &&
                        svg_inherited.text_anchor != TextAnchor::Start)
                {
                    set_propagated(
                        local_name!("text-anchor"),
                        "text-anchor",
                        String::from(format_text_anchor(svg_inherited.text_anchor)),
                    );
                }

                if has_css_decl(LonghandId::ShapeRendering) ||
                    (root_inherited_ok &&
                        !cloned_elem.has_attribute(&local_name!("shape-rendering")) &&
                        svg_inherited.shape_rendering != ShapeRendering::Auto)
                {
                    set_propagated(
                        local_name!("shape-rendering"),
                        "shape-rendering",
                        String::from(format_shape_rendering(svg_inherited.shape_rendering)),
                    );
                }

                if has_css_decl(LonghandId::ColorInterpolation) ||
                    (root_inherited_ok &&
                        !cloned_elem.has_attribute(&local_name!("color-interpolation")) &&
                        svg_inherited.color_interpolation != ColorInterpolation::Srgb)
                {
                    set_propagated(
                        local_name!("color-interpolation"),
                        "color-interpolation",
                        String::from(format_color_interpolation(
                            svg_inherited.color_interpolation,
                        )),
                    );
                }

                if has_css_decl(LonghandId::ColorInterpolationFilters) ||
                    (root_inherited_ok &&
                        !cloned_elem.has_attribute(&local_name!("color-interpolation-filters")) &&
                        svg_inherited.color_interpolation_filters != ColorInterpolation::Linearrgb)
                {
                    set_propagated(
                        local_name!("color-interpolation-filters"),
                        "color-interpolation-filters",
                        String::from(format_color_interpolation(
                            svg_inherited.color_interpolation_filters,
                        )),
                    );
                }

                if has_css_decl(LonghandId::MarkerStart) ||
                    (root_inherited_ok &&
                        !cloned_elem.has_attribute(&local_name!("marker-start")) &&
                        !svg_inherited.marker_start.is_none())
                {
                    set_propagated(
                        local_name!("marker-start"),
                        "marker-start",
                        format_url_or_none(&svg_inherited.marker_start, style_ctx.doc_url),
                    );
                }

                if has_css_decl(LonghandId::MarkerMid) ||
                    (root_inherited_ok &&
                        !cloned_elem.has_attribute(&local_name!("marker-mid")) &&
                        !svg_inherited.marker_mid.is_none())
                {
                    set_propagated(
                        local_name!("marker-mid"),
                        "marker-mid",
                        format_url_or_none(&svg_inherited.marker_mid, style_ctx.doc_url),
                    );
                }

                if has_css_decl(LonghandId::MarkerEnd) ||
                    (root_inherited_ok &&
                        !cloned_elem.has_attribute(&local_name!("marker-end")) &&
                        !svg_inherited.marker_end.is_none())
                {
                    set_propagated(
                        local_name!("marker-end"),
                        "marker-end",
                        format_url_or_none(&svg_inherited.marker_end, style_ctx.doc_url),
                    );
                }

                let mut pending_polygon_clip: Option<(String, bool)> = None;
                if has_css_decl(LonghandId::ClipPath) {
                    if let Some(clip_path) =
                        format_clip_path(&svg_reset.clip_path, style_ctx.doc_url)
                    {
                        set_propagated(local_name!("clip-path"), "clip-path", clip_path);
                    } else if let ClipPath::Shape(ref shape, _) = svg_reset.clip_path &&
                        let BasicShape::Polygon(ref polygon) = **shape &&
                        polygon.coordinates.len() >= 3
                    {
                        let (rx, ry, rw, rh) = orig_elem
                            .downcast::<SVGGraphicsElement>()
                            .and_then(|g| g.bounding_box())
                            .filter(|(_, _, w, h)| {
                                w.is_finite() && h.is_finite() && *w > 0.0 && *h > 0.0
                            })
                            .unwrap_or((
                                child_viewport.vb_x,
                                child_viewport.vb_y,
                                child_viewport.vb_w,
                                child_viewport.vb_h,
                            ));
                        let mut pts = Vec::with_capacity(polygon.coordinates.len());
                        for coord in polygon.coordinates.iter() {
                            let px = rx + resolve_lp(&coord.0, rw, zoom);
                            let py = ry + resolve_lp(&coord.1, rh, zoom);
                            if px.is_finite() && py.is_finite() {
                                pts.push(format!("{},{}", format_svg_f64(px), format_svg_f64(py)));
                            }
                        }
                        if pts.len() >= 3 {
                            pending_polygon_clip =
                                Some((pts.join(" "), polygon.fill == StyleFillRule::Evenodd));
                        }
                    }
                }

                let mut strip_mask_image = false;
                if !is_root &&
                    has_css_decl(LonghandId::MaskImage) &&
                    let Some(mask) = format_mask_image(&svg_reset.mask_image.0, style_ctx.doc_url)
                {
                    set_propagated(local_name!("mask"), "mask", mask);
                    strip_mask_image = true;
                }

                // Geometry properties: only propagate when authored via CSS (never inject default 0)
                if orig_elem.local_name() == &local_name!("path") && has_css_decl(LonghandId::D) {
                    let path_data = match &svg_reset.d {
                        DProperty::Path(data) => {
                            let mut s = String::new();
                            let _ = data.to_css(&mut CssWriter::new(&mut s), false);
                            s
                        },
                        DProperty::None => String::from("none"),
                    };
                    set_propagated(local_name!("d"), "d", path_data);
                }

                if has_css_decl(LonghandId::Cx) {
                    set_propagated(
                        local_name!("cx"),
                        "cx",
                        format_svg_f64(resolve_lp(&svg_reset.cx, child_viewport.vb_w, zoom)),
                    );
                }
                if has_css_decl(LonghandId::Cy) {
                    set_propagated(
                        local_name!("cy"),
                        "cy",
                        format_svg_f64(resolve_lp(&svg_reset.cy, child_viewport.vb_h, zoom)),
                    );
                }
                if has_css_decl(LonghandId::R) {
                    set_propagated(
                        local_name!("r"),
                        "r",
                        format_svg_f64(resolve_lp(&svg_reset.r.0, diag, zoom).max(0.0)),
                    );
                }
                let mut clear_rx = false;
                if has_css_decl(LonghandId::Rx) {
                    match &svg_reset.rx {
                        NonNegativeLengthPercentageOrAuto::Auto => {
                            clear_rx = true;
                        },
                        NonNegativeLengthPercentageOrAuto::LengthPercentage(lp) => {
                            set_propagated(
                                local_name!("rx"),
                                "rx",
                                format_svg_f64(
                                    resolve_lp(&lp.0, child_viewport.vb_w, zoom).max(0.0),
                                ),
                            );
                        },
                    }
                }
                let mut clear_ry = false;
                if has_css_decl(LonghandId::Ry) {
                    match &svg_reset.ry {
                        NonNegativeLengthPercentageOrAuto::Auto => {
                            clear_ry = true;
                        },
                        NonNegativeLengthPercentageOrAuto::LengthPercentage(lp) => {
                            set_propagated(
                                local_name!("ry"),
                                "ry",
                                format_svg_f64(
                                    resolve_lp(&lp.0, child_viewport.vb_h, zoom).max(0.0),
                                ),
                            );
                        },
                    }
                }
                if has_css_decl(LonghandId::X) {
                    set_propagated(
                        local_name!("x"),
                        "x",
                        format_svg_f64(resolve_lp(&svg_reset.x, child_viewport.vb_w, zoom)),
                    );
                }
                if has_css_decl(LonghandId::Y) {
                    set_propagated(
                        local_name!("y"),
                        "y",
                        format_svg_f64(resolve_lp(&svg_reset.y, child_viewport.vb_h, zoom)),
                    );
                }
                let mut strip_nested_svg_width = false;
                let mut strip_nested_svg_height = false;
                if !is_root && has_css_decl(LonghandId::Width) {
                    if ignore_nested_svg_css_size {
                        strip_nested_svg_width = true;
                    } else if let Size::LengthPercentage(ref lp) = style.get_position().width {
                        set_propagated(
                            local_name!("width"),
                            "width",
                            format_svg_f64(resolve_lp(&lp.0, child_viewport.vb_w, zoom).max(0.0)),
                        );
                    }
                }
                if !is_root && has_css_decl(LonghandId::Height) {
                    if ignore_nested_svg_css_size {
                        strip_nested_svg_height = true;
                    } else if let Size::LengthPercentage(ref lp) = style.get_position().height {
                        set_propagated(
                            local_name!("height"),
                            "height",
                            format_svg_f64(resolve_lp(&lp.0, child_viewport.vb_h, zoom).max(0.0)),
                        );
                    }
                }

                // Font properties for `<text>`/`<tspan>` when styled via CSS
                let font_style = style.get_font();
                if has_css_decl(LonghandId::FontSize) {
                    let zoom_f64 = if zoom > 0.0 { zoom as f64 } else { 1.0 };
                    let fs_px = font_style.font_size.computed_size().px() as f64 / zoom_f64;
                    if fs_px.is_finite() && fs_px >= 0.0 {
                        set_propagated(
                            local_name!("font-size"),
                            "font-size",
                            format_svg_f64(fs_px),
                        );
                    }
                }
                if has_css_decl(LonghandId::FontFamily) {
                    set_propagated(
                        local_name!("font-family"),
                        "font-family",
                        font_style.font_family.to_css_string(),
                    );
                }
                if has_css_decl(LonghandId::FontWeight) {
                    set_propagated(
                        local_name!("font-weight"),
                        "font-weight",
                        font_style.font_weight.to_css_string(),
                    );
                }
                if has_css_decl(LonghandId::FontStyle) {
                    set_propagated(
                        local_name!("font-style"),
                        "font-style",
                        font_style.font_style.to_css_string(),
                    );
                }

                // Release closure borrows on `cx` and `stripped_style_props` before direct mutations.
                drop(set_propagated);
                if let Some((points_str, evenodd)) = pending_polygon_clip {
                    let clip_id = format!("__rovelo_clip_{}", *style_ctx.next_clip_id);
                    *style_ctx.next_clip_id += 1;
                    let defs_node =
                        ensure_defs_child(cx, style_ctx.root_cloned_node, style_ctx.document);
                    let clip_elem = Element::create(
                        cx,
                        QualName::new(None, ns!(svg), local_name!("clipPath")),
                        None,
                        style_ctx.document,
                        ElementCreator::ScriptCreated,
                        CustomElementCreationMode::Asynchronous,
                        None,
                    );
                    clip_elem.set_attribute(
                        cx,
                        &local_name!("id"),
                        AttrValue::Atom(Atom::from(clip_id.as_str())),
                    );
                    let poly_elem = Element::create(
                        cx,
                        QualName::new(None, ns!(svg), local_name!("polygon")),
                        None,
                        style_ctx.document,
                        ElementCreator::ScriptCreated,
                        CustomElementCreationMode::Asynchronous,
                        None,
                    );
                    poly_elem.set_attribute(
                        cx,
                        &local_name!("points"),
                        AttrValue::String(points_str),
                    );
                    if evenodd {
                        poly_elem.set_attribute(
                            cx,
                            &local_name!("clip-rule"),
                            AttrValue::String(String::from("evenodd")),
                        );
                    }
                    let _ = clip_elem
                        .upcast::<Node>()
                        .AppendChild(cx, poly_elem.upcast());
                    let _ = defs_node.AppendChild(cx, clip_elem.upcast());
                    cloned_elem.set_attribute(
                        cx,
                        &local_name!("clip-path"),
                        AttrValue::String(format!("url(#{clip_id})")),
                    );
                    stripped_style_props.push("clip-path");
                }
                if strip_mask_image {
                    stripped_style_props.push("mask-image");
                }
                if strip_nested_svg_width {
                    stripped_style_props.push("width");
                }
                if strip_nested_svg_height {
                    stripped_style_props.push("height");
                }
                if clear_rx {
                    cloned_elem.remove_attribute(cx, &ns!(), &local_name!("rx"));
                    stripped_style_props.push("rx");
                }
                if clear_ry {
                    cloned_elem.remove_attribute(cx, &ns!(), &local_name!("ry"));
                    stripped_style_props.push("ry");
                }
                if clear_path_length {
                    remove_attr_ci(cx, cloned_elem, &local_name!("pathLength"));
                }

                has_css_transform_decl = has_css_decl(LonghandId::Transform);
                let has_individual_transform = has_css_decl(LonghandId::Translate) ||
                    has_css_decl(LonghandId::Scale) ||
                    has_css_decl(LonghandId::Rotate) ||
                    !matches!(style.get_translate(), GenericTranslate::None) ||
                    !matches!(style.get_scale(), GenericScale::None) ||
                    !matches!(style.get_rotate(), GenericRotate::None);
                has_css_transform = !is_root &&
                    (has_css_transform_decl ||
                        has_individual_transform ||
                        !style.get_box().transform.0.is_empty());
            }

            next_state = Some(ParentResolvedState {
                color: computed_color,
                fill: resolved_fill,
                stroke: resolved_stroke,
            });
        }

        own_style_opt = own_style;
        effective_style_opt = effective_style;
    }

    for (orig_child, cloned_child) in orig_node.children().zip(cloned_node.children()) {
        resolve_subtree_styles(
            cx,
            &orig_child,
            &cloned_child,
            style_ctx,
            next_state.as_ref(),
            false,
            child_viewport,
        );
    }

    // Postorder CSS `transform` + `transform-origin` + `transform-box` resolution on non-root
    // SVG elements so `<g transform-box="fill-box">` sees already-resolved child geometry.
    if !is_root &&
        has_css_transform &&
        own_style_opt.is_some() &&
        let (Some(cloned_elem), Some(style)) = (
            cloned_node.downcast::<Element>(),
            effective_style_opt.as_deref(),
        )
    {
        if let Some(matrix_attr) = compute_css_transform_attr(
            cloned_elem,
            style,
            child_viewport,
            !has_css_transform_decl,
            style_ctx.style_locks,
        ) {
            cloned_elem.set_attribute(
                cx,
                &local_name!("transform"),
                AttrValue::String(matrix_attr),
            );
            stripped_style_props.push("transform");
            stripped_style_props.push("translate");
            stripped_style_props.push("scale");
            stripped_style_props.push("rotate");
            stripped_style_props.push("transform-origin");
            stripped_style_props.push("transform-box");
        } else if has_css_transform_decl && style.get_box().transform.0.is_empty() {
            cloned_elem.remove_attribute(cx, &ns!(), &local_name!("transform"));
            stripped_style_props.push("transform");
            stripped_style_props.push("translate");
            stripped_style_props.push("scale");
            stripped_style_props.push("rotate");
            stripped_style_props.push("transform-origin");
            stripped_style_props.push("transform-box");
        }
    }

    if let Some(cloned_elem) = cloned_node.downcast::<Element>() {
        let mut next_style = if !stripped_style_props.is_empty() &&
            cloned_elem.has_attribute(&local_name!("style"))
        {
            let raw_style = cloned_elem.get_string_attribute(&local_name!("style"));
            let updated = strip_css_properties_from_style(&raw_style.str(), &stripped_style_props);
            Some((raw_style.str().to_owned(), updated))
        } else {
            None
        };
        if !path_length_style_overrides.is_empty() {
            let mut base = next_style
                .take()
                .map(|(_, updated)| updated)
                .unwrap_or_else(|| {
                    if cloned_elem.has_attribute(&local_name!("style")) {
                        cloned_elem
                            .get_string_attribute(&local_name!("style"))
                            .str()
                            .to_owned()
                    } else {
                        String::new()
                    }
                });
            for (prop, val) in path_length_style_overrides {
                if !base.is_empty() && !base.trim_end().ends_with(';') {
                    base.push_str("; ");
                } else if !base.is_empty() && !base.ends_with(' ') {
                    base.push(' ');
                }
                base.push_str(prop);
                base.push_str(": ");
                base.push_str(&val);
                base.push_str(" !important");
            }
            set_cloned_style_attribute(cx, cloned_elem, base);
        } else if let Some((raw, updated)) = next_style {
            if updated.is_empty() {
                cloned_elem.remove_attribute(cx, &ns!(), &local_name!("style"));
            } else if updated != raw {
                set_cloned_style_attribute(cx, cloned_elem, updated);
            }
        }
    }
}

fn resolve_element_presentation_attrs(
    cx: &mut JSContext,
    cloned_elem: &Element,
    lookup_var: &impl Fn(&str) -> Option<String>,
    current_color: Option<AbsoluteColor>,
    current_color_css: Option<&str>,
    parser_context: &ParserContext<'_>,
) {
    let attrs = [
        local_name!("fill"),
        local_name!("stroke"),
        local_name!("color"),
        local_name!("stop-color"),
        local_name!("flood-color"),
        local_name!("lighting-color"),
    ];
    for attr_name in &attrs {
        if !cloned_elem.has_attribute(attr_name) {
            continue;
        }
        let raw_value = cloned_elem.get_string_attribute(attr_name);
        let resolved = resolve_svg_paint_value(
            &raw_value.str(),
            lookup_var,
            current_color,
            current_color_css,
            Some(parser_context),
        );
        if resolved != *raw_value.str() {
            cloned_elem.set_attribute(cx, attr_name, AttrValue::String(resolved));
        }
    }
}

#[derive(Default)]
struct InlineStyleColorFlags {
    has_color: bool,
    has_fill: bool,
    has_stroke: bool,
}

fn resolve_style_attribute(
    raw_style: &str,
    lookup_var: &impl Fn(&str) -> Option<String>,
    current_color: Option<AbsoluteColor>,
    current_color_css: Option<&str>,
    parser_context: &ParserContext<'_>,
) -> (String, InlineStyleColorFlags) {
    resolve_style_attribute_inner(
        raw_style,
        lookup_var,
        current_color,
        current_color_css,
        Some(parser_context),
    )
}

fn resolve_style_attribute_inner(
    raw_style: &str,
    lookup_var: &impl Fn(&str) -> Option<String>,
    current_color: Option<AbsoluteColor>,
    current_color_css: Option<&str>,
    parser_context: Option<&ParserContext<'_>>,
) -> (String, InlineStyleColorFlags) {
    let mut flags = InlineStyleColorFlags::default();
    let mut out_decls = Vec::new();

    for decl in split_css_declarations(raw_style) {
        let Some((name, value)) = split_css_declaration(decl) else {
            out_decls.push(decl.to_owned());
            continue;
        };
        let trimmed_name = name.trim();
        if trimmed_name.starts_with("--") {
            out_decls.push(decl.to_owned());
            continue;
        }

        let (core_value, important) = split_important_suffix(value);
        let resolved_core = if is_svg_color_css_property(trimmed_name) {
            resolve_svg_paint_value(
                core_value,
                lookup_var,
                current_color,
                current_color_css,
                parser_context,
            )
        } else {
            resolve_value_vars_and_current_color(core_value, lookup_var, current_color_css)
        };

        if trimmed_name.eq_ignore_ascii_case("color") && !contains_unresolved_var(&resolved_core) {
            flags.has_color = true;
        } else if trimmed_name.eq_ignore_ascii_case("fill") {
            flags.has_fill = true;
        } else if trimmed_name.eq_ignore_ascii_case("stroke") {
            flags.has_stroke = true;
        }

        if important {
            out_decls.push(format!("{trimmed_name}: {resolved_core} !important"));
        } else {
            out_decls.push(format!("{trimmed_name}: {resolved_core}"));
        }
    }

    (out_decls.join("; "), flags)
}

fn is_svg_color_css_property(name: &str) -> bool {
    name.eq_ignore_ascii_case("fill") ||
        name.eq_ignore_ascii_case("stroke") ||
        name.eq_ignore_ascii_case("color") ||
        name.eq_ignore_ascii_case("stop-color") ||
        name.eq_ignore_ascii_case("flood-color") ||
        name.eq_ignore_ascii_case("lighting-color")
}

fn resolve_svg_paint_value(
    raw_value: &str,
    lookup_var: &impl Fn(&str) -> Option<String>,
    current_color: Option<AbsoluteColor>,
    current_color_css: Option<&str>,
    parser_context: Option<&ParserContext<'_>>,
) -> String {
    let resolved = resolve_value_vars_and_current_color(raw_value, lookup_var, current_color_css);
    let trimmed = resolved.trim();
    let Some(context) = parser_context else {
        return resolved;
    };
    // Convert modern CSS Color 4/5 syntax (e.g. `oklch(...)`, `color-mix(...)`, `color(...)`)
    // into legacy `rgb(...)`/`rgba(...)` for `usvg`/`svgtypes` compatibility.
    if trimmed != raw_value.trim() || looks_like_modern_css_color(trimmed) {
        let mut parser = Parser::new(trimmed);
        if let Ok(computed) = SpecifiedColor::parse_and_compute(context, &mut parser, None) {
            if let Some(abs) = computed.as_absolute() {
                return format_srgb_legacy(*abs);
            }
            if let Some(cc) = current_color {
                return format_srgb_legacy(computed.resolve_to_absolute(&cc));
            }
        }
    }
    resolved
}

fn resolve_value_vars_and_current_color(
    raw_value: &str,
    lookup_var: &impl Fn(&str) -> Option<String>,
    current_color_css: Option<&str>,
) -> String {
    let with_vars = resolve_var_references(raw_value, 0, lookup_var);
    match current_color_css {
        Some(color_css) => replace_current_color(&with_vars, color_css),
        None => with_vars,
    }
}

fn looks_like_modern_css_color(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    lower.starts_with("oklch(") ||
        lower.starts_with("oklab(") ||
        lower.starts_with("lch(") ||
        lower.starts_with("lab(") ||
        lower.starts_with("color(") ||
        lower.starts_with("color-mix(") ||
        lower.starts_with("light-dark(") ||
        (lower.starts_with("rgb(") && lower.contains('/')) ||
        (lower.starts_with("hsl(") && lower.contains('/'))
}

#[derive(Default)]
struct CssScanState {
    paren_depth: usize,
    in_quote: Option<u8>,
    escaped: bool,
}

impl CssScanState {
    /// Advances state for `b` and returns `true` if `b` is outside string literals.
    fn step(&mut self, b: u8) -> bool {
        if let Some(q) = self.in_quote {
            if self.escaped {
                self.escaped = false;
            } else if b == b'\\' {
                self.escaped = true;
            } else if b == q {
                self.in_quote = None;
            }
            return false;
        }
        match b {
            b'\'' | b'"' => {
                self.in_quote = Some(b);
                false
            },
            b'(' => {
                self.paren_depth += 1;
                true
            },
            b')' => {
                self.paren_depth = self.paren_depth.saturating_sub(1);
                true
            },
            _ => true,
        }
    }
}

fn contains_unresolved_var(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut scan = CssScanState::default();
    for (i, &b) in bytes.iter().enumerate() {
        if !scan.step(b) {
            continue;
        }
        if (i == 0 || !is_css_ident_char(bytes[i - 1])) &&
            bytes[i..].len() >= 4 &&
            bytes[i..i + 4].eq_ignore_ascii_case(b"var(")
        {
            return true;
        }
    }
    false
}

fn is_css_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}

/// Expands CSS `var(--name[, fallback])` calls up to `MAX_VAR_DEPTH` levels.
fn resolve_var_references(
    input: &str,
    depth: usize,
    lookup_var: &impl Fn(&str) -> Option<String>,
) -> String {
    if depth >= MAX_VAR_DEPTH ||
        !input
            .as_bytes()
            .windows(4)
            .any(|w| w.eq_ignore_ascii_case(b"var("))
    {
        return input.to_owned();
    }

    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut last_copied = 0;
    let mut i = 0;
    let mut scan = CssScanState::default();

    while i < bytes.len() {
        let prev_unquoted = scan.in_quote.is_none();
        if prev_unquoted &&
            (i == 0 || !is_css_ident_char(bytes[i - 1])) &&
            bytes.len() - i >= 4 &&
            bytes[i..i + 4].eq_ignore_ascii_case(b"var(")
        {
            if let Some(close_idx) = find_matching_paren(bytes, i + 4) {
                let inner = &input[i + 4..close_idx];
                let (var_name, fallback) = split_var_args(inner);
                if custom_properties::parse_name(var_name).is_ok() {
                    let replacement = if let Some(val) = lookup_var(var_name) {
                        Some(resolve_var_references(&val, depth + 1, lookup_var))
                    } else {
                        fallback.map(|fb| resolve_var_references(fb.trim(), depth + 1, lookup_var))
                    };
                    if let Some(replacement) = replacement {
                        out.push_str(&input[last_copied..i]);
                        out.push_str(&replacement);
                        i = close_idx + 1;
                        last_copied = i;
                        continue;
                    }
                }
            }
            // Advance past `v` normally via `scan.step` below if unresolved/unclosed.
        }
        scan.step(bytes[i]);
        i += 1;
    }

    if last_copied == 0 {
        return input.to_owned();
    }
    out.push_str(&input[last_copied..]);
    out
}

fn find_matching_paren(bytes: &[u8], start: usize) -> Option<usize> {
    let mut scan = CssScanState {
        paren_depth: 1,
        ..Default::default()
    };
    for (offset, &b) in bytes[start..].iter().enumerate() {
        if scan.step(b) && b == b')' && scan.paren_depth == 0 {
            return Some(start + offset);
        }
    }
    None
}

fn split_var_args(inner: &str) -> (&str, Option<&str>) {
    let mut scan = CssScanState::default();
    for (i, &b) in inner.as_bytes().iter().enumerate() {
        if scan.step(b) && scan.paren_depth == 0 && b == b',' {
            return (inner[..i].trim(), Some(&inner[i + 1..]));
        }
    }
    (inner.trim(), None)
}

/// Replaces standalone `currentColor` tokens (case-insensitive) outside quotes.
fn replace_current_color(input: &str, replacement: &str) -> String {
    const NEEDLE: &[u8] = b"currentcolor";
    let bytes = input.as_bytes();
    if bytes.len() < NEEDLE.len() {
        return input.to_owned();
    }

    let mut out = String::with_capacity(input.len());
    let mut last_copied = 0;
    let mut i = 0;
    let mut scan = CssScanState::default();

    while i + NEEDLE.len() <= bytes.len() {
        if !scan.step(bytes[i]) {
            i += 1;
            continue;
        }
        let before_ok = i == 0 || !is_css_ident_char(bytes[i - 1]);
        let after_ok =
            i + NEEDLE.len() == bytes.len() || !is_css_ident_char(bytes[i + NEEDLE.len()]);
        if before_ok && after_ok && bytes[i..i + NEEDLE.len()].eq_ignore_ascii_case(NEEDLE) {
            out.push_str(&input[last_copied..i]);
            out.push_str(replacement);
            i += NEEDLE.len();
            last_copied = i;
            continue;
        }

        i += 1;
    }

    if last_copied == 0 {
        return input.to_owned();
    }
    out.push_str(&input[last_copied..]);
    out
}

fn split_css_declarations(style: &str) -> Vec<&str> {
    let mut decls = Vec::new();
    let mut start = 0;
    let mut scan = CssScanState::default();

    for (i, &b) in style.as_bytes().iter().enumerate() {
        if scan.step(b) && scan.paren_depth == 0 && b == b';' {
            let piece = style[start..i].trim();
            if !piece.is_empty() {
                decls.push(piece);
            }
            start = i + 1;
        }
    }

    let tail = style[start..].trim();
    if !tail.is_empty() {
        decls.push(tail);
    }
    decls
}

fn split_css_declaration(decl: &str) -> Option<(&str, &str)> {
    let mut scan = CssScanState::default();
    for (i, &b) in decl.as_bytes().iter().enumerate() {
        if scan.step(b) && scan.paren_depth == 0 && b == b':' {
            return Some((&decl[..i], decl[i + 1..].trim()));
        }
    }
    None
}

fn split_important_suffix(value: &str) -> (&str, bool) {
    let trimmed = value.trim();
    let suffix_len = "!important".len();
    if trimmed.len() >= suffix_len &&
        trimmed[trimmed.len() - suffix_len..].eq_ignore_ascii_case("!important")
    {
        return (trimmed[..trimmed.len() - suffix_len].trim_end(), true);
    }
    (trimmed, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_nested_var_and_fallback() {
        let lookup = |name: &str| match name {
            "--fg" => Some(String::from("var(--inner, #123456)")),
            "--inner" => Some(String::from("rgb(10, 20, 30)")),
            _ => None,
        };
        assert_eq!(
            resolve_var_references("var(--fg)", 0, &lookup),
            "rgb(10, 20, 30)"
        );
        assert_eq!(
            resolve_var_references("var(--missing, var(--fg, #fff))", 0, &lookup),
            "rgb(10, 20, 30)"
        );
        assert_eq!(
            resolve_var_references("var(--missing, rgba(1, 2, 3, 0.5))", 0, &lookup),
            "rgba(1, 2, 3, 0.5)"
        );
    }

    #[test]
    fn caps_var_recursion_depth() {
        let lookup = |name: &str| match name {
            "--loop" => Some(String::from("var(--loop)")),
            _ => None,
        };
        let resolved = resolve_var_references("var(--loop)", 0, &lookup);
        assert_eq!(resolved, "var(--loop)");
    }

    #[test]
    fn replaces_current_color_with_boundaries_and_quotes() {
        assert_eq!(
            replace_current_color("CurrentColor", "rgb(255, 0, 0)"),
            "rgb(255, 0, 0)"
        );
        assert_eq!(
            replace_current_color("url(#grad) currentcolor", "rgb(0, 0, 255)"),
            "url(#grad) rgb(0, 0, 255)"
        );
        assert_eq!(
            replace_current_color("my-currentColor \"currentColor\"", "rgb(0, 0, 0)"),
            "my-currentColor \"currentColor\""
        );
    }

    #[test]
    fn resolves_inline_style_declarations() {
        let lookup = |name: &str| match name {
            "--icon-color" => Some(String::from("currentColor")),
            _ => None,
        };
        let (resolved, flags) = resolve_style_attribute_inner(
            "--icon-color: currentColor; fill: var(--icon-color); stroke: var(--missing, #fff) !important",
            &lookup,
            None,
            Some("rgb(12, 34, 56)"),
            None,
        );
        assert!(flags.has_fill);
        assert!(flags.has_stroke);
        assert!(!flags.has_color);
        assert_eq!(
            resolved,
            "--icon-color: currentColor; fill: rgb(12, 34, 56); stroke: #fff !important"
        );
    }

    #[test]
    fn strips_propagated_style_properties() {
        let stripped = strip_css_properties_from_style(
            "fill: red; d: path(\"M0 0 L10 10\"); transform: rotate(45deg); transform-origin: center; opacity: 0.5",
            &["d", "transform", "transform-origin", "transform-box"],
        );
        assert_eq!(stripped, "fill: red; opacity: 0.5");
    }

    #[test]
    fn rewrites_deduplicated_url_and_hash_refs() {
        let mut map = FxHashMap::default();
        map.insert(String::from("clip0"), String::from("__rovelo_use_0"));
        assert_eq!(
            rewrite_url_id_refs("url(#clip0)", &map),
            "url(#__rovelo_use_0)"
        );
        assert_eq!(rewrite_url_id_refs("#clip0", &map), "#__rovelo_use_0");
    }

    #[test]
    fn formats_usvg_case_sensitive_enums() {
        assert_eq!(format_color_interpolation(ColorInterpolation::Srgb), "sRGB");
        assert_eq!(
            format_color_interpolation(ColorInterpolation::Linearrgb),
            "linearRGB"
        );
        assert_eq!(
            format_shape_rendering(ShapeRendering::Optimizespeed),
            "optimizeSpeed"
        );
        assert_eq!(
            format_shape_rendering(ShapeRendering::Crispedges),
            "crispEdges"
        );
        assert_eq!(
            format_shape_rendering(ShapeRendering::Geometricprecision),
            "geometricPrecision"
        );
    }

    #[test]
    fn computes_and_inverts_viewbox_ctm_for_non_scaling_stroke() {
        let par_none = parse_preserve_aspect_ratio_value(Some("none"));
        assert!(par_none.0);
        let ctm = viewbox_transform_affine((0.0, 0.0, 24.0, 24.0), 120.0, 48.0, par_none);
        assert!((ctm[0] - 5.0).abs() < 1e-9);
        assert!((ctm[3] - 2.0).abs() < 1e-9);
        let inv = invert_affine(ctm).expect("invertible");
        let prod = mul_affine(ctm, inv);
        assert!((prod[0] - 1.0).abs() < 1e-9);
        assert!((prod[3] - 1.0).abs() < 1e-9);
        assert!(prod[1].abs() < 1e-9 && prod[2].abs() < 1e-9);
        assert!(prod[4].abs() < 1e-9 && prod[5].abs() < 1e-9);

        let mut rect = cubic_rect_path(2.0, 2.0, 20.0, 20.0, 3.0, 3.0);
        rect.transform(Transform2D::new(
            ctm[0], ctm[1], ctm[2], ctm[3], ctm[4], ctm[5],
        ));
        let bbox = rect.bounding_box();
        assert!((bbox.origin.x - 10.0).abs() < 1e-6);
        assert!((bbox.origin.y - 4.0).abs() < 1e-6);
        assert!((bbox.size.width - 100.0).abs() < 1e-6);
        assert!((bbox.size.height - 40.0).abs() < 1e-6);
    }
}

pub(super) const IDENTITY_AFFINE: [f64; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

pub(super) fn mul_affine(a: [f64; 6], b: [f64; 6]) -> [f64; 6] {
    [
        a[0] * b[0] + a[2] * b[1],
        a[1] * b[0] + a[3] * b[1],
        a[0] * b[2] + a[2] * b[3],
        a[1] * b[2] + a[3] * b[3],
        a[0] * b[4] + a[2] * b[5] + a[4],
        a[1] * b[4] + a[3] * b[5] + a[5],
    ]
}

fn invert_affine(m: [f64; 6]) -> Option<[f64; 6]> {
    let [a, b, c, d, e, f] = m;
    let det = a * d - b * c;
    if !det.is_finite() || det.abs() <= 1e-12 {
        return None;
    }
    let inv = [
        d / det,
        -b / det,
        -c / det,
        a / det,
        (c * f - d * e) / det,
        (b * e - a * f) / det,
    ];
    inv.iter().all(|v| v.is_finite()).then_some(inv)
}

fn format_affine_matrix(m: [f64; 6]) -> String {
    format!(
        "matrix({} {} {} {} {} {})",
        format_svg_f64(m[0]),
        format_svg_f64(m[1]),
        format_svg_f64(m[2]),
        format_svg_f64(m[3]),
        format_svg_f64(m[4]),
        format_svg_f64(m[5]),
    )
}

pub(super) fn parse_preserve_aspect_ratio_value(raw: Option<&str>) -> (bool, bool, f64, f64) {
    let Some(raw) = raw else {
        return (false, false, 0.5, 0.5);
    };
    let mut tokens = raw.split_ascii_whitespace().peekable();
    if tokens.peek().copied() == Some("defer") {
        tokens.next();
    }
    let Some(align_token) = tokens.next() else {
        return (false, false, 0.5, 0.5);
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
        _ => return (false, false, 0.5, 0.5),
    };
    let slice = match tokens.next() {
        Some("meet") if !none => false,
        Some("slice") if !none => true,
        Some(_) => return (false, false, 0.5, 0.5),
        None => false,
    };
    if tokens.next().is_some() {
        return (false, false, 0.5, 0.5);
    }
    (none, slice, align_x, align_y)
}

pub(super) fn viewbox_transform_affine(
    vbox: (f64, f64, f64, f64),
    dst_w: f64,
    dst_h: f64,
    par: (bool, bool, f64, f64),
) -> [f64; 6] {
    let (vb_x, vb_y, vb_w, vb_h) = vbox;
    if dst_w <= 0.0 || dst_h <= 0.0 || vb_w <= 0.0 || vb_h <= 0.0 {
        return IDENTITY_AFFINE;
    }
    let (sx, sy, ox, oy) = if par.0 {
        (dst_w / vb_w, dst_h / vb_h, 0.0, 0.0)
    } else {
        let s = if par.1 {
            (dst_w / vb_w).max(dst_h / vb_h)
        } else {
            (dst_w / vb_w).min(dst_h / vb_h)
        };
        (
            s,
            s,
            (dst_w - vb_w * s) * par.2,
            (dst_h - vb_h * s) * par.3,
        )
    };
    [sx, 0.0, 0.0, sy, ox - vb_x * sx, oy - vb_y * sy]
}

fn parse_cloned_svg_length(elem: &Element, name: &LocalName, basis: f64) -> Option<f64> {
    let raw = get_attr_value_ci(elem, name)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(pct_str) = trimmed.strip_suffix('%') {
        let pct = pct_str
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite())?;
        return Some(pct * 0.01 * basis);
    }
    let numeric = trimmed.strip_suffix("px").unwrap_or(trimmed).trim();
    numeric.parse::<f64>().ok().filter(|v| v.is_finite())
}

pub(super) fn parse_elem_transform_affine(elem: &Element) -> [f64; 6] {
    let mut ctm = IDENTITY_AFFINE;
    for t in parse_transform_attribute(elem, &local_name!("transform")) {
        ctm = mul_affine(ctm, t.matrix);
    }
    ctm
}

fn cubic_ellipse_path(cx: f64, cy: f64, rx: f64, ry: f64) -> Path {
    if !cx.is_finite() ||
        !cy.is_finite() ||
        !rx.is_finite() ||
        !ry.is_finite() ||
        rx <= 0.0 ||
        ry <= 0.0
    {
        return Path::new();
    }
    const KAPPA: f64 = 0.5522847498307936;
    let kx = rx * KAPPA;
    let ky = ry * KAPPA;
    let mut path = Path::new();
    path.move_to(cx + rx, cy);
    path.bezier_curve_to(cx + rx, cy + ky, cx + kx, cy + ry, cx, cy + ry);
    path.bezier_curve_to(cx - kx, cy + ry, cx - rx, cy + ky, cx - rx, cy);
    path.bezier_curve_to(cx - rx, cy - ky, cx - kx, cy - ry, cx, cy - ry);
    path.bezier_curve_to(cx + kx, cy - ry, cx + rx, cy - ky, cx + rx, cy);
    path.close_path();
    path
}

fn cubic_rect_path(x: f64, y: f64, w: f64, h: f64, rx: f64, ry: f64) -> Path {
    if !x.is_finite() ||
        !y.is_finite() ||
        !w.is_finite() ||
        !h.is_finite() ||
        w <= 0.0 ||
        h <= 0.0
    {
        return Path::new();
    }
    let rx = if rx.is_finite() && rx > 0.0 {
        rx.min(w * 0.5)
    } else {
        0.0
    };
    let ry = if ry.is_finite() && ry > 0.0 {
        ry.min(h * 0.5)
    } else {
        0.0
    };
    let mut path = Path::new();
    if rx <= 0.0 || ry <= 0.0 {
        path.move_to(x, y);
        path.line_to(x + w, y);
        path.line_to(x + w, y + h);
        path.line_to(x, y + h);
        path.close_path();
        return path;
    }
    const KAPPA: f64 = 0.5522847498307936;
    let kx = rx * KAPPA;
    let ky = ry * KAPPA;
    path.move_to(x + rx, y);
    path.line_to(x + w - rx, y);
    path.bezier_curve_to(x + w - rx + kx, y, x + w, y + ry - ky, x + w, y + ry);
    path.line_to(x + w, y + h - ry);
    path.bezier_curve_to(
        x + w,
        y + h - ry + ky,
        x + w - rx + kx,
        y + h,
        x + w - rx,
        y + h,
    );
    path.line_to(x + rx, y + h);
    path.bezier_curve_to(x + rx - kx, y + h, x, y + h - ry + ky, x, y + h - ry);
    path.line_to(x, y + ry);
    path.bezier_curve_to(x, y + ry - ky, x + rx - kx, y, x + rx, y);
    path.close_path();
    path
}

fn build_cloned_points_path(raw: &str, close: bool) -> Path {
    let mut path = Path::new();
    let mut nums = raw
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|tok| !tok.is_empty())
        .filter_map(|tok| tok.parse::<f64>().ok().filter(|v| v.is_finite()));
    let mut first = true;
    while let (Some(x), Some(y)) = (nums.next(), nums.next()) {
        if first {
            path.move_to(x, y);
            first = false;
        } else {
            path.line_to(x, y);
        }
    }
    if close && !first {
        path.close_path();
    }
    path
}

fn cloned_shape_to_canvas_path(elem: &Element, vw: f64, vh: f64) -> Option<Path> {
    let name = elem.local_name();
    if name == &local_name!("path") {
        let d = get_attr_value_ci(elem, &local_name!("d"))?;
        let trimmed = d.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
            return None;
        }
        return Some(Path::from_svg(trimmed));
    }
    if name == &local_name!("line") {
        let x1 = parse_cloned_svg_length(elem, &local_name!("x1"), vw).unwrap_or(0.0);
        let y1 = parse_cloned_svg_length(elem, &local_name!("y1"), vh).unwrap_or(0.0);
        let x2 = parse_cloned_svg_length(elem, &local_name!("x2"), vw).unwrap_or(0.0);
        let y2 = parse_cloned_svg_length(elem, &local_name!("y2"), vh).unwrap_or(0.0);
        let mut path = Path::new();
        path.move_to(x1, y1);
        path.line_to(x2, y2);
        return Some(path);
    }
    if name == &local_name!("polyline") {
        let pts = get_attr_value_ci(elem, &local_name!("points"))?;
        return Some(build_cloned_points_path(&pts, false));
    }
    if name == &local_name!("polygon") {
        let pts = get_attr_value_ci(elem, &local_name!("points"))?;
        return Some(build_cloned_points_path(&pts, true));
    }
    if name == &local_name!("circle") {
        let diag = ((vw * vw + vh * vh) * 0.5).sqrt();
        let cx = parse_cloned_svg_length(elem, &local_name!("cx"), vw).unwrap_or(0.0);
        let cy = parse_cloned_svg_length(elem, &local_name!("cy"), vh).unwrap_or(0.0);
        let r = parse_cloned_svg_length(elem, &local_name!("r"), diag).unwrap_or(0.0);
        return Some(cubic_ellipse_path(cx, cy, r, r));
    }
    if name == &local_name!("ellipse") {
        let cx = parse_cloned_svg_length(elem, &local_name!("cx"), vw).unwrap_or(0.0);
        let cy = parse_cloned_svg_length(elem, &local_name!("cy"), vh).unwrap_or(0.0);
        let rx_opt = parse_cloned_svg_length(elem, &local_name!("rx"), vw).filter(|&v| v >= 0.0);
        let ry_opt = parse_cloned_svg_length(elem, &local_name!("ry"), vh).filter(|&v| v >= 0.0);
        let (rx, ry) = match (rx_opt, ry_opt) {
            (Some(rx), Some(ry)) => (rx, ry),
            (Some(rx), None) => (rx, rx),
            (None, Some(ry)) => (ry, ry),
            (None, None) => (0.0, 0.0),
        };
        return Some(cubic_ellipse_path(cx, cy, rx, ry));
    }
    if name == &local_name!("rect") {
        let x = parse_cloned_svg_length(elem, &local_name!("x"), vw).unwrap_or(0.0);
        let y = parse_cloned_svg_length(elem, &local_name!("y"), vh).unwrap_or(0.0);
        let w = parse_cloned_svg_length(elem, &local_name!("width"), vw).unwrap_or(0.0);
        let h = parse_cloned_svg_length(elem, &local_name!("height"), vh).unwrap_or(0.0);
        let rx_opt = parse_cloned_svg_length(elem, &local_name!("rx"), vw).filter(|&v| v >= 0.0);
        let ry_opt = parse_cloned_svg_length(elem, &local_name!("ry"), vh).filter(|&v| v >= 0.0);
        let (rx, ry) = match (rx_opt, ry_opt) {
            (Some(rx), Some(ry)) => (rx, ry),
            (Some(rx), None) => (rx, rx),
            (None, Some(ry)) => (ry, ry),
            (None, None) => (0.0, 0.0),
        };
        return Some(cubic_rect_path(x, y, w, h, rx, ry));
    }
    None
}

fn is_svg_geometry_tag(name: &LocalName) -> bool {
    name == &local_name!("path") ||
        name == &local_name!("rect") ||
        name == &local_name!("circle") ||
        name == &local_name!("ellipse") ||
        name == &local_name!("line") ||
        name == &local_name!("polyline") ||
        name == &local_name!("polygon")
}

fn is_svg_template_container(name: &LocalName) -> bool {
    name == &local_name!("defs") ||
        name == &local_name!("clipPath") ||
        name == &local_name!("mask") ||
        name == &local_name!("pattern") ||
        name == &local_name!("marker") ||
        name == &local_name!("symbol") ||
        name == &local_name!("linearGradient") ||
        name == &local_name!("radialGradient") ||
        name == &local_name!("filter")
}

fn is_geometry_only_attr(name: &LocalName) -> bool {
    name == &local_name!("x") ||
        name == &local_name!("y") ||
        name == &local_name!("width") ||
        name == &local_name!("height") ||
        name == &local_name!("rx") ||
        name == &local_name!("ry") ||
        name == &local_name!("cx") ||
        name == &local_name!("cy") ||
        name == &local_name!("r") ||
        name == &local_name!("x1") ||
        name == &local_name!("y1") ||
        name == &local_name!("x2") ||
        name == &local_name!("y2") ||
        name == &local_name!("points") ||
        name == &local_name!("transform") ||
        name == &local_name!("vector-effect") ||
        name == &local_name!("d")
}

fn is_effect_wrapper_attr(name: &LocalName) -> bool {
    name == &local_name!("clip-path") ||
        name == &local_name!("mask") ||
        name == &local_name!("filter")
}

fn copy_attrs_filtered(
    cx: &mut JSContext,
    src: &Element,
    dst: &Element,
    mut keep: impl FnMut(&LocalName) -> bool,
) {
    let copied: Vec<(QualName, AttrValue)> = src
        .attrs()
        .borrow()
        .iter()
        .filter(|attr| keep(attr.local_name()))
        .map(|attr| {
            (
                QualName::new(None, attr.namespace().clone(), attr.local_name().clone()),
                attr.value().clone(),
            )
        })
        .collect();
    for (qname, val) in copied {
        if qname.ns == ns!() {
            dst.set_attribute(cx, &qname.local, val);
        } else {
            dst.set_attribute_with_namespace(
                cx,
                qname.local.clone(),
                val,
                qname.local,
                qname.ns,
                None,
            );
        }
    }
}

fn compute_root_svg_stroke_ctm(
    root_elem: &Element,
    root_style: Option<&ComputedValues>,
) -> ([f64; 6], f64, f64) {
    let w_attr = parse_cloned_svg_length(root_elem, &local_name!("width"), 100.0)
        .filter(|&v| v.is_finite() && v > 0.0);
    let h_attr = parse_cloned_svg_length(root_elem, &local_name!("height"), 100.0)
        .filter(|&v| v.is_finite() && v > 0.0);
    let vbox = get_attr_value_ci(root_elem, &local_name!("viewBox")).and_then(|s| parse_view_box(&s));
    let par_raw = get_attr_value_ci(root_elem, &local_name!("preserveAspectRatio"));
    let par = parse_preserve_aspect_ratio_value(par_raw.as_deref());

    let (tree_w, tree_h) = if let Some((_, _, vb_w, vb_h)) = vbox {
        match (w_attr, h_attr) {
            (Some(w), Some(h)) => (w, h),
            (Some(w), None) => (w, vb_h * w / vb_w),
            (None, Some(h)) => (vb_w * h / vb_h, h),
            (None, None) => (vb_w, vb_h),
        }
    } else {
        (w_attr.unwrap_or(100.0), h_attr.unwrap_or(100.0))
    };

    let usvg_ctm = match vbox {
        Some(vb) => viewbox_transform_affine(vb, tree_w, tree_h, par),
        None => IDENTITY_AFFINE,
    };

    let mut render_scale = IDENTITY_AFFINE;
    if let Some(style) = root_style {
        let zoom = style.effective_zoom.value();
        let zoom_f64 = if zoom > 0.0 { zoom as f64 } else { 1.0 };
        let pos = style.get_position();
        let css_w = match pos.width {
            Size::LengthPercentage(ref lp) => lp
                .0
                .to_length()
                .map(|l| l.px() as f64 / zoom_f64)
                .filter(|&v| v.is_finite() && v > 0.0),
            _ => None,
        };
        let css_h = match pos.height {
            Size::LengthPercentage(ref lp) => lp
                .0
                .to_length()
                .map(|l| l.px() as f64 / zoom_f64)
                .filter(|&v| v.is_finite() && v > 0.0),
            _ => None,
        };
        if let (Some(cw), Some(ch)) = (css_w, css_h) &&
            tree_w > 0.0 &&
            tree_h > 0.0 &&
            ((cw - tree_w).abs() > 1e-4 || (ch - tree_h).abs() > 1e-4)
        {
            let (rx, ry) = if par.0 || vbox.is_none() {
                (cw / tree_w, ch / tree_h)
            } else {
                let s = if par.1 {
                    (cw / tree_w).max(ch / tree_h)
                } else {
                    (cw / tree_w).min(ch / tree_h)
                };
                (s, s)
            };
            render_scale = [rx, 0.0, 0.0, ry, 0.0, 0.0];
        }
    }

    let (vw, vh) = vbox.map_or((tree_w, tree_h), |(_, _, w, h)| (w, h));
    (mul_affine(render_scale, usvg_ctm), vw, vh)
}

fn apply_non_scaling_strokes(
    cx: &mut JSContext,
    document: &Document,
    root_node: &Node,
    root_style: Option<&ComputedValues>,
) {
    let Some(root_elem) = root_node.downcast::<Element>() else {
        return;
    };
    let (root_ctm, vw, vh) = compute_root_svg_stroke_ctm(root_elem, root_style);
    let children: Vec<DomRoot<Node>> = root_node.children().collect();
    for child in children {
        apply_non_scaling_strokes_recursive(cx, document, &child, root_ctm, vw, vh);
    }
}

fn apply_non_scaling_strokes_recursive(
    cx: &mut JSContext,
    document: &Document,
    node: &Node,
    parent_ctm: [f64; 6],
    vw: f64,
    vh: f64,
) {
    let Some(elem) = node.downcast::<Element>() else {
        return;
    };
    let name = elem.local_name();
    if is_svg_template_container(name) {
        return;
    }

    let local_ts = parse_elem_transform_affine(elem);
    let self_ctm = mul_affine(parent_ctm, local_ts);

    if name == &local_name!("svg") {
        let nx = parse_cloned_svg_length(elem, &local_name!("x"), vw).unwrap_or(0.0);
        let ny = parse_cloned_svg_length(elem, &local_name!("y"), vh).unwrap_or(0.0);
        let nw = parse_cloned_svg_length(elem, &local_name!("width"), vw).unwrap_or(vw);
        let nh = parse_cloned_svg_length(elem, &local_name!("height"), vh).unwrap_or(vh);
        let vbox = get_attr_value_ci(elem, &local_name!("viewBox")).and_then(|s| parse_view_box(&s));
        let par_raw = get_attr_value_ci(elem, &local_name!("preserveAspectRatio"));
        let par = parse_preserve_aspect_ratio_value(par_raw.as_deref());
        let nested_ts = mul_affine(
            [1.0, 0.0, 0.0, 1.0, nx, ny],
            vbox.map_or(IDENTITY_AFFINE, |vb| viewbox_transform_affine(vb, nw, nh, par)),
        );
        let child_ctm = mul_affine(self_ctm, nested_ts);
        let (child_vw, child_vh) = vbox.map_or((nw, nh), |(_, _, w, h)| (w, h));
        let children: Vec<DomRoot<Node>> = node.children().collect();
        for child in children {
            apply_non_scaling_strokes_recursive(cx, document, &child, child_ctm, child_vw, child_vh);
        }
        return;
    }

    if is_svg_geometry_tag(name) {
        let is_non_scaling = elem
            .get_attribute_string_value_with_namespace(&ns!(), &local_name!("vector-effect"))
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("non-scaling-stroke"));
        if !is_non_scaling {
            return;
        }
        let Some(inv_parent) = invert_affine(parent_ctm) else {
            return;
        };
        let Some(mut path) = cloned_shape_to_canvas_path(elem, vw, vh) else {
            return;
        };
        if path.0.elements().is_empty() {
            return;
        }
        path.transform(Transform2D::new(
            self_ctm[0],
            self_ctm[1],
            self_ctm[2],
            self_ctm[3],
            self_ctm[4],
            self_ctm[5],
        ));
        let transformed_d = path.0.to_svg();
        if transformed_d.is_empty() {
            return;
        }
        let inv_transform_str = format_affine_matrix(inv_parent);
        let has_effects = elem.has_attribute(&local_name!("clip-path")) ||
            elem.has_attribute(&local_name!("mask")) ||
            elem.has_attribute(&local_name!("filter"));
        let has_url_fill = elem.has_attribute(&local_name!("fill")) &&
            elem.get_string_attribute(&local_name!("fill"))
                .str()
                .trim()
                .get(..4)
                .is_some_and(|p| p.eq_ignore_ascii_case("url("));

        if !has_effects && !has_url_fill {
            if name == &local_name!("path") {
                elem.set_attribute(cx, &local_name!("d"), AttrValue::String(transformed_d));
                elem.set_attribute(
                    cx,
                    &local_name!("transform"),
                    AttrValue::String(inv_transform_str),
                );
                elem.set_attribute(
                    cx,
                    &local_name!("vector-effect"),
                    AttrValue::String(String::from("none")),
                );
                return;
            }
            let Some(parent_node) = node.GetParentNode() else {
                return;
            };
            let new_path = Element::create(
                cx,
                QualName::new(None, ns!(svg), local_name!("path")),
                None,
                document,
                ElementCreator::ScriptCreated,
                CustomElementCreationMode::Asynchronous,
                None,
            );
            copy_attrs_filtered(cx, elem, &new_path, |local| !is_geometry_only_attr(local));
            new_path.set_attribute(cx, &local_name!("d"), AttrValue::String(transformed_d));
            new_path.set_attribute(
                cx,
                &local_name!("transform"),
                AttrValue::String(inv_transform_str),
            );
            new_path.set_attribute(
                cx,
                &local_name!("vector-effect"),
                AttrValue::String(String::from("none")),
            );
            let _ = parent_node.ReplaceChild(cx, new_path.upcast(), node);
            return;
        }

        let Some(parent_node) = node.GetParentNode() else {
            return;
        };
        let wrapper_g = Element::create(
            cx,
            QualName::new(None, ns!(svg), local_name!("g")),
            None,
            document,
            ElementCreator::ScriptCreated,
            CustomElementCreationMode::Asynchronous,
            None,
        );
        copy_attrs_filtered(cx, elem, &wrapper_g, is_effect_wrapper_attr);

        let stroke_path = Element::create(
            cx,
            QualName::new(None, ns!(svg), local_name!("path")),
            None,
            document,
            ElementCreator::ScriptCreated,
            CustomElementCreationMode::Asynchronous,
            None,
        );
        copy_attrs_filtered(cx, elem, &stroke_path, |local| {
            !is_geometry_only_attr(local) && !is_effect_wrapper_attr(local)
        });
        stroke_path.set_attribute(cx, &local_name!("d"), AttrValue::String(transformed_d));
        stroke_path.set_attribute(
            cx,
            &local_name!("transform"),
            AttrValue::String(inv_transform_str),
        );
        stroke_path.set_attribute(
            cx,
            &local_name!("vector-effect"),
            AttrValue::String(String::from("none")),
        );

        if has_url_fill {
            stroke_path.set_attribute(
                cx,
                &local_name!("fill"),
                AttrValue::String(String::from("none")),
            );
            let fill_clone = Node::clone(cx, node, None, CloneChildrenFlag::DoNotCloneChildren, None);
            if let Some(fill_el) = fill_clone.downcast::<Element>() {
                fill_el.remove_attribute(cx, &ns!(), &local_name!("clip-path"));
                fill_el.remove_attribute(cx, &ns!(), &local_name!("mask"));
                fill_el.remove_attribute(cx, &ns!(), &local_name!("filter"));
                fill_el.set_attribute(
                    cx,
                    &local_name!("stroke"),
                    AttrValue::String(String::from("none")),
                );
                fill_el.set_attribute(
                    cx,
                    &local_name!("vector-effect"),
                    AttrValue::String(String::from("none")),
                );
            }
            let stroke_first = elem.has_attribute(&local_name!("paint-order")) &&
                elem.get_string_attribute(&local_name!("paint-order"))
                    .str()
                    .split_ascii_whitespace()
                    .next()
                    .is_some_and(|tok| tok.eq_ignore_ascii_case("stroke"));
            if stroke_first {
                let _ = wrapper_g.upcast::<Node>().AppendChild(cx, stroke_path.upcast());
                let _ = wrapper_g.upcast::<Node>().AppendChild(cx, &fill_clone);
            } else {
                let _ = wrapper_g.upcast::<Node>().AppendChild(cx, &fill_clone);
                let _ = wrapper_g.upcast::<Node>().AppendChild(cx, stroke_path.upcast());
            }
        } else {
            let _ = wrapper_g.upcast::<Node>().AppendChild(cx, stroke_path.upcast());
        }
        let _ = parent_node.ReplaceChild(cx, wrapper_g.upcast(), node);
        return;
    }

    let children: Vec<DomRoot<Node>> = node.children().collect();
    for child in children {
        apply_non_scaling_strokes_recursive(cx, document, &child, self_ctm, vw, vh);
    }
}
