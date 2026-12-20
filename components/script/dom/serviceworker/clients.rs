/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::DomRoot;
use servo_base::generic_channel::GenericSender;
use servo_base::id::ServiceWorkerId;
use servo_constellation_traits::ServiceWorkerMsg;
use servo_url::ServoUrl;

use crate::dom::bindings::codegen::Bindings::ClientsBinding::{
    ClientQueryOptions, ClientsMethods,
};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::str::DOMString;
use crate::dom::client::Client;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise};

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
}

impl ClientsMethods<crate::DomTypeHolder> for Clients {
    /// <https://w3c.github.io/ServiceWorker/#clients-get>
    fn Get(&self, cx: &mut JSContext, _id: DOMString) -> RootedPromise {
        let promise = Promise::new(cx, &self.global());
        promise.resolve_native(cx, &());
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#clients-matchall>
    fn MatchAll(&self, cx: &mut JSContext, _options: &ClientQueryOptions) -> RootedPromise {
        let promise = Promise::new(cx, &self.global());
        let clients: Vec<DomRoot<Client>> = Vec::new();
        promise.resolve_native(cx, &clients);
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#clients-claim>
    fn Claim(&self, cx: &mut JSContext) -> RootedPromise {
        let promise = Promise::new(cx, &self.global());
        let _ = self.swmanager_sender.send(ServiceWorkerMsg::ClaimClients {
            scope_url: self.scope_url.clone(),
            worker_id: self.worker_id,
        });
        promise.resolve_native(cx, &());
        promise
    }
}
