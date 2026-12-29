/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use dom_struct::dom_struct;
use http::Method as HttpMethod;
use js::context::JSContext;
use js::conversions::{ConversionResult, FromJSValConvertible};
use js::realm::CurrentRealm;
use js::rust::HandleValue;
use script_bindings::domstring::TracedDOMString;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::DomRoot;
use servo_base::generic_channel::{GenericCallback, GenericSend};
use storage_traits::cache_storage::{
    CacheQueryParams, CacheStorageThreadMessage, CacheStorageThreadResponse, CachedHttpEntry,
    CachedResponseType,
};

use crate::dom::bindings::codegen::Bindings::CacheBinding::CacheMethods;
use crate::dom::bindings::codegen::Bindings::RequestBinding::{RequestInit, RequestMethods};
use crate::dom::bindings::codegen::Bindings::ResponseBinding::{
    ResponseMethods, ResponseType as DOMResponseType,
};
use crate::dom::bindings::codegen::GenericBindings::CacheBinding::CacheQueryOptions;
use crate::dom::bindings::codegen::UnionTypes::RequestOrUSVString;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::str::DOMString;
use crate::dom::fetch::request::Request;
use crate::dom::fetch::response::Response;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::wait_for_all;
use crate::dom::{Promise, RootedPromise, TracedPromise};
use crate::fetch::body::BodyMixin;
use crate::fetch::fetch::Fetch;

fn has_wildcard_vary(headers: &[(String, Vec<u8>)]) -> bool {
    headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("vary") &&
            String::from_utf8_lossy(value)
                .split(',')
                .any(|token| token.trim_matches(|c| matches!(c, ' ' | '\t' | '\r' | '\n')) == "*")
    })
}

fn cache_error_from_string(err: String) -> Error {
    match err.as_str() {
        "QuotaExceededError" => Error::QuotaExceeded {
            quota: None,
            requested: None,
        },
        "InvalidStateError" => Error::InvalidState(None),
        _ => Error::Operation(Some(err)),
    }
}

fn query_params_from_options(options: &CacheQueryOptions) -> CacheQueryParams {
    CacheQueryParams {
        ignore_search: options.ignoreSearch,
        ignore_method: options.ignoreMethod,
        ignore_vary: options.ignoreVary,
    }
}

#[derive(Clone)]
struct CachedEntryMeta {
    request_url: String,
    request_method: String,
    request_headers: Vec<(String, Vec<u8>)>,
    request_reload_navigation: bool,
    request_history_navigation: bool,
    response_url: String,
    response_status: u16,
    response_status_text: Vec<u8>,
    response_headers: Vec<(String, Vec<u8>)>,
    response_type: CachedResponseType,
    response_has_body: bool,
}

impl CachedEntryMeta {
    fn into_entry(self, response_body: Vec<u8>) -> CachedHttpEntry {
        CachedHttpEntry {
            request_url: self.request_url,
            request_method: self.request_method,
            request_headers: self.request_headers,
            request_reload_navigation: self.request_reload_navigation,
            request_history_navigation: self.request_history_navigation,
            response_url: self.response_url,
            response_status: self.response_status,
            response_status_text: self.response_status_text,
            response_headers: self.response_headers,
            response_body,
            response_type: self.response_type,
            response_has_body: self.response_has_body,
        }
    }
}

fn validate_cache_put_request(request: &Request) -> Result<(), Error> {
    let url = request.request().current_url();
    if !matches!(url.scheme(), "http" | "https") {
        return Err(Error::Type(
            c"Cache.put requires an http or https request URL".to_owned(),
        ));
    }
    if request.request().method != HttpMethod::GET {
        return Err(Error::Type(
            c"Cache.put only supports GET requests".to_owned(),
        ));
    }
    if request.is_unusable() {
        return Err(Error::Type(c"Request body is unusable".to_owned()));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn capture_response_meta(
    cx: &mut JSContext,
    request_url: String,
    request_method: String,
    request_headers: Vec<(String, Vec<u8>)>,
    request_reload_navigation: bool,
    request_history_navigation: bool,
    response: &Response,
) -> Result<CachedEntryMeta, Error> {
    let response_type = match response.Type() {
        DOMResponseType::Basic => CachedResponseType::Basic,
        DOMResponseType::Cors => CachedResponseType::Cors,
        DOMResponseType::Default => CachedResponseType::Default,
        DOMResponseType::Error => CachedResponseType::Error,
        DOMResponseType::Opaque => CachedResponseType::Opaque,
        DOMResponseType::Opaqueredirect => CachedResponseType::Opaqueredirect,
    };
    if response.Status() == 206 {
        return Err(Error::Type(
            c"Cannot cache a 206 Partial Content response".to_owned(),
        ));
    }
    let response_headers = response.Headers(cx).sort_and_combine();
    if !matches!(
        response_type,
        CachedResponseType::Opaque | CachedResponseType::Opaqueredirect
    ) && has_wildcard_vary(&response_headers)
    {
        return Err(Error::Type(
            c"Cannot cache a response with Vary: *".to_owned(),
        ));
    }
    if response.is_unusable() {
        return Err(Error::Type(c"Response body is unusable".to_owned()));
    }

    Ok(CachedEntryMeta {
        request_url,
        request_method,
        request_headers,
        request_reload_navigation,
        request_history_navigation,
        response_url: response.Url().0,
        response_status: response.Status(),
        response_status_text: response.StatusText().into(),
        response_headers,
        response_type,
        response_has_body: response.body().is_some(),
    })
}

/// <https://w3c.github.io/ServiceWorker/#cache>
#[dom_struct]
pub(crate) struct Cache {
    reflector_: Reflector,

    /// The name used to identify
    /// <https://w3c.github.io/ServiceWorker/#dfn-relevant-request-response-list>
    name: TracedDOMString,

    cache_id: Option<u64>,

    #[no_trace]
    callback: RefCell<Option<GenericCallback<CacheStorageThreadResponse>>>,

    next_op_id: Cell<u64>,

    pending_promises: RefCell<Vec<(u64, TracedPromise)>>,
}

impl Cache {
    fn new_inherited(name: DOMString, cache_id: Option<u64>) -> Cache {
        Cache {
            reflector_: Reflector::new(),
            name: name.traced(),
            cache_id,
            callback: Default::default(),
            next_op_id: Cell::new(1),
            pending_promises: Default::default(),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        name: DOMString,
        cache_id: Option<u64>,
    ) -> DomRoot<Cache> {
        reflect_dom_object(cx, Box::new(Cache::new_inherited(name, cache_id)), global)
    }

    fn allocate_op_id(&self) -> u64 {
        let op_id = self.next_op_id.get();
        self.next_op_id.set(op_id.wrapping_add(1).max(1));
        op_id
    }

    fn take_pending_promise(&self, cx: &JSContext, op_id: u64) -> Option<RootedPromise> {
        let mut pending = self.pending_promises.borrow_mut();
        let idx = pending.iter().position(|(id, _)| *id == op_id)?;
        let (_, promise) = pending.swap_remove(idx);
        Some(promise.root(cx))
    }

    /// Setup the callback to the backend service, if this hasn't been done already.
    pub(crate) fn get_or_setup_callback(&self) -> GenericCallback<CacheStorageThreadResponse> {
        if let Some(cb) = self.callback.borrow().as_ref() {
            return cb.clone();
        }

        let global = self.global();
        let response_listener = Trusted::new(self);

        let task_source = global
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let callback = GenericCallback::new(move |message| {
            let response_listener = response_listener.clone();
            let response = match message {
                Ok(inner) => Some(inner),
                Err(err) => {
                    error!("Error in Cache callback {:?}.", err);
                    None
                },
            };
            task_source.queue(task!(set_request_result_to_database: move |cx| {
                let cache = response_listener.root();
                cache.handle_response(cx, response)
            }));
        })
        .expect("Could not create Cache callback");

        *self.callback.borrow_mut() = Some(callback.clone());

        callback
    }

    fn finish_put(&self, cx: &mut JSContext, op_id: u64, entries: Vec<CachedHttpEntry>) {
        let global = self.global();
        let callback = self.get_or_setup_callback();
        if global
            .storage_threads()
            .send(CacheStorageThreadMessage::Put {
                op_id,
                cache_name: self.name.to_string(),
                cache_id: self.cache_id,
                entries,
                callback,
                origin: global.origin().immutable().clone(),
            })
            .is_err()
        {
            if let Some(promise) = self.take_pending_promise(cx, op_id) {
                promise.reject_error(
                    cx,
                    Error::Operation(Some("Could not send Put to CacheStorage backend.".to_string())),
                );
            }
        }
    }

    fn handle_response(&self, cx: &mut JSContext, response: Option<CacheStorageThreadResponse>) {
        let response = match response {
            Some(response) => response,
            None => {
                let pending: Vec<_> = self.pending_promises.borrow_mut().drain(..).collect();
                for (_, traced) in pending {
                    traced.root(cx).reject_error(
                        cx,
                        Error::Operation(Some("No response from Cache backend.".to_string())),
                    );
                }
                return;
            },
        };
        match response {
            CacheStorageThreadResponse::MatchResult { op_id, result } => {
                let Some(promise) = self.take_pending_promise(cx, op_id) else {
                    debug_assert!(false, "No pending promise for Cache MatchResult op_id={op_id}.");
                    return;
                };
                match result {
                    Ok(Some(entry)) => {
                        match Response::from_cached_entry(cx, &self.global(), entry) {
                            Ok(response) => promise.resolve_native(cx, &response),
                            Err(err) => promise.reject_error(cx, err),
                        }
                    },
                    Ok(None) => promise.resolve_native(cx, &()),
                    Err(err) => promise.reject_error(cx, cache_error_from_string(err)),
                }
            },
            CacheStorageThreadResponse::MatchAllResult { op_id, result } => {
                let Some(promise) = self.take_pending_promise(cx, op_id) else {
                    debug_assert!(
                        false,
                        "No pending promise for Cache MatchAllResult op_id={op_id}."
                    );
                    return;
                };
                match result {
                    Ok(entries) => {
                        let global = self.global();
                        let mut responses = Vec::with_capacity(entries.len());
                        for entry in entries {
                            match Response::from_cached_entry(cx, &global, entry) {
                                Ok(response) => responses.push(response),
                                Err(err) => {
                                    promise.reject_error(cx, err);
                                    return;
                                },
                            }
                        }
                        promise.resolve_native(cx, &responses);
                    },
                    Err(err) => promise.reject_error(cx, cache_error_from_string(err)),
                }
            },
            CacheStorageThreadResponse::PutResult { op_id, result } => {
                let Some(promise) = self.take_pending_promise(cx, op_id) else {
                    debug_assert!(false, "No pending promise for Cache PutResult op_id={op_id}.");
                    return;
                };
                match result {
                    Ok(()) => promise.resolve_native(cx, &()),
                    Err(err) => promise.reject_error(cx, cache_error_from_string(err)),
                }
            },
            CacheStorageThreadResponse::DeleteResult { op_id, result } => {
                let Some(promise) = self.take_pending_promise(cx, op_id) else {
                    debug_assert!(false, "No pending promise for Cache DeleteResult op_id={op_id}.");
                    return;
                };
                match result {
                    Ok(deleted) => promise.resolve_native(cx, &deleted),
                    Err(err) => promise.reject_error(cx, cache_error_from_string(err)),
                }
            },
            CacheStorageThreadResponse::KeysResult { op_id, result } => {
                let Some(promise) = self.take_pending_promise(cx, op_id) else {
                    debug_assert!(false, "No pending promise for Cache KeysResult op_id={op_id}.");
                    return;
                };
                match result {
                    Ok(entries) => {
                        let global = self.global();
                        let mut request_list: Vec<DomRoot<Request>> =
                            Vec::with_capacity(entries.len());
                        for entry in &entries {
                            match Request::from_cached_entry(cx, &global, entry) {
                                Ok(request) => request_list.push(request),
                                Err(err) => {
                                    promise.reject_error(cx, err);
                                    return;
                                },
                            }
                        }
                        promise.resolve_native(cx, &request_list);
                    },
                    Err(err) => promise.reject_error(cx, cache_error_from_string(err)),
                }
            },
            CacheStorageThreadResponse::DeleteCacheResult { .. } |
            CacheStorageThreadResponse::HasCacheResult { .. } |
            CacheStorageThreadResponse::OpenCacheResult { .. } |
            CacheStorageThreadResponse::StorageKeysResult { .. } => debug_assert!(
                false,
                "Unexpected CacheStorage-level response in Cache handle_response."
            ),
        }
    }
}

impl CacheMethods<crate::DomTypeHolder> for Cache {
    /// <https://w3c.github.io/ServiceWorker/#dom-cache-match>
    fn Match(
        &self,
        cx: &mut JSContext,
        request: RequestOrUSVString,
        options: &CacheQueryOptions,
    ) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);

        let req = match Request::from_request_or_usv_string(cx, &global, request) {
            Ok(req) => req,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };

        if req.request().method != HttpMethod::GET && !options.ignoreMethod {
            promise.resolve_native(cx, &());
            return promise;
        }

        let op_id = self.allocate_op_id();
        let callback = self.get_or_setup_callback();
        let request_url = req.request().current_url().into_string();
        let request_method = String::from_utf8_lossy(&req.Method()).into_owned();
        let request_headers = req.Headers(cx).sort_and_combine();

        self.pending_promises
            .borrow_mut()
            .push((op_id, promise.to_traced()));

        if global
            .storage_threads()
            .send(CacheStorageThreadMessage::Match {
                op_id,
                cache_name: self.name.to_string(),
                cache_id: self.cache_id,
                request_url,
                request_method,
                request_headers,
                query: query_params_from_options(options),
                callback,
                origin: global.origin().immutable().clone(),
            })
            .is_err()
        {
            if let Some(p) = self.take_pending_promise(cx, op_id) {
                p.reject_error(
                    cx,
                    Error::Operation(Some("Could not run the parallel steps.".to_string())),
                );
            }
        }

        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-matchall>
    fn MatchAll(
        &self,
        cx: &mut JSContext,
        request: Option<RequestOrUSVString>,
        options: &CacheQueryOptions,
    ) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);

        let (request_url, request_method, request_headers) = match request {
            Some(input) => {
                let req = match Request::from_request_or_usv_string(cx, &global, input) {
                    Ok(req) => req,
                    Err(err) => {
                        promise.reject_error(cx, err);
                        return promise;
                    },
                };
                if req.request().method != HttpMethod::GET && !options.ignoreMethod {
                    let empty: Vec<DomRoot<Response>> = Vec::new();
                    promise.resolve_native(cx, &empty);
                    return promise;
                }
                (
                    Some(req.request().current_url().into_string()),
                    String::from_utf8_lossy(&req.Method()).into_owned(),
                    req.Headers(cx).sort_and_combine(),
                )
            },
            None => (None, "GET".to_owned(), Vec::new()),
        };

        let op_id = self.allocate_op_id();
        let callback = self.get_or_setup_callback();
        self.pending_promises
            .borrow_mut()
            .push((op_id, promise.to_traced()));

        if global
            .storage_threads()
            .send(CacheStorageThreadMessage::MatchAll {
                op_id,
                cache_name: self.name.to_string(),
                cache_id: self.cache_id,
                request_url,
                request_method,
                request_headers,
                query: query_params_from_options(options),
                callback,
                origin: global.origin().immutable().clone(),
            })
            .is_err()
        {
            if let Some(p) = self.take_pending_promise(cx, op_id) {
                p.reject_error(
                    cx,
                    Error::Operation(Some("Could not run the parallel steps.".to_string())),
                );
            }
        }

        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-add>
    fn Add(&self, cx: &mut CurrentRealm, request: RequestOrUSVString) -> RootedPromise {
        self.AddAll(cx, vec![request])
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-addall>
    fn AddAll(&self, cx: &mut CurrentRealm, requests: Vec<RequestOrUSVString>) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new_in_realm(cx);

        if requests.is_empty() {
            promise.resolve_native(cx, &());
            return promise;
        }

        let mut req_metas = Vec::with_capacity(requests.len());
        let mut fetch_promises = Vec::with_capacity(requests.len());
        let empty_init = RequestInit::empty();

        for input in requests {
            let req = match Request::from_request_or_usv_string(cx, &global, input) {
                Ok(req) => req,
                Err(err) => {
                    promise.reject_error(cx, err);
                    return promise;
                },
            };
            if let Err(err) = validate_cache_put_request(&req) {
                promise.reject_error(cx, err);
                return promise;
            }
            let (req_reload_nav, req_history_nav) = {
                let net_req = req.request();
                (net_req.reload_navigation, net_req.history_navigation)
            };
            req_metas.push((
                req.request().current_url().into_string(),
                String::from_utf8_lossy(&req.Method()).into_owned(),
                req.Headers(cx).sort_and_combine(),
                req_reload_nav,
                req_history_nav,
            ));
            fetch_promises.push(Fetch(
                &global,
                RequestOrUSVString::Request(req),
                &empty_init,
                cx,
            ));
        }

        let op_id = self.allocate_op_id();
        self.pending_promises
            .borrow_mut()
            .push((op_id, promise.to_traced()));

        let trusted_success = Trusted::new(self);
        let trusted_fail = Trusted::new(self);

        let failure_steps = Rc::new(move |cx: &mut JSContext, reason: HandleValue| {
            if let Some(p) = trusted_fail.root().take_pending_promise(cx, op_id) {
                p.reject(cx, reason);
            }
        });

        let success_steps = Rc::new(move |cx: &mut JSContext, results: Vec<HandleValue>| {
            let cache = trusted_success.root();
            let mut validated = Vec::with_capacity(results.len());

            for ((req_url, req_method, req_headers, req_reload_nav, req_history_nav), val) in
                req_metas.iter().zip(results)
            {
                let Ok(ConversionResult::Success(resp)) =
                    <DomRoot<Response> as FromJSValConvertible>::from_jsval(cx, val, ())
                else {
                    if let Some(p) = cache.take_pending_promise(cx, op_id) {
                        p.reject_error(cx, Error::Type(c"Expected Response object".to_owned()));
                    }
                    return;
                };
                if !resp.Ok() {
                    if let Some(p) = cache.take_pending_promise(cx, op_id) {
                        p.reject_error(
                            cx,
                            Error::Type(c"Request failed with non-ok status".to_owned()),
                        );
                    }
                    return;
                }
                let meta = match capture_response_meta(
                    cx,
                    req_url.clone(),
                    req_method.clone(),
                    req_headers.clone(),
                    *req_reload_nav,
                    *req_history_nav,
                    &resp,
                ) {
                    Ok(meta) => meta,
                    Err(err) => {
                        if let Some(p) = cache.take_pending_promise(cx, op_id) {
                            p.reject_error(cx, err);
                        }
                        return;
                    },
                };
                validated.push((meta, resp));
            }

            let total = validated.len();
            let aborted = Rc::new(Cell::new(false));
            let remaining = Rc::new(Cell::new(total));
            let collected: Rc<RefCell<Vec<Option<CachedHttpEntry>>>> =
                Rc::new(RefCell::new(vec![None; total]));

            for (idx, (meta, resp)) in validated.into_iter().enumerate() {
                if aborted.get() {
                    return;
                }
                if let Some(stream) = resp.body() {
                    let reader = match stream.acquire_default_reader(cx) {
                        Ok(r) => r,
                        Err(err) => {
                            aborted.set(true);
                            if let Some(p) = cache.take_pending_promise(cx, op_id) {
                                p.reject_error(cx, err);
                            }
                            return;
                        },
                    };
                    let collected_ok = collected.clone();
                    let remaining_ok = remaining.clone();
                    let aborted_ok = aborted.clone();
                    let trusted_ok = Trusted::new(&*cache);
                    let meta_ok = meta;

                    let aborted_err = aborted.clone();
                    let trusted_err = Trusted::new(&*cache);

                    reader.read_all_bytes(
                        cx,
                        Rc::new(move |cx, bytes| {
                            if aborted_ok.get() {
                                return;
                            }
                            collected_ok.borrow_mut()[idx] =
                                Some(meta_ok.clone().into_entry(bytes.to_vec()));
                            let left = remaining_ok.get().saturating_sub(1);
                            remaining_ok.set(left);
                            if left == 0 {
                                let entries: Vec<CachedHttpEntry> = collected_ok
                                    .borrow_mut()
                                    .drain(..)
                                    .flatten()
                                    .collect();
                                trusted_ok.root().finish_put(cx, op_id, entries);
                            }
                        }),
                        Rc::new(move |cx, err_val| {
                            if aborted_err.replace(true) {
                                return;
                            }
                            if let Some(p) = trusted_err.root().take_pending_promise(cx, op_id) {
                                p.reject(cx, err_val);
                            }
                        }),
                    );
                } else {
                    collected.borrow_mut()[idx] = Some(meta.into_entry(Vec::new()));
                    let left = remaining.get().saturating_sub(1);
                    remaining.set(left);
                }
            }

            if !aborted.get() && remaining.get() == 0 {
                let entries: Vec<CachedHttpEntry> =
                    collected.borrow_mut().drain(..).flatten().collect();
                cache.finish_put(cx, op_id, entries);
            }
        });

        wait_for_all(cx, &global, fetch_promises, success_steps, failure_steps);
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-put>
    fn Put(
        &self,
        cx: &mut JSContext,
        request: RequestOrUSVString,
        response: &Response,
    ) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);

        let req = match Request::from_request_or_usv_string(cx, &global, request) {
            Ok(req) => req,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };

        if let Err(err) = validate_cache_put_request(&req) {
            promise.reject_error(cx, err);
            return promise;
        }

        let (request_url, request_reload_navigation, request_history_navigation) = {
            let net_req = req.request();
            (
                net_req.current_url().into_string(),
                net_req.reload_navigation,
                net_req.history_navigation,
            )
        };
        let request_method = String::from_utf8_lossy(&req.Method()).into_owned();
        let request_headers = req.Headers(cx).sort_and_combine();
        let meta = match capture_response_meta(
            cx,
            request_url,
            request_method,
            request_headers,
            request_reload_navigation,
            request_history_navigation,
            response,
        ) {
            Ok(meta) => meta,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };

        let op_id = self.allocate_op_id();
        self.pending_promises
            .borrow_mut()
            .push((op_id, promise.to_traced()));

        if let Some(stream) = response.body() {
            let reader = match stream.acquire_default_reader(cx) {
                Ok(r) => r,
                Err(err) => {
                    if let Some(p) = self.take_pending_promise(cx, op_id) {
                        p.reject_error(cx, err);
                    }
                    return promise;
                },
            };
            let trusted_ok = Trusted::new(self);
            let trusted_err = Trusted::new(self);
            reader.read_all_bytes(
                cx,
                Rc::new(move |cx, bytes| {
                    let entry = meta.clone().into_entry(bytes.to_vec());
                    trusted_ok.root().finish_put(cx, op_id, vec![entry]);
                }),
                Rc::new(move |cx, err_val| {
                    if let Some(p) = trusted_err.root().take_pending_promise(cx, op_id) {
                        p.reject(cx, err_val);
                    }
                }),
            );
        } else {
            self.finish_put(cx, op_id, vec![meta.into_entry(Vec::new())]);
        }

        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-delete>
    fn Delete(
        &self,
        cx: &mut JSContext,
        request: RequestOrUSVString,
        options: &CacheQueryOptions,
    ) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);

        let req = match Request::from_request_or_usv_string(cx, &global, request) {
            Ok(req) => req,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };

        if req.request().method != HttpMethod::GET && !options.ignoreMethod {
            promise.resolve_native(cx, &false);
            return promise;
        }

        let op_id = self.allocate_op_id();
        let callback = self.get_or_setup_callback();
        let request_url = req.request().current_url().into_string();
        let request_method = String::from_utf8_lossy(&req.Method()).into_owned();
        let request_headers = req.Headers(cx).sort_and_combine();

        self.pending_promises
            .borrow_mut()
            .push((op_id, promise.to_traced()));

        if global
            .storage_threads()
            .send(CacheStorageThreadMessage::Delete {
                op_id,
                cache_name: self.name.to_string(),
                cache_id: self.cache_id,
                request_url,
                request_method,
                request_headers,
                query: query_params_from_options(options),
                callback,
                origin: global.origin().immutable().clone(),
            })
            .is_err()
        {
            if let Some(p) = self.take_pending_promise(cx, op_id) {
                p.reject_error(
                    cx,
                    Error::Operation(Some("Could not run the parallel steps.".to_string())),
                );
            }
        }

        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-cache-keys>
    fn Keys(
        &self,
        cx: &mut JSContext,
        request: Option<RequestOrUSVString>,
        options: &CacheQueryOptions,
    ) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);

        let (request_url, request_method, request_headers) = match request {
            Some(input) => {
                let req = match Request::from_request_or_usv_string(cx, &global, input) {
                    Ok(req) => req,
                    Err(err) => {
                        promise.reject_error(cx, err);
                        return promise;
                    },
                };
                if req.request().method != HttpMethod::GET && !options.ignoreMethod {
                    let empty: Vec<DomRoot<Request>> = Vec::new();
                    promise.resolve_native(cx, &empty);
                    return promise;
                }
                (
                    Some(req.request().current_url().into_string()),
                    String::from_utf8_lossy(&req.Method()).into_owned(),
                    req.Headers(cx).sort_and_combine(),
                )
            },
            None => (None, "GET".to_owned(), Vec::new()),
        };

        let op_id = self.allocate_op_id();
        let callback = self.get_or_setup_callback();
        self.pending_promises
            .borrow_mut()
            .push((op_id, promise.to_traced()));

        if global
            .storage_threads()
            .send(CacheStorageThreadMessage::Keys {
                op_id,
                cache_name: self.name.to_string(),
                cache_id: self.cache_id,
                request_url,
                request_method,
                request_headers,
                query: query_params_from_options(options),
                callback,
                origin: global.origin().immutable().clone(),
            })
            .is_err()
        {
            if let Some(p) = self.take_pending_promise(cx, op_id) {
                p.reject_error(
                    cx,
                    Error::Operation(Some("Could not run the parallel steps.".to_string())),
                );
            }
        }

        promise
    }
}
