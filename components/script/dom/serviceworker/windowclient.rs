/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::codegen::GenericBindings::WindowClientBinding::WindowClientMethods;
use script_bindings::reflector::reflect_dom_object;
use script_bindings::root::DomRoot;
use script_bindings::str::USVString;
use servo_base::generic_channel::GenericSender;
use servo_base::id::ServiceWorkerId;
use servo_constellation_traits::{ServiceWorkerClientInfo, ServiceWorkerMsg};
use servo_url::ServoUrl;

use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::client::Client;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise};

#[dom_struct]
pub(crate) struct WindowClient {
    client: Client,
    visible: bool,
    focused: bool,
}

impl WindowClient {
    pub(crate) fn from_info(
        cx: &mut JSContext,
        global: &GlobalScope,
        swmanager_sender: GenericSender<ServiceWorkerMsg>,
        info: &ServiceWorkerClientInfo,
        worker_id: ServiceWorkerId,
        scope_url: ServoUrl,
    ) -> DomRoot<WindowClient> {
        reflect_dom_object(
            cx,
            Box::new(WindowClient {
                client: Client::new_inherited(
                    swmanager_sender,
                    info.pipeline_id,
                    info.id.clone(),
                    info.url.clone(),
                    Client::frame_type_from_constellation(info.frame_type),
                    worker_id,
                    scope_url,
                ),
                visible: info.visible,
                focused: info.focused,
            }),
            global,
        )
    }
}

impl WindowClientMethods<crate::DomTypeHolder> for WindowClient {
    /// <https://w3c.github.io/ServiceWorker/#dom-windowclient-focus>
    fn Focus(&self, cx: &mut JSContext) -> RootedPromise {
        // TODO: Implement
        Promise::new(cx, &self.global())
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-windowclient-navigate>
    fn Navigate(&self, cx: &mut JSContext, _url: USVString) -> RootedPromise {
        // TODO: Implement
        Promise::new(cx, &self.global())
    }
}
