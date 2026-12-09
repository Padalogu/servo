/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::codegen::GenericBindings::FederatedCredentialBinding::FederatedCredentialInit;
use script_bindings::domstring::TracedDOMString;
use script_bindings::error::Fallible;
use script_bindings::reflector::reflect_dom_object_with_proto;
use script_bindings::str::{DOMString, USVString};

use crate::dom::bindings::codegen::Bindings::FederatedCredentialBinding::FederatedCredentialMethods;
use crate::dom::bindings::codegen::DomTypeHolder::DomTypeHolder;
use crate::dom::bindings::root::DomRoot;
use crate::dom::credentialmanagement::credential::Credential;
use crate::dom::globalscope::GlobalScope;
use crate::dom::window::Window;

#[dom_struct]
pub(crate) struct FederatedCredential {
    credential: Credential,
    provider: USVString,
    protocol: Option<TracedDOMString>,
    name: USVString,
    icon_url: USVString,
}

impl FederatedCredential {
    fn new_inherited(
        id: USVString,
        provider: USVString,
        protocol: Option<DOMString>,
        name: USVString,
        icon_url: USVString,
    ) -> FederatedCredential {
        FederatedCredential {
            credential: Credential::new_inherited(id, DOMString::from_static("federated")),
            provider,
            protocol: protocol.map(DOMString::traced),
            name,
            icon_url,
        }
    }

    pub(crate) fn new_with_proto(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        data: &FederatedCredentialInit,
    ) -> DomRoot<FederatedCredential> {
        reflect_dom_object_with_proto(
            cx,
            Box::new(FederatedCredential::new_inherited(
                data.parent.id.clone(),
                data.provider.clone(),
                data.protocol.clone(),
                data.name.clone(),
                data.iconURL.clone(),
            )),
            global,
            proto,
        )
    }
}

impl FederatedCredentialMethods<DomTypeHolder> for FederatedCredential {
    /// <https://www.w3.org/TR/credential-management-1/#dom-federatedcredential-provider>
    fn Provider(&self) -> USVString {
        self.provider.clone()
    }

    /// <https://www.w3.org/TR/credential-management-1/#dom-federatedcredential-protocol>
    fn GetProtocol(&self) -> Option<DOMString> {
        self.protocol.clone().map(TracedDOMString::root)
    }

    /// <https://www.w3.org/TR/credential-management-1/#dom-credentialuserdata-name>
    fn Name(&self) -> USVString {
        self.name.clone()
    }

    /// <https://www.w3.org/TR/credential-management-1/#dom-credentialuserdata-iconurl>
    fn IconURL(&self) -> USVString {
        self.icon_url.clone()
    }

    /// <https://www.w3.org/TR/credential-management-1/#dom-federatedcredential-federatedcredential>
    fn Constructor(
        cx: &mut JSContext,
        global: &Window,
        proto: Option<HandleObject>,
        data: &FederatedCredentialInit,
    ) -> Fallible<DomRoot<FederatedCredential>> {
        Ok(Self::new_with_proto(
            cx,
            global.as_global_scope(),
            proto,
            data,
        ))
    }
}
