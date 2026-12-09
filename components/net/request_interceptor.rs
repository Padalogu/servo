/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use content_security_policy::Destination;
use embedder_traits::{GenericEmbedderProxy, WebResourceRequest, WebResourceResponseMsg};
use log::error;
use http::HeaderMap;
use net_traits::http_status::HttpStatus;
use net_traits::request::Request;
use net_traits::response::{Response, ResponseBody};
use net_traits::{NetworkError, ResourceFetchTimingContainer};
use servo_base::id::WebViewId;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use crate::embedder::NetToEmbedderMsg;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FastWebResourceDecision {
    Allow,
    Cancel,
    DelegateToEmbedder,
}

pub type FastWebResourceFilter =
    Arc<dyn Fn(Option<WebViewId>, &WebResourceRequest) -> FastWebResourceDecision + Send + Sync>;

static FAST_WEB_RESOURCE_FILTER: RwLock<Option<FastWebResourceFilter>> = RwLock::new(None);

pub fn set_fast_web_resource_filter(filter: Option<FastWebResourceFilter>) {
    let mut guard = FAST_WEB_RESOURCE_FILTER
        .write()
        .unwrap_or_else(|e| e.into_inner());
    *guard = filter;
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

    pub(crate) async fn intercept_request(
        &self,
        request: &mut Request,
        response: &mut Option<Response>,
        timing_info: &ResourceFetchTimingContainer,
    ) {
        let is_for_main_frame = matches!(request.destination, Destination::Document);
        let web_resource_request = WebResourceRequest {
            method: request.method.clone(),
            url: request.url(),
            headers: request.headers.clone(),
            destination: request.destination,
            referrer_url: request.referrer.to_url().cloned(),
            is_for_main_frame,
            is_redirect: request.redirect_count > 0,
        };

        let fast_filter = FAST_WEB_RESOURCE_FILTER
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(filter) = fast_filter {
            match filter(request.target_webview_id, &web_resource_request) {
                FastWebResourceDecision::Allow => return,
                FastWebResourceDecision::Cancel => {
                    *response = Some(Response::network_error(NetworkError::LoadCancelled));
                    return;
                },
                FastWebResourceDecision::DelegateToEmbedder => {},
            }
        }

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
