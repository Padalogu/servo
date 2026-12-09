/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::typedarray::{ArrayBufferU8, HeapArrayBuffer};
use script_bindings::buffer_source::HeapBufferSource;
use script_bindings::reflector::reflect_dom_object;
use script_bindings::trace::RootedTraceableBox;

use crate::dom::bindings::codegen::Bindings::PublicKeyCredentialBinding::AuthenticatorAssertionResponseMethods;
use crate::dom::bindings::codegen::DomTypeHolder::DomTypeHolder;
use crate::dom::bindings::root::DomRoot;
use crate::dom::credentialmanagement::authenticatorresponse::{
    AuthenticatorResponse, array_buffer_bytes,
};
use crate::dom::globalscope::GlobalScope;

/// <https://w3c.github.io/webauthn/#authenticatorassertionresponse>
#[dom_struct]
pub(crate) struct AuthenticatorAssertionResponse {
    authenticator_response: AuthenticatorResponse,
    #[ignore_malloc_size_of = "mozjs"]
    authenticator_data: HeapBufferSource<ArrayBufferU8>,
    #[ignore_malloc_size_of = "mozjs"]
    signature: HeapBufferSource<ArrayBufferU8>,
    #[ignore_malloc_size_of = "mozjs"]
    user_handle: HeapBufferSource<ArrayBufferU8>,
}

impl AuthenticatorAssertionResponse {
    pub(crate) fn new_inherited(
        client_data_json: HeapBufferSource<ArrayBufferU8>,
        authenticator_data: HeapBufferSource<ArrayBufferU8>,
        signature: HeapBufferSource<ArrayBufferU8>,
        user_handle: HeapBufferSource<ArrayBufferU8>,
    ) -> AuthenticatorAssertionResponse {
        AuthenticatorAssertionResponse {
            authenticator_response: AuthenticatorResponse::new_inherited(client_data_json),
            authenticator_data,
            signature,
            user_handle,
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        client_data_json: HeapBufferSource<ArrayBufferU8>,
        authenticator_data: HeapBufferSource<ArrayBufferU8>,
        signature: HeapBufferSource<ArrayBufferU8>,
        user_handle: HeapBufferSource<ArrayBufferU8>,
    ) -> DomRoot<AuthenticatorAssertionResponse> {
        reflect_dom_object(
            cx,
            Box::new(AuthenticatorAssertionResponse::new_inherited(
                client_data_json,
                authenticator_data,
                signature,
                user_handle,
            )),
            global,
        )
    }

    pub(crate) fn authenticator_data_bytes(&self) -> Vec<u8> {
        array_buffer_bytes(&self.authenticator_data).unwrap_or_default()
    }

    pub(crate) fn signature_bytes(&self) -> Vec<u8> {
        array_buffer_bytes(&self.signature).unwrap_or_default()
    }

    pub(crate) fn user_handle_bytes(&self) -> Option<Vec<u8>> {
        array_buffer_bytes(&self.user_handle)
    }
}

impl AuthenticatorAssertionResponseMethods<DomTypeHolder> for AuthenticatorAssertionResponse {
    /// <https://w3c.github.io/webauthn/#dom-authenticatorassertionresponse-authenticatordata>
    fn AuthenticatorData(&self) -> RootedTraceableBox<HeapArrayBuffer> {
        self.authenticator_data
            .get_typed_array()
            .expect("authenticatorData ArrayBuffer must be initialized")
    }

    /// <https://w3c.github.io/webauthn/#dom-authenticatorassertionresponse-signature>
    fn Signature(&self) -> RootedTraceableBox<HeapArrayBuffer> {
        self.signature
            .get_typed_array()
            .expect("signature ArrayBuffer must be initialized")
    }

    /// <https://w3c.github.io/webauthn/#dom-authenticatorassertionresponse-userhandle>
    fn GetUserHandle(&self) -> Option<RootedTraceableBox<HeapArrayBuffer>> {
        if self.user_handle.is_initialized() {
            self.user_handle.get_typed_array().ok()
        } else {
            None
        }
    }
}
