/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, RefCell};

use dom_struct::dom_struct;
use http::Method as HttpMethod;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::DomRoot;
use servo_base::generic_channel::{GenericCallback, GenericSend};
use servo_url::ImmutableOrigin;
use storage_traits::cache_storage::{
    CacheQueryParams, CacheStorageThreadMessage, CacheStorageThreadResponse,
};
use storage_traits::client_storage::{StorageIdentifier, StorageProxyMap, StorageType};

use crate::dom::bindings::codegen::Bindings::CacheStorageBinding::CacheStorageMethods;
use crate::dom::bindings::codegen::Bindings::RequestBinding::RequestMethods;
use crate::dom::bindings::codegen::GenericBindings::CacheStorageBinding::MultiCacheQueryOptions;
use crate::dom::bindings::codegen::UnionTypes::RequestOrUSVString;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::str::DOMString;
use crate::dom::fetch::request::Request;
use crate::dom::fetch::response::Response;
use crate::dom::globalscope::GlobalScope;
use crate::dom::serviceworker::cache::Cache;
use crate::dom::{Promise, RootedPromise, TracedPromise};

/// <https://w3c.github.io/ServiceWorker/#cachestorage>
#[dom_struct]
pub(crate) struct CacheStorage {
    reflector_: Reflector,

    #[no_trace]
    callback: RefCell<Option<GenericCallback<CacheStorageThreadResponse>>>,

    next_op_id: Cell<u64>,

    pending_promises: RefCell<Vec<(u64, TracedPromise)>>,
}

impl CacheStorage {
    fn new_inherited() -> CacheStorage {
        CacheStorage {
            reflector_: Reflector::new(),
            callback: Default::default(),
            next_op_id: Cell::new(1),
            pending_promises: Default::default(),
        }
    }

    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<CacheStorage> {
        reflect_dom_object(cx, Box::new(CacheStorage::new_inherited()), global)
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
    fn get_or_setup_callback(&self) -> GenericCallback<CacheStorageThreadResponse> {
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
                    error!("Error in CacheStorage callback {:?}.", err);
                    None
                },
            };
            task_source.queue(task!(set_request_result_to_database: move |cx| {
                let cache_storage = response_listener.root();
                cache_storage.handle_response(cx, response)
            }));
        })
        .expect("Could not create CacheStorage callback");

        *self.callback.borrow_mut() = Some(callback.clone());

        callback
    }

    fn handle_response(&self, cx: &mut JSContext, response: Option<CacheStorageThreadResponse>) {
        let response = match response {
            Some(response) => response,
            None => {
                let pending: Vec<_> = self.pending_promises.borrow_mut().drain(..).collect();
                for (_, traced) in pending {
                    traced.root(cx).reject_error(
                        cx,
                        Error::Operation(Some("No response from CacheStorage backend.".to_string())),
                    );
                }
                return;
            },
        };
        match response {
            CacheStorageThreadResponse::HasCacheResult { op_id, result } => {
                let Some(promise) = self.take_pending_promise(cx, op_id) else {
                    debug_assert!(false, "No pending promise for HasCacheResult op_id={op_id}.");
                    return;
                };
                match result {
                    Ok(has_cache) => promise.resolve_native(cx, &has_cache),
                    Err(err) => promise.reject_error(cx, Error::Operation(Some(err))),
                }
            },
            CacheStorageThreadResponse::OpenCacheResult {
                op_id,
                result,
                cache_name,
                cache_id,
            } => {
                let Some(promise) = self.take_pending_promise(cx, op_id) else {
                    debug_assert!(false, "No pending promise for OpenCacheResult op_id={op_id}.");
                    return;
                };
                if let Err(err) = result {
                    promise.reject_error(cx, Error::Operation(Some(err)));
                    return;
                }
                let cache = Cache::new(cx, &self.global(), DOMString::from(cache_name), cache_id);
                promise.resolve_native(cx, &cache);
            },
            CacheStorageThreadResponse::StorageKeysResult { op_id, result } => {
                let Some(promise) = self.take_pending_promise(cx, op_id) else {
                    debug_assert!(
                        false,
                        "No pending promise for StorageKeysResult op_id={op_id}."
                    );
                    return;
                };
                match result {
                    Ok(names) => {
                        let dom_names: Vec<DOMString> =
                            names.into_iter().map(DOMString::from).collect();
                        promise.resolve_native(cx, &dom_names);
                    },
                    Err(err) => promise.reject_error(cx, Error::Operation(Some(err))),
                }
            },
            CacheStorageThreadResponse::MatchResult { op_id, result } => {
                let Some(promise) = self.take_pending_promise(cx, op_id) else {
                    debug_assert!(false, "No pending promise for MatchResult op_id={op_id}.");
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
                    Err(err) => promise.reject_error(cx, Error::Operation(Some(err))),
                }
            },
            CacheStorageThreadResponse::DeleteCacheResult { op_id, result } => {
                let Some(promise) = self.take_pending_promise(cx, op_id) else {
                    debug_assert!(
                        false,
                        "No pending promise for DeleteCacheResult op_id={op_id}."
                    );
                    return;
                };
                match result {
                    Ok(deleted) => promise.resolve_native(cx, &deleted),
                    Err(err) => promise.reject_error(cx, Error::Operation(Some(err))),
                }
            },
            CacheStorageThreadResponse::MatchAllResult { .. } |
            CacheStorageThreadResponse::PutResult { .. } |
            CacheStorageThreadResponse::DeleteResult { .. } |
            CacheStorageThreadResponse::KeysResult { .. } => debug_assert!(
                false,
                "Unexpected Cache-level response in CacheStorage handle_response."
            ),
        }
    }
}

/// <https://w3c.github.io/ServiceWorker/#relevant-name-to-cache-map>
fn relevant_name_to_cache_map(
    global: &GlobalScope,
    origin: ImmutableOrigin,
) -> Result<StorageProxyMap, Error> {
    let handle = global.storage_threads().client_storage_handle();
    let message = handle
        .obtain_a_storage_bottle_map(
            StorageType::Local,
            global.webview_id(),
            StorageIdentifier::Caches,
            origin,
        )
        .recv();
    let Ok(response) = message else {
        return Err(Error::Operation(Some(
            "Could not obtain a local storage bottle map.".to_string(),
        )));
    };
    let Ok(proxy_map) = response else {
        return Err(Error::Operation(Some(
            "Could not obtain a local storage bottle map.".to_string(),
        )));
    };
    Ok(proxy_map)
}

fn ensure_tuple_origin(global: &GlobalScope) -> Result<ImmutableOrigin, Error> {
    let origin = global.origin().immutable().clone();
    if !origin.is_tuple() {
        return Err(Error::Security(None));
    }
    Ok(origin)
}

impl CacheStorageMethods<crate::DomTypeHolder> for CacheStorage {
    /// <https://w3c.github.io/ServiceWorker/#dom-cachestorage-match>
    fn Match(
        &self,
        cx: &mut JSContext,
        request: RequestOrUSVString,
        options: &MultiCacheQueryOptions,
    ) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);

        let origin = match ensure_tuple_origin(&global) {
            Ok(origin) => origin,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };

        let req = match Request::from_request_or_usv_string(cx, &global, request) {
            Ok(req) => req,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };

        if req.request().method != HttpMethod::GET && !options.parent.ignoreMethod {
            promise.resolve_native(cx, &());
            return promise;
        }

        let op_id = self.allocate_op_id();
        let callback = self.get_or_setup_callback();
        let query = CacheQueryParams {
            ignore_search: options.parent.ignoreSearch,
            ignore_method: options.parent.ignoreMethod,
            ignore_vary: options.parent.ignoreVary,
        };
        let request_url = req.request().current_url().into_string();
        let request_method = String::from_utf8_lossy(&req.Method()).into_owned();
        let request_headers = req.Headers(cx).sort_and_combine();

        self.pending_promises
            .borrow_mut()
            .push((op_id, promise.to_traced()));

        if global
            .storage_threads()
            .send(CacheStorageThreadMessage::StorageMatch {
                op_id,
                request_url,
                request_method,
                request_headers,
                query,
                cache_name: options.cacheName.as_ref().map(|s| s.to_string()),
                callback,
                origin,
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

    /// <https://w3c.github.io/ServiceWorker/#cache-storage-has>
    fn Has(&self, cx: &mut JSContext, cache_name: DOMString) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);

        let origin = match ensure_tuple_origin(&global) {
            Ok(origin) => origin,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };

        let callback = self.get_or_setup_callback();
        let proxy_map = match relevant_name_to_cache_map(&global, origin.clone()) {
            Ok(proxy_map) => proxy_map,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };
        let op_id = self.allocate_op_id();
        self.pending_promises
            .borrow_mut()
            .push((op_id, promise.to_traced()));

        if global
            .storage_threads()
            .send(CacheStorageThreadMessage::HasCache {
                op_id,
                cache_name: cache_name.to_string(),
                callback,
                proxy: proxy_map,
                origin,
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

    /// <https://w3c.github.io/ServiceWorker/#dom-cachestorage-open>
    fn Open(&self, cx: &mut JSContext, cache_name: DOMString) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);

        let origin = match ensure_tuple_origin(&global) {
            Ok(origin) => origin,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };

        let callback = self.get_or_setup_callback();
        let proxy_map = match relevant_name_to_cache_map(&global, origin.clone()) {
            Ok(proxy_map) => proxy_map,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };
        let op_id = self.allocate_op_id();
        self.pending_promises
            .borrow_mut()
            .push((op_id, promise.to_traced()));

        if global
            .storage_threads()
            .send(CacheStorageThreadMessage::OpenCache {
                op_id,
                cache_name: cache_name.to_string(),
                callback,
                proxy: proxy_map,
                origin,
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

    /// <https://w3c.github.io/ServiceWorker/#dom-cachestorage-delete>
    fn Delete(&self, cx: &mut JSContext, cache_name: DOMString) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);

        let origin = match ensure_tuple_origin(&global) {
            Ok(origin) => origin,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };

        let callback = self.get_or_setup_callback();
        let proxy_map = match relevant_name_to_cache_map(&global, origin.clone()) {
            Ok(proxy_map) => proxy_map,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };
        let op_id = self.allocate_op_id();
        self.pending_promises
            .borrow_mut()
            .push((op_id, promise.to_traced()));

        if global
            .storage_threads()
            .send(CacheStorageThreadMessage::DeleteCache {
                op_id,
                cache_name: cache_name.to_string(),
                callback,
                proxy: proxy_map,
                origin,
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

    /// <https://w3c.github.io/ServiceWorker/#dom-cachestorage-keys>
    fn Keys(&self, cx: &mut JSContext) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);

        let origin = match ensure_tuple_origin(&global) {
            Ok(origin) => origin,
            Err(err) => {
                promise.reject_error(cx, err);
                return promise;
            },
        };

        let callback = self.get_or_setup_callback();
        let op_id = self.allocate_op_id();
        self.pending_promises
            .borrow_mut()
            .push((op_id, promise.to_traced()));

        if global
            .storage_threads()
            .send(CacheStorageThreadMessage::StorageKeys {
                op_id,
                callback,
                origin,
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
