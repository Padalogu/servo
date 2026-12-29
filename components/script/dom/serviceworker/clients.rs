/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::DomRoot;
use servo_base::generic_channel::{GenericCallback, GenericSender};
use servo_base::id::ServiceWorkerId;
use servo_constellation_traits::{
    ServiceWorkerClientInfo, ServiceWorkerClientType, ServiceWorkerMsg,
};
use servo_url::ServoUrl;

use crate::dom::bindings::codegen::Bindings::ClientsBinding::{
    ClientQueryOptions, ClientType, ClientsMethods,
};
use crate::dom::bindings::error::Error;
use crate::dom::bindings::refcounted::{Trusted, TrustedPromise};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::str::DOMString;
use crate::dom::client::Client;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise};
use crate::dom::windowclient::WindowClient;

/// <https://w3c.github.io/ServiceWorker/#clients-interface>
#[dom_struct]
pub(crate) struct Clients {
    reflector_: Reflector,
    #[no_trace]
    swmanager_sender: GenericSender<ServiceWorkerMsg>,
    #[no_trace]
    scope_url: ServoUrl,
    #[no_trace]
    worker_id: ServiceWorkerId,
}

impl Clients {
    fn new_inherited(
        swmanager_sender: GenericSender<ServiceWorkerMsg>,
        scope_url: ServoUrl,
        worker_id: ServiceWorkerId,
    ) -> Clients {
        Clients {
            reflector_: Reflector::new(),
            swmanager_sender,
            scope_url,
            worker_id,
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        swmanager_sender: GenericSender<ServiceWorkerMsg>,
        scope_url: ServoUrl,
        worker_id: ServiceWorkerId,
    ) -> DomRoot<Clients> {
        reflect_dom_object(
            cx,
            Box::new(Clients::new_inherited(
                swmanager_sender,
                scope_url,
                worker_id,
            )),
            global,
        )
    }

    fn client_from_info(&self, cx: &mut JSContext, info: &ServiceWorkerClientInfo) -> DomRoot<Client> {
        let global = self.global();
        match info.client_type {
            ServiceWorkerClientType::Window => {
                let window_client = WindowClient::from_info(
                    cx,
                    &global,
                    self.swmanager_sender.clone(),
                    info,
                    self.worker_id,
                    self.scope_url.clone(),
                );
                DomRoot::upcast::<Client>(window_client)
            },
            _ => Client::from_info(
                cx,
                &global,
                self.swmanager_sender.clone(),
                info,
                self.worker_id,
                self.scope_url.clone(),
            ),
        }
    }
}

impl ClientsMethods<crate::DomTypeHolder> for Clients {
    /// <https://w3c.github.io/ServiceWorker/#clients-get>
    fn Get(&self, cx: &mut JSContext, id: DOMString) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);
        let this = Trusted::new(self);
        let mut trusted_promise = Some(TrustedPromise::from(&promise));
        let task_source = global
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let Ok(callback) = GenericCallback::new(move |msg: Result<Option<ServiceWorkerClientInfo>, _>| {
            let Some(trusted_promise) = trusted_promise.take() else {
                return;
            };
            let this = this.clone();
            let info = msg.ok().flatten();
            task_source.queue(task!(sw_clients_get: move |cx| {
                let clients = this.root();
                let promise = trusted_promise.root(cx);
                match info {
                    Some(info) => {
                        let client = clients.client_from_info(cx, &info);
                        promise.resolve_native(cx, &*client);
                    },
                    None => {
                        promise.resolve_native(cx, &());
                    },
                }
            }));
        }) else {
            promise.resolve_native(cx, &());
            return promise;
        };
        if self
            .swmanager_sender
            .send(ServiceWorkerMsg::GetClient {
                scope_url: self.scope_url.clone(),
                worker_id: self.worker_id,
                client_id: id.to_string(),
                callback,
            })
            .is_err()
        {
            promise.resolve_native(cx, &());
        }
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#clients-matchall>
    fn MatchAll(&self, cx: &mut JSContext, options: &ClientQueryOptions) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);
        let client_type = match options.type_ {
            ClientType::Window => ServiceWorkerClientType::Window,
            ClientType::Worker => ServiceWorkerClientType::Worker,
            ClientType::Sharedworker => ServiceWorkerClientType::SharedWorker,
            ClientType::All => ServiceWorkerClientType::All,
        };
        let this = Trusted::new(self);
        let mut trusted_promise = Some(TrustedPromise::from(&promise));
        let task_source = global
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let Ok(callback) = GenericCallback::new(move |msg: Result<Vec<ServiceWorkerClientInfo>, _>| {
            let Some(trusted_promise) = trusted_promise.take() else {
                return;
            };
            let this = this.clone();
            let infos = msg.unwrap_or_default();
            task_source.queue(task!(sw_clients_matchall: move |cx| {
                let clients_obj = this.root();
                let promise = trusted_promise.root(cx);
                let clients: Vec<DomRoot<Client>> = infos
                    .iter()
                    .map(|info| clients_obj.client_from_info(cx, info))
                    .collect();
                promise.resolve_native(cx, &clients);
            }));
        }) else {
            let clients: Vec<DomRoot<Client>> = Vec::new();
            promise.resolve_native(cx, &clients);
            return promise;
        };
        if self
            .swmanager_sender
            .send(ServiceWorkerMsg::MatchAllClients {
                scope_url: self.scope_url.clone(),
                worker_id: self.worker_id,
                include_uncontrolled: options.includeUncontrolled,
                client_type,
                callback,
            })
            .is_err()
        {
            let clients: Vec<DomRoot<Client>> = Vec::new();
            promise.resolve_native(cx, &clients);
        }
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#clients-claim>
    fn Claim(&self, cx: &mut JSContext) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);
        let mut trusted_promise = Some(TrustedPromise::from(&promise));
        let task_source = global
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let Ok(callback) = GenericCallback::new(move |msg: Result<bool, _>| {
            let Some(trusted_promise) = trusted_promise.take() else {
                return;
            };
            let ok = msg.unwrap_or(false);
            task_source.queue(task!(sw_clients_claim: move |cx| {
                let promise = trusted_promise.root(cx);
                if ok {
                    promise.resolve_native(cx, &());
                } else {
                    promise.reject_error(cx, Error::InvalidState(None));
                }
            }));
        }) else {
            promise.reject_error(cx, Error::InvalidState(None));
            return promise;
        };
        if self
            .swmanager_sender
            .send(ServiceWorkerMsg::ClaimClients {
                scope_url: self.scope_url.clone(),
                worker_id: self.worker_id,
                callback,
            })
            .is_err()
        {
            promise.reject_error(cx, Error::InvalidState(None));
        }
        promise
    }
}
