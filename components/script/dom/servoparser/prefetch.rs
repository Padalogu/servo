/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, RefCell};
use std::ops::Deref;

use html5ever::buffer_queue::BufferQueue;
use html5ever::tokenizer::states::RawKind;
use html5ever::tokenizer::{
    Tag, TagKind, Token, TokenSink, TokenSinkResult, Tokenizer as HtmlTokenizer,
};
use html5ever::{Attribute, LocalName, local_name};
use js::jsapi::JSTracer;
use markup5ever::TokenizerResult;
use net_traits::blob_url_store::UrlWithBlobClaim;
use net_traits::request::{
    CorsSettings, CredentialsMode, Destination, FetchPriority, ParserMetadata, Referrer,
    RequestClient, RequestMode, RequestPriority,
};
use net_traits::{CoreResourceMsg, FetchChannels, ReferrerPolicy, ResourceThreads};
use rustc_hash::FxHashSet;
use servo_base::generic_channel::GenericSend;
use servo_base::id::{PipelineId, WebViewId};
use servo_url::ServoUrl;
use style::str::HTML_SPACE_CHARACTERS;

use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::trace::{CustomTraceable, JSTraceable};
use crate::dom::document::Document;
use crate::dom::html::document_metadata::processingoptions::LinkProcessingOptions;
use crate::dom::html::htmlscriptelement::{SCRIPT_JS_MIMES, script_fetch_request};
use crate::dom::processingoptions::determine_cors_settings_for_token;
use crate::dom::srcset::parse_a_srcset_attribute;
use crate::fetch::fetch::create_a_potential_cors_request;
use crate::scripting::fetching_options::ScriptFetchOptions;

/// Number of initial non-lazy `<img>` elements treated as early hero/LCP candidates
/// when `fetchpriority` is not explicitly set.
const EARLY_HERO_IMAGE_BUDGET: usize = 2;

/// Image MIME types supported by Servo's image decoder (kept in sync with `dom/srcset.rs`).
const SUPPORTED_PICTURE_SOURCE_TYPES: &[&str] = &[
    "image/bmp",
    "image/gif",
    "image/jpeg",
    "image/jpg",
    "image/pjpeg",
    "image/png",
    "image/apng",
    "image/x-png",
    "image/svg+xml",
    "image/vnd.microsoft.icon",
    "image/x-icon",
    "image/webp",
];

#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct Tokenizer {
    #[ignore_malloc_size_of = "Defined in html5ever"]
    inner: TraceableTokenizer,
}

struct TraceableTokenizer(HtmlTokenizer<PrefetchSink>);

impl Deref for TraceableTokenizer {
    type Target = HtmlTokenizer<PrefetchSink>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[expect(unsafe_code)]
unsafe impl JSTraceable for TraceableTokenizer {
    unsafe fn trace(&self, trc: *mut JSTracer) {
        unsafe { CustomTraceable::trace(&self.0, trc) }
    }
}

#[expect(unsafe_code)]
unsafe impl CustomTraceable for PrefetchSink {
    unsafe fn trace(&self, trc: *mut JSTracer) {
        unsafe { <Self as JSTraceable>::trace(self, trc) }
    }
}

impl Tokenizer {
    pub(crate) fn new(document: &Document) -> Self {
        let global = document.global();
        let viewport = document.window().viewport_details();
        let dpr = (viewport.hidpi_scale_factor.get() as f64).max(1.0);
        let viewport_width = if viewport.size.width > 0.0 {
            viewport.size.width as f64
        } else {
            1280.0
        };
        let sink = PrefetchSink {
            pipeline_id: global.pipeline_id(),
            webview_id: document.webview_id(),
            base_url: RefCell::new(None),
            document_url: document.url(),
            referrer: global.get_referrer(),
            referrer_policy: document.get_referrer_policy(),
            resource_threads: document.loader().resource_threads().clone(),
            // Initially we set prefetching to false, and only set it
            // true after the first script tag, since that is what will
            // block the main parser.
            prefetching: Cell::new(false),
            request_client: global.request_client(None),
            dpr,
            viewport_width,
            in_picture: Cell::new(false),
            picture_source_url: RefCell::new(None),
            eager_images_seen: Cell::new(0),
            seen_urls: RefCell::new(FxHashSet::default()),
            warmed_origins: RefCell::new(FxHashSet::default()),
        };
        let options = Default::default();
        let inner = TraceableTokenizer(HtmlTokenizer::new(sink, options));
        Tokenizer { inner }
    }

    pub(crate) fn feed(&self, input: &BufferQueue) {
        while let TokenizerResult::Script(PrefetchHandle) = self.inner.feed(input) {}
    }
}

#[derive(JSTraceable)]
struct PrefetchSink {
    #[no_trace]
    pipeline_id: PipelineId,
    #[no_trace]
    webview_id: WebViewId,
    #[no_trace]
    document_url: ServoUrl,
    #[no_trace]
    base_url: RefCell<Option<ServoUrl>>,
    #[no_trace]
    referrer: Referrer,
    #[no_trace]
    referrer_policy: ReferrerPolicy,
    #[no_trace]
    resource_threads: ResourceThreads,
    prefetching: Cell<bool>,
    #[no_trace]
    request_client: RequestClient,
    dpr: f64,
    viewport_width: f64,
    in_picture: Cell<bool>,
    #[no_trace]
    picture_source_url: RefCell<Option<ServoUrl>>,
    eager_images_seen: Cell<usize>,
    /// Tracks URLs already encountered in the token stream (including pre-script `<link rel="preload">`
    /// and `<link rel="stylesheet">` already queued by the main parser) to prevent duplicate fetches.
    #[no_trace]
    seen_urls: RefCell<FxHashSet<ServoUrl>>,
    /// Deduplicates `(origin_ascii, preconnect)` warmup messages per document.
    warmed_origins: RefCell<FxHashSet<(String, bool)>>,
}

/// The prefetch tokenizer produces trivial results
#[derive(Clone, Copy, JSTraceable)]
struct PrefetchHandle;

impl TokenSink for PrefetchSink {
    type Handle = PrefetchHandle;
    fn process_token(&self, token: Token, _line_number: u64) -> TokenSinkResult<PrefetchHandle> {
        let tag = match token {
            Token::TagToken(ref tag) => tag,
            _ => return TokenSinkResult::Continue,
        };
        match (tag.kind, &tag.name) {
            (TagKind::StartTag, &local_name!("picture")) => {
                self.in_picture.set(true);
                *self.picture_source_url.borrow_mut() = None;
                TokenSinkResult::Continue
            },
            (TagKind::EndTag, &local_name!("picture")) => {
                self.in_picture.set(false);
                *self.picture_source_url.borrow_mut() = None;
                TokenSinkResult::Continue
            },
            (TagKind::StartTag, &local_name!("source")) if self.in_picture.get() => {
                if self.picture_source_url.borrow().is_none() {
                    if let Some(url) = self.select_picture_source(tag) {
                        *self.picture_source_url.borrow_mut() = Some(url);
                    }
                }
                TokenSinkResult::Continue
            },
            (TagKind::StartTag, &local_name!("script")) => {
                if let Some((is_module, url)) = self.script_prefetch_target(tag) {
                    let is_new = self.seen_urls.borrow_mut().insert(url.clone());
                    if self.prefetching.get() && is_new {
                        debug!("Prefetch script {}", url);
                        let cors_setting = self.get_cors_settings(tag, local_name!("crossorigin"));
                        let integrity_metadata = self
                            .get_attr(tag, local_name!("integrity"))
                            .map(|attr| String::from(&attr.value))
                            .unwrap_or_default();
                        let cryptographic_nonce = self
                            .get_attr(tag, local_name!("nonce"))
                            .map(|attr| String::from(&attr.value))
                            .unwrap_or_default();
                        let fetch_priority = self.get_fetch_priority(tag);
                        let is_deferred_or_async = is_module ||
                            self.get_attr(tag, local_name!("defer")).is_some() ||
                            self.get_attr(tag, local_name!("async")).is_some();
                        let base_priority = if is_deferred_or_async {
                            RequestPriority::Low
                        } else {
                            RequestPriority::Normal
                        };
                        let request_priority = match fetch_priority {
                            FetchPriority::High => RequestPriority::High,
                            FetchPriority::Low => RequestPriority::Low,
                            FetchPriority::Auto => base_priority,
                        };
                        let credentials_mode = match cors_setting {
                            Some(CorsSettings::UseCredentials) => CredentialsMode::Include,
                            _ => CredentialsMode::CredentialsSameOrigin,
                        };
                        let mut request = script_fetch_request(
                            self.webview_id,
                            UrlWithBlobClaim::from_url_without_having_claimed_blob(url),
                            cors_setting,
                            ScriptFetchOptions {
                                referrer_policy: self.get_referrer_policy(
                                    tag,
                                    local_name!("referrerpolicy"),
                                ),
                                integrity_metadata,
                                cryptographic_nonce,
                                credentials_mode,
                                parser_metadata: ParserMetadata::ParserInserted,
                                render_blocking: false,
                            },
                            self.referrer.clone(),
                        )
                        .client(self.request_client.clone())
                        .pipeline_id(Some(self.pipeline_id))
                        .fetch_priority(fetch_priority)
                        .priority(request_priority);
                        if is_module {
                            request = request
                                .mode(RequestMode::CorsMode)
                                .credentials_mode(credentials_mode);
                        }
                        let _ = self
                            .resource_threads
                            .send(CoreResourceMsg::Fetch(request, FetchChannels::Prefetch));
                    }
                }
                TokenSinkResult::RawData(RawKind::ScriptData)
            },
            (TagKind::StartTag, &local_name!("img")) => {
                let picture_url = if self.in_picture.get() {
                    self.picture_source_url.borrow_mut().take()
                } else {
                    None
                };
                let is_lazy = self
                    .get_attr(tag, local_name!("loading"))
                    .is_some_and(|attr| attr.value.eq_ignore_ascii_case("lazy"));
                if !is_lazy {
                    let resolved_url = picture_url.or_else(|| self.resolve_img_url(tag));
                    if let Some(url) = resolved_url {
                        let image_rank = self.eager_images_seen.get();
                        self.eager_images_seen.set(image_rank.saturating_add(1));
                        let is_new = self.seen_urls.borrow_mut().insert(url.clone());
                        if self.prefetching.get() && is_new {
                            debug!("Prefetch {} {}", tag.name, url);
                            let fetch_priority = self.get_fetch_priority(tag);
                            let request_priority = match fetch_priority {
                                FetchPriority::High => RequestPriority::High,
                                FetchPriority::Low => RequestPriority::Idle,
                                FetchPriority::Auto => {
                                    if image_rank < EARLY_HERO_IMAGE_BUDGET {
                                        RequestPriority::High
                                    } else {
                                        RequestPriority::Low
                                    }
                                },
                            };
                            let request = create_a_potential_cors_request(
                                Some(self.webview_id),
                                url,
                                Destination::Image,
                                self.get_cors_settings(tag, local_name!("crossorigin")),
                                None,
                                self.referrer.clone(),
                            )
                            .client(self.request_client.clone())
                            .pipeline_id(Some(self.pipeline_id))
                            .referrer_policy(
                                self.get_referrer_policy(tag, local_name!("referrerpolicy")),
                            )
                            .fetch_priority(fetch_priority)
                            .priority(request_priority);

                            let _ = self
                                .resource_threads
                                .send(CoreResourceMsg::Fetch(request, FetchChannels::Prefetch));
                        }
                    }
                }
                TokenSinkResult::Continue
            },
            (TagKind::StartTag, &local_name!("link")) => {
                if let Some(rel) = self.get_attr(tag, local_name!("rel")) {
                    let mut is_dns_prefetch = false;
                    let mut is_preconnect = false;
                    let mut is_stylesheet = false;
                    let mut is_preload = false;
                    for token in rel.value.split_ascii_whitespace() {
                        if token.eq_ignore_ascii_case("dns-prefetch") {
                            is_dns_prefetch = true;
                        } else if token.eq_ignore_ascii_case("preconnect") {
                            is_preconnect = true;
                        } else if token.eq_ignore_ascii_case("stylesheet") {
                            is_stylesheet = true;
                        } else if token.eq_ignore_ascii_case("preload") {
                            is_preload = true;
                        }
                    }

                    if (is_dns_prefetch || is_preconnect) &&
                        let Some(url) = self.get_url(tag, local_name!("href"))
                    {
                        let origin_key =
                            (url.origin().ascii_serialization().into_owned(), is_preconnect);
                        if self.warmed_origins.borrow_mut().insert(origin_key) {
                            let _ = self.resource_threads.send(CoreResourceMsg::WarmupOrigin {
                                webview_id: Some(self.webview_id),
                                url,
                                preconnect: is_preconnect,
                            });
                        }
                    }

                    let preload_destination = if is_stylesheet {
                        Some(Destination::Style)
                    } else if is_preload {
                        self.get_attr(tag, local_name!("as")).and_then(|attr| {
                            let dest =
                                LinkProcessingOptions::translate_a_preload_destination(&attr.value)?;
                            matches!(
                                dest,
                                Destination::Script |
                                    Destination::Style |
                                    Destination::Font |
                                    Destination::Image
                            )
                            .then_some(dest)
                        })
                    } else {
                        None
                    };

                    if let Some(destination) = preload_destination {
                        let resolved_url = if destination == Destination::Image &&
                            let Some(imagesrcset) = self.get_attr(tag, local_name!("imagesrcset"))
                        {
                            let fallback_href = self
                                .get_attr(tag, local_name!("href"))
                                .map(|attr| &*attr.value);
                            self.select_srcset_url(&imagesrcset.value, fallback_href)
                        } else {
                            self.get_url(tag, local_name!("href"))
                        };

                        if let Some(url) = resolved_url {
                            // Always record in `seen_urls` even before `prefetching == true` so
                            // assets already requested by `<head>` `<link rel="preload|stylesheet">`
                            // are never double-fetched when `<img>`/`<script>` appears after `</script>`.
                            let is_new = self.seen_urls.borrow_mut().insert(url.clone());
                            if self.prefetching.get() && is_new {
                                debug!("Prefetch {} ({:?}) {}", tag.name, destination, url);
                                let cors_setting =
                                    self.get_cors_settings(tag, local_name!("crossorigin"));
                                let referrer_policy =
                                    self.get_referrer_policy(tag, local_name!("referrerpolicy"));
                                let integrity_metadata = self
                                    .get_attr(tag, local_name!("integrity"))
                                    .map(|attr| String::from(&attr.value))
                                    .unwrap_or_default();
                                let fetch_priority = self.get_fetch_priority(tag);
                                let request_priority = match (destination, fetch_priority) {
                                    (Destination::Style | Destination::Font, FetchPriority::Low) => {
                                        RequestPriority::Normal
                                    },
                                    (Destination::Style | Destination::Font, _) => {
                                        RequestPriority::Critical
                                    },
                                    (_, FetchPriority::Low) => RequestPriority::Low,
                                    (_, _) => RequestPriority::High,
                                };

                                // https://html.spec.whatwg.org/multipage/#default-fetch-and-process-the-linked-resource
                                let request = create_a_potential_cors_request(
                                    Some(self.webview_id),
                                    url,
                                    destination,
                                    cors_setting,
                                    None,
                                    self.referrer.clone(),
                                )
                                .client(self.request_client.clone())
                                .pipeline_id(Some(self.pipeline_id))
                                .referrer_policy(referrer_policy)
                                .integrity_metadata(integrity_metadata)
                                .fetch_priority(fetch_priority)
                                .priority(request_priority);

                                let _ = self
                                    .resource_threads
                                    .send(CoreResourceMsg::Fetch(request, FetchChannels::Prefetch));
                            }
                        }
                    }
                }
                TokenSinkResult::Continue
            },
            (TagKind::EndTag, &local_name!("script")) => {
                // After the first script tag, the main parser is blocked, so it's worth prefetching.
                self.prefetching.set(true);
                TokenSinkResult::Script(PrefetchHandle)
            },
            (TagKind::StartTag, &local_name!("base")) => {
                if let Some(url) = self.get_url(tag, local_name!("href")) &&
                    self.base_url.borrow().is_none()
                {
                    debug!("Setting base {}", url);
                    *self.base_url.borrow_mut() = Some(url);
                }
                TokenSinkResult::Continue
            },
            _ => TokenSinkResult::Continue,
        }
    }
}

impl PrefetchSink {
    fn get_attr<'a>(&'a self, tag: &'a Tag, name: LocalName) -> Option<&'a Attribute> {
        tag.attrs.iter().find(|attr| attr.name.local == name)
    }

    fn resolve_url(&self, raw: &str) -> Option<ServoUrl> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let base_url = self.base_url.borrow();
        let base = base_url.as_ref().unwrap_or(&self.document_url);
        ServoUrl::parse_with_base(Some(base), trimmed).ok()
    }

    fn get_url(&self, tag: &Tag, name: LocalName) -> Option<ServoUrl> {
        let attr = self.get_attr(tag, name)?;
        self.resolve_url(&attr.value)
    }

    fn get_referrer_policy(&self, tag: &Tag, name: LocalName) -> ReferrerPolicy {
        self.get_attr(tag, name)
            .map(|attr| ReferrerPolicy::from(&*attr.value))
            .unwrap_or(self.referrer_policy)
    }

    fn get_cors_settings(&self, tag: &Tag, name: LocalName) -> Option<CorsSettings> {
        let attr = self.get_attr(tag, name)?;
        determine_cors_settings_for_token(&attr.value)
    }

    fn get_fetch_priority(&self, tag: &Tag) -> FetchPriority {
        self.get_attr(tag, local_name!("fetchpriority"))
            .map(|attr| FetchPriority::from_enumerated_attribute(&attr.value))
            .unwrap_or(FetchPriority::Auto)
    }

    /// Returns `Some((is_module, url))` if `<script>` is eligible for speculative prefetch,
    /// skipping `nomodule` classic scripts, `type="importmap"`, and non-JS script types.
    fn script_prefetch_target(&self, tag: &Tag) -> Option<(bool, ServoUrl)> {
        let is_module = match self.get_attr(tag, local_name!("type")) {
            None => false,
            Some(attr) => {
                let ty = attr.value.trim_matches(HTML_SPACE_CHARACTERS);
                if ty.is_empty() {
                    false
                } else if ty.eq_ignore_ascii_case("module") {
                    true
                } else if ty.eq_ignore_ascii_case("importmap") {
                    return None;
                } else if SCRIPT_JS_MIMES
                    .iter()
                    .any(|mime| ty.eq_ignore_ascii_case(mime))
                {
                    false
                } else {
                    return None;
                }
            },
        };
        if !is_module && self.get_attr(tag, local_name!("nomodule")).is_some() {
            return None;
        }
        let url = self.get_url(tag, local_name!("src"))?;
        Some((is_module, url))
    }

    fn resolve_img_url(&self, tag: &Tag) -> Option<ServoUrl> {
        let fallback_src = self
            .get_attr(tag, local_name!("src"))
            .map(|attr| &*attr.value);
        if let Some(srcset) = self.get_attr(tag, local_name!("srcset")) {
            if let Some(url) = self.select_srcset_url(&srcset.value, fallback_src) {
                return Some(url);
            }
        }
        fallback_src.and_then(|src| self.resolve_url(src))
    }

    fn select_picture_source(&self, tag: &Tag) -> Option<ServoUrl> {
        if let Some(type_attr) = self.get_attr(tag, local_name!("type")) {
            let mime = type_attr.value.trim();
            if !mime.is_empty() &&
                !SUPPORTED_PICTURE_SOURCE_TYPES
                    .iter()
                    .any(|supported| mime.eq_ignore_ascii_case(supported))
            {
                return None;
            }
        }
        if let Some(media_attr) = self.get_attr(tag, local_name!("media")) {
            if !self.fast_media_matches(&media_attr.value) {
                return None;
            }
        }
        let srcset = self.get_attr(tag, local_name!("srcset"))?;
        self.select_srcset_url(&srcset.value, None)
    }

    /// Fast, allocation-light media query check for `<picture><source media="...">`.
    /// Accepts empty/`all`/`screen` and simple `(min-width: Npx)` / `(max-width: Npx)` queries;
    /// conservatively returns `false` on complex queries to avoid speculative over-fetching.
    fn fast_media_matches(&self, media: &str) -> bool {
        let trimmed = media.trim();
        if trimmed.is_empty() ||
            trimmed.eq_ignore_ascii_case("all") ||
            trimmed.eq_ignore_ascii_case("screen")
        {
            return true;
        }
        let inner = trimmed
            .strip_prefix('(')
            .and_then(|s| s.strip_suffix(')'))
            .map(str::trim);
        let Some(clause) = inner else {
            return false;
        };
        let Some((feature, value)) = clause.split_once(':') else {
            return false;
        };
        let feature = feature.trim();
        let value = value.trim();
        let Some(px_str) = value
            .strip_suffix("px")
            .or_else(|| value.strip_suffix("PX"))
        else {
            return false;
        };
        let Ok(px) = px_str.trim().parse::<f64>() else {
            return false;
        };
        if feature.eq_ignore_ascii_case("min-width") {
            self.viewport_width >= px
        } else if feature.eq_ignore_ascii_case("max-width") {
            self.viewport_width <= px
        } else {
            false
        }
    }

    /// Fast `srcset` candidate selector matching Servo's `SourceSet` density heuristic.
    fn select_srcset_url(&self, srcset: &str, default_src: Option<&str>) -> Option<ServoUrl> {
        let mut sources = parse_a_srcset_attribute(srcset);
        let has_width = sources.iter().any(|s| s.descriptor.width.is_some());
        let has_1x = sources.iter().any(|s| s.descriptor.density == Some(1.0));
        if let Some(default_src) = default_src &&
            !default_src.trim().is_empty() &&
            !has_width &&
            !has_1x
        {
            sources.push(crate::dom::srcset::ImageSource {
                url: default_src.to_owned(),
                descriptor: crate::dom::srcset::Descriptor {
                    width: None,
                    density: Some(1.0),
                },
            });
        }
        if sources.is_empty() {
            return default_src.and_then(|src| self.resolve_url(src));
        }

        let target_width = self.viewport_width.max(1.0);
        let mut best_ge_dpr: Option<(f64, &str)> = None;
        let mut largest: Option<(f64, &str)> = None;

        for src in &sources {
            let density = if let Some(d) = src.descriptor.density {
                d
            } else if let Some(w) = src.descriptor.width {
                w as f64 / target_width
            } else {
                1.0
            };
            if largest.is_none_or(|(best_d, _)| density > best_d) {
                largest = Some((density, src.url.as_str()));
            }
            if density >= self.dpr && best_ge_dpr.is_none_or(|(best_d, _)| density < best_d) {
                best_ge_dpr = Some((density, src.url.as_str()));
            }
        }

        let chosen = best_ge_dpr.or(largest).map(|(_, url)| url)?;
        self.resolve_url(chosen)
    }
}
