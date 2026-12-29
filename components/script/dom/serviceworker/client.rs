/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::jsapi::JSObject;
use js::rust::{CustomAutoRooterGuard, HandleValue};
use script_bindings::error::ErrorResult;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::DomRoot;
use servo_base::generic_channel::GenericSender;
use servo_base::id::{PipelineId, ServiceWorkerId};
use servo_constellation_traits::{
    ServiceWorkerClientFrameType, ServiceWorkerClientInfo, ServiceWorkerMsg,
};
use servo_url::ServoUrl;

use crate::dom::bindings::codegen::Bindings::ClientBinding::{ClientMethods, FrameType};
use crate::dom::bindings::codegen::Bindings::MessagePortBinding::StructuredSerializeOptions;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::str::{DOMString, USVString};
use crate::dom::bindings::structuredclone;
use crate::dom::globalscope::GlobalScope;

#[dom_struct]
pub(crate) struct Client {
    reflector_: Reflector,

    /// <https://w3c.github.io/ServiceWorker/#dfn-service-worker-client-service-worker-client>
    /// Note: client concept implemented via messaging with the service worker manager.
    #[no_trace]
    swmanager_sender: GenericSender<ServiceWorkerMsg>,

    #[no_trace]
    target_pipeline_id: PipelineId,

    client_id: String,

    #[no_trace]
    url: ServoUrl,

    /// <https://w3c.github.io/ServiceWorker/#dfn-service-worker-client-frame-type>
    frame_type: FrameType,

    #[no_trace]
    worker_id: ServiceWorkerId,

    #[no_trace]
    scope_url: ServoUrl,
}

impl Client {
    pub(crate) fn frame_type_from_constellation(
        frame_type: ServiceWorkerClientFrameType,
    ) -> FrameType {
        match frame_type {
            ServiceWorkerClientFrameType::Auxiliary => FrameType::Auxiliary,
            ServiceWorkerClientFrameType::TopLevel => FrameType::Top_level,
            ServiceWorkerClientFrameType::Nested => FrameType::Nested,
            ServiceWorkerClientFrameType::None => FrameType::None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_inherited(
        swmanager_sender: GenericSender<ServiceWorkerMsg>,
        target_pipeline_id: PipelineId,
        client_id: String,
        url: ServoUrl,
        frame_type: FrameType,
        worker_id: ServiceWorkerId,
        scope_url: ServoUrl,
    ) -> Client {
        Client {
            reflector_: Reflector::new(),
            swmanager_sender,
            target_pipeline_id,
            client_id,
            url,
            frame_type,
            worker_id,
            scope_url,
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        swmanager_sender: GenericSender<ServiceWorkerMsg>,
        target_pipeline_id: PipelineId,
        client_id: String,
        url: ServoUrl,
        frame_type: FrameType,
        worker_id: ServiceWorkerId,
        scope_url: ServoUrl,
    ) -> DomRoot<Client> {
        reflect_dom_object(
            cx,
            Box::new(Client::new_inherited(
                swmanager_sender,
                target_pipeline_id,
                client_id,
                url,
                frame_type,
                worker_id,
                scope_url,
            )),
            global,
        )
    }

    pub(crate) fn from_info(
        cx: &mut JSContext,
        global: &GlobalScope,
        swmanager_sender: GenericSender<ServiceWorkerMsg>,
        info: &ServiceWorkerClientInfo,
        worker_id: ServiceWorkerId,
        scope_url: ServoUrl,
    ) -> DomRoot<Client> {
        Client::new(
            cx,
            global,
            swmanager_sender,
            info.pipeline_id,
            info.id.clone(),
            info.url.clone(),
            Client::frame_type_from_constellation(info.frame_type),
            worker_id,
            scope_url,
        )
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-client-postmessage-message-options>
    fn post_message_impl(
        &self,
        cx: &mut JSContext,
        message: HandleValue,
        transfer: CustomAutoRooterGuard<Vec<*mut JSObject>>,
    ) -> ErrorResult {
        // Step 1: Let contextObject be this.
        // Step 2: Let sourceSettings be the contextObject’s relevant settings object.
        let global = self.reflector_.global();

        // Step 4.5.1: Let origin be sourceSettings’s origin.
        let origin = global.origin();

        let data = structuredclone::write(cx, message, Some(transfer))?;
        self.swmanager_sender
            .send(ServiceWorkerMsg::PostMessageToClient {
                target_pipeline_id: self.target_pipeline_id,
                data,
                source: self.worker_id,
                scope_url: self.scope_url.clone(),
                origin: origin.immutable().clone(),
            })
            .map_err(|_| {
                Error::Type(c"Failed to send message to service worker manager".to_owned())
            })
    }
}

impl ClientMethods<crate::DomTypeHolder> for Client {
    /// <https://w3c.github.io/ServiceWorker/#dom-client-postmessage>
    fn PostMessage(
        &self,
        cx: &mut JSContext,
        message: HandleValue,
        transfer: CustomAutoRooterGuard<Vec<*mut JSObject>>,
    ) -> ErrorResult {
        self.post_message_impl(cx, message, transfer)
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-client-postmessage-message-options>
    fn PostMessage_(
        &self,
        cx: &mut JSContext,
        message: HandleValue,
        options: &StructuredSerializeOptions,
    ) -> ErrorResult {
        auto_root!(&in(cx) let guard =
            options
                .transfer
                .iter()
                .map(|js| js.get())
                .collect::<Vec<_>>());
        self.post_message_impl(cx, message, guard)
    }

    /// <https://w3c.github.io/ServiceWorker/#client-url-attribute>
    fn Url(&self) -> USVString {
        USVString(self.url.as_str().to_owned())
    }

    /// <https://w3c.github.io/ServiceWorker/#client-frametype>
    fn FrameType(&self) -> FrameType {
        self.frame_type
    }

    /// <https://w3c.github.io/ServiceWorker/#client-id>
    fn Id(&self) -> DOMString {
        self.client_id.clone().into()
    }
}
