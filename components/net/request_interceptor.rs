/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use content_security_policy::Destination;
use embedder_traits::{GenericEmbedderProxy, WebResourceRequest, WebResourceResponseMsg};
use http::{HeaderMap, HeaderValue, StatusCode, header};
use log::error;
use net_traits::http_status::HttpStatus;
use net_traits::request::{Origin, Request, RequestBuilder, RequestMode};
use net_traits::response::{Response, ResponseBody};
use net_traits::{NetworkError, ResourceFetchTimingContainer};
use servo_base::id::WebViewId;
use servo_url::{ImmutableOrigin, ServoUrl};

use crate::embedder::NetToEmbedderMsg;

/// Zero-clone borrowed view of a network request evaluated on Servo's hot fetch path
/// before acquiring `FetchContext::request_interceptor` or cloning request headers/method.
#[derive(Clone, Debug)]
pub struct FastWebResourceRequestView<'a> {
    pub url: &'a ServoUrl,
    pub destination: Destination,
    pub initiator_host: Option<Cow<'a, str>>,
    pub referrer_url: Option<&'a ServoUrl>,
    pub is_for_main_frame: bool,
    pub is_redirect: bool,
    pub is_websocket: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FastWebResourceDecision {
    Allow,
    Cancel,
    RedirectSynthetic {
        status: u16,
        content_type: &'static str,
        body: &'static [u8],
    },
    RewriteUrl(ServoUrl),
    DelegateToEmbedder,
}

pub type FastWebResourceFilter = Arc<
    dyn Fn(Option<WebViewId>, &FastWebResourceRequestView<'_>) -> FastWebResourceDecision
        + Send
        + Sync,
>;

static FAST_WEB_RESOURCE_FILTER_ENABLED: AtomicBool = AtomicBool::new(false);
static FAST_WEB_RESOURCE_FILTER: RwLock<Option<FastWebResourceFilter>> = RwLock::new(None);

pub fn set_fast_web_resource_filter(filter: Option<FastWebResourceFilter>) {
    let mut guard = FAST_WEB_RESOURCE_FILTER
        .write()
        .unwrap_or_else(|e| e.into_inner());
    FAST_WEB_RESOURCE_FILTER_ENABLED.store(filter.is_some(), Ordering::Release);
    *guard = filter;
}

fn extract_origin_host<'a>(origin: &'a Origin) -> Option<Cow<'a, str>> {
    match origin {
        Origin::Origin(ImmutableOrigin::Tuple(_, host, _)) => match host {
            url::Host::Domain(domain) => Some(Cow::Borrowed(domain.as_str())),
            url::Host::Ipv4(ip) => Some(Cow::Owned(ip.to_string())),
            url::Host::Ipv6(ip) => Some(Cow::Owned(ip.to_string())),
        },
        _ => None,
    }
}

fn build_synthetic_response(
    url: ServoUrl,
    timing_info: &ResourceFetchTimingContainer,
    status: u16,
    content_type: &'static str,
    body: &'static [u8],
) -> Response {
    let timing = timing_info.inner().clone();
    let mut synthetic = Response::new(url, timing);
    let status_code = StatusCode::from_u16(status).unwrap_or(StatusCode::OK);
    let reason = status_code
        .canonical_reason()
        .unwrap_or("OK")
        .as_bytes()
        .to_vec();
    synthetic.status = HttpStatus::new(status_code, reason);
    if let Ok(value) = HeaderValue::from_str(content_type) {
        synthetic.headers.insert(header::CONTENT_TYPE, value);
    }
    synthetic.headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    *synthetic.body.lock() = ResponseBody::Done(body.to_vec());
    synthetic
}

/// Evaluates the registered fast filter without acquiring `RequestInterceptor`'s async mutex
/// or cloning `Request::headers` / `Request::method`.
///
/// Returns `true` if the decision was fully handled (`Allow`, `Cancel`, `RedirectSynthetic`,
/// or `RewriteUrl`), or `false` if the caller must delegate to the embedder interceptor.
pub(crate) fn evaluate_fast_web_resource_filter(
    request: &mut Request,
    response: &mut Option<Response>,
    timing_info: &ResourceFetchTimingContainer,
) -> bool {
    if !FAST_WEB_RESOURCE_FILTER_ENABLED.load(Ordering::Acquire) {
        return false;
    }
    let fast_filter = FAST_WEB_RESOURCE_FILTER
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let Some(filter) = fast_filter else {
        return false;
    };

    let decision = {
        let Some(current_url_claim) = request.url_list.last() else {
            return false;
        };
        let url: &ServoUrl = current_url_claim;
        let referrer_url = request.referrer.to_url();
        let initiator_host = extract_origin_host(&request.origin)
            .or_else(|| {
                request
                    .client
                    .as_ref()
                    .and_then(|client| extract_origin_host(&client.origin))
            })
            .or_else(|| referrer_url.and_then(|r| r.host_str()).map(Cow::Borrowed));

        let view = FastWebResourceRequestView {
            url,
            destination: request.destination,
            initiator_host,
            referrer_url,
            is_for_main_frame: matches!(request.destination, Destination::Document),
            is_redirect: request.redirect_count > 0,
            is_websocket: matches!(request.mode, RequestMode::WebSocket { .. }),
        };
        filter(request.target_webview_id, &view)
    };

    match decision {
        FastWebResourceDecision::Allow => true,
        FastWebResourceDecision::Cancel => {
            *response = Some(Response::network_error(NetworkError::BlockedByFilter));
            true
        },
        FastWebResourceDecision::RedirectSynthetic {
            status,
            content_type,
            body,
        } => {
            *response = Some(build_synthetic_response(
                request.current_url(),
                timing_info,
                status,
                content_type,
                body,
            ));
            true
        },
        FastWebResourceDecision::RewriteUrl(new_url) => {
            *request.current_url_mut() = new_url;
            true
        },
        FastWebResourceDecision::DelegateToEmbedder => false,
    }
}

/// Evaluates the fast filter for a DNS/preconnect warmup hint without allocating a `Request`.
pub(crate) fn evaluate_fast_warmup_url(
    webview_id: Option<WebViewId>,
    url: &ServoUrl,
) -> Option<FastWebResourceDecision> {
    if !FAST_WEB_RESOURCE_FILTER_ENABLED.load(Ordering::Acquire) {
        return None;
    }
    let fast_filter = FAST_WEB_RESOURCE_FILTER
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()?;
    let view = FastWebResourceRequestView {
        url,
        destination: Destination::None,
        initiator_host: None,
        referrer_url: None,
        is_for_main_frame: false,
        is_redirect: false,
        is_websocket: false,
    };
    Some(fast_filter(webview_id, &view))
}

/// Evaluates the fast filter for a subframe (`<iframe>`) navigation before Constellation
/// spawns a child pipeline or `--content-process`.
pub fn evaluate_fast_subframe_url(
    webview_id: Option<WebViewId>,
    url: &ServoUrl,
    initiator_url: Option<&ServoUrl>,
) -> Option<FastWebResourceDecision> {
    if !FAST_WEB_RESOURCE_FILTER_ENABLED.load(Ordering::Acquire) {
        return None;
    }
    let fast_filter = FAST_WEB_RESOURCE_FILTER
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()?;
    let view = FastWebResourceRequestView {
        url,
        destination: Destination::IFrame,
        initiator_host: initiator_url.and_then(|u| u.host_str()).map(Cow::Borrowed),
        referrer_url: initiator_url,
        is_for_main_frame: false,
        is_redirect: false,
        is_websocket: false,
    };
    Some(fast_filter(webview_id, &view))
}

/// Evaluates the fast filter for a speculative prefetch request in `resource_thread`
/// before spawning a Tokio fetch task or queueing on `PriorityHostGate`.
pub(crate) fn evaluate_fast_prefetch_request(
    request: &RequestBuilder,
) -> Option<FastWebResourceDecision> {
    if !FAST_WEB_RESOURCE_FILTER_ENABLED.load(Ordering::Acquire) {
        return None;
    }
    let fast_filter = FAST_WEB_RESOURCE_FILTER
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()?;
    let url: &ServoUrl = &request.url;
    let referrer_url = request.referrer.to_url();
    let initiator_host = extract_origin_host(&request.origin)
        .or_else(|| {
            request
                .client
                .as_ref()
                .and_then(|client| extract_origin_host(&client.origin))
        })
        .or_else(|| referrer_url.and_then(|r| r.host_str()).map(Cow::Borrowed));
    let view = FastWebResourceRequestView {
        url,
        destination: request.destination,
        initiator_host,
        referrer_url,
        is_for_main_frame: false,
        is_redirect: false,
        is_websocket: false,
    };
    Some(fast_filter(request.target_webview_id, &view))
}

#[derive(Clone, Debug)]
pub struct HttpTraceEvent {
    pub timestamp_ms: u64,
    pub webview_id: Option<WebViewId>,
    pub method: String,
    pub url: String,
    pub status: Option<u16>,
    pub http_version: Option<String>,
    pub duration_ms: u64,
    pub req_body_bytes: Option<usize>,
    pub req_chunked: bool,
    pub req_content_encoding: Option<String>,
    pub req_cookie_bytes: usize,
    pub req_headers: Vec<(String, String)>,
    pub resp_headers: Vec<(String, String)>,
    pub error: Option<String>,
}

pub type HttpTraceObserver = Arc<dyn Fn(HttpTraceEvent) + Send + Sync>;

static HTTP_TRACE_ENABLED: AtomicBool = AtomicBool::new(false);
static HTTP_TRACE_OBSERVER: RwLock<Option<HttpTraceObserver>> = RwLock::new(None);

pub fn set_http_trace_observer(observer: Option<HttpTraceObserver>) {
    let mut guard = HTTP_TRACE_OBSERVER
        .write()
        .unwrap_or_else(|e| e.into_inner());
    HTTP_TRACE_ENABLED.store(observer.is_some(), Ordering::Release);
    *guard = observer;
}

pub fn is_http_trace_enabled() -> bool {
    HTTP_TRACE_ENABLED.load(Ordering::Acquire)
}

pub fn emit_http_trace_event(event: HttpTraceEvent) {
    let observer = HTTP_TRACE_OBSERVER
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(observer) = observer {
        observer(event);
    }
}

fn is_sensitive_header_name(lower_name: &str) -> bool {
    matches!(
        lower_name,
        "cookie" | "set-cookie" | "authorization" | "proxy-authorization"
    ) || lower_name.contains("token") ||
        lower_name.contains("secret") ||
        lower_name.contains("password") ||
        lower_name.contains("apikey") ||
        lower_name.contains("api-key") ||
        lower_name.contains("csrf")
}

pub fn sanitize_headers_for_trace(headers: &HeaderMap) -> (Vec<(String, String)>, usize) {
    let mut out = Vec::with_capacity(headers.len());
    let mut cookie_bytes = 0usize;
    for (name, value) in headers.iter() {
        let lower_name = name.as_str().to_ascii_lowercase();
        let raw_bytes = value.as_bytes();
        if lower_name == "cookie" {
            cookie_bytes = cookie_bytes.saturating_add(raw_bytes.len());
        }
        let rendered = if is_sensitive_header_name(&lower_name) {
            format!("<redacted:{} bytes>", raw_bytes.len())
        } else {
            String::from_utf8_lossy(raw_bytes).into_owned()
        };
        out.push((lower_name, rendered));
    }
    (out, cookie_bytes)
}

#[derive(Clone)]
pub struct RequestInterceptor {
    embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
}

impl RequestInterceptor {
    pub fn new(embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>) -> RequestInterceptor {
        RequestInterceptor { embedder_proxy }
    }

    pub(crate) async fn intercept_request_delegated(
        &self,
        request: &mut Request,
        response: &mut Option<Response>,
        timing_info: &ResourceFetchTimingContainer,
    ) {
        let is_for_main_frame = matches!(request.destination, Destination::Document);
        let web_resource_request = WebResourceRequest {
            method: request.method.clone(),
            url: request.current_url(),
            headers: request.headers.clone(),
            destination: request.destination,
            referrer_url: request.referrer.to_url().cloned(),
            is_for_main_frame,
            is_redirect: request.redirect_count > 0,
        };

        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();

        self.embedder_proxy
            .send(NetToEmbedderMsg::WebResourceRequested(
                request.target_webview_id,
                web_resource_request,
                sender,
            ));

        // TODO: use done_chan and run in CoreResourceThreadPool.
        let mut accumulated_body = Vec::new();
        while let Some(message) = receiver.recv().await {
            match message {
                WebResourceResponseMsg::Start(webresource_response) => {
                    let timing = timing_info.inner().clone();
                    let mut response_override =
                        Response::new(webresource_response.url.into(), timing);
                    response_override.headers = webresource_response.headers;
                    response_override.status = HttpStatus::new(
                        webresource_response.status_code,
                        webresource_response.status_message,
                    );
                    *response = Some(response_override);
                },
                WebResourceResponseMsg::SendBodyData(data) => {
                    accumulated_body.push(data);
                },
                WebResourceResponseMsg::FinishLoad => {
                    if accumulated_body.is_empty() {
                        break;
                    }
                    let Some(response) = response.as_mut() else {
                        error!("Received unexpected FinishLoad message");
                        break;
                    };
                    *response.body.lock() =
                        ResponseBody::Done(accumulated_body.into_iter().flatten().collect());
                    break;
                },
                WebResourceResponseMsg::CancelLoad => {
                    *response = Some(Response::network_error(NetworkError::LoadCancelled));
                    break;
                },
                WebResourceResponseMsg::DoNotIntercept => break,
            }
        }
    }
}
