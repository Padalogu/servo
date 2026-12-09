/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::typedarray::{ArrayBufferU8, HeapArrayBuffer};
use script_bindings::buffer_source::HeapBufferSource;
use script_bindings::domstring::TracedDOMString;
use script_bindings::reflector::reflect_dom_object;
use script_bindings::str::DOMString;
use script_bindings::trace::RootedTraceableBox;

use crate::dom::bindings::codegen::Bindings::PublicKeyCredentialBinding::AuthenticatorAttestationResponseMethods;
use crate::dom::bindings::codegen::DomTypeHolder::DomTypeHolder;
use crate::dom::bindings::root::DomRoot;
use crate::dom::credentialmanagement::authenticatorresponse::{
    AuthenticatorResponse, array_buffer_bytes,
};
use crate::dom::globalscope::GlobalScope;

/// <https://w3c.github.io/webauthn/#authenticatorattestationresponse>
#[dom_struct]
pub(crate) struct AuthenticatorAttestationResponse {
    authenticator_response: AuthenticatorResponse,
    #[ignore_malloc_size_of = "mozjs"]
    attestation_object: HeapBufferSource<ArrayBufferU8>,
    #[ignore_malloc_size_of = "mozjs"]
    authenticator_data: HeapBufferSource<ArrayBufferU8>,
    #[ignore_malloc_size_of = "mozjs"]
    public_key: HeapBufferSource<ArrayBufferU8>,
    public_key_algorithm: i32,
    transports: Vec<TracedDOMString>,
}

impl AuthenticatorAttestationResponse {
    pub(crate) fn new_inherited(
        client_data_json: HeapBufferSource<ArrayBufferU8>,
        attestation_object: HeapBufferSource<ArrayBufferU8>,
        authenticator_data: HeapBufferSource<ArrayBufferU8>,
        public_key: HeapBufferSource<ArrayBufferU8>,
        public_key_algorithm: i32,
        transports: Vec<DOMString>,
    ) -> AuthenticatorAttestationResponse {
        AuthenticatorAttestationResponse {
            authenticator_response: AuthenticatorResponse::new_inherited(client_data_json),
            attestation_object,
            authenticator_data,
            public_key,
            public_key_algorithm,
            transports: transports.into_iter().map(DOMString::traced).collect(),
        }
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        client_data_json: HeapBufferSource<ArrayBufferU8>,
        attestation_object: HeapBufferSource<ArrayBufferU8>,
        authenticator_data: HeapBufferSource<ArrayBufferU8>,
        public_key: HeapBufferSource<ArrayBufferU8>,
        public_key_algorithm: i32,
        transports: Vec<DOMString>,
    ) -> DomRoot<AuthenticatorAttestationResponse> {
        reflect_dom_object(
            cx,
            Box::new(AuthenticatorAttestationResponse::new_inherited(
                client_data_json,
                attestation_object,
                authenticator_data,
                public_key,
                public_key_algorithm,
                transports,
            )),
            global,
        )
    }

    pub(crate) fn attestation_object_bytes(&self) -> Vec<u8> {
        array_buffer_bytes(&self.attestation_object).unwrap_or_default()
    }

    pub(crate) fn authenticator_data_bytes(&self) -> Vec<u8> {
        array_buffer_bytes(&self.authenticator_data).unwrap_or_default()
    }

    pub(crate) fn public_key_bytes(&self) -> Option<Vec<u8>> {
        array_buffer_bytes(&self.public_key)
    }

    pub(crate) fn public_key_algorithm(&self) -> i32 {
        self.public_key_algorithm
    }

    pub(crate) fn transport_strings(&self) -> Vec<String> {
        self.transports
            .iter()
            .map(|t| t.clone().root().to_string())
            .collect()
    }
}

impl AuthenticatorAttestationResponseMethods<DomTypeHolder> for AuthenticatorAttestationResponse {
    /// <https://w3c.github.io/webauthn/#dom-authenticatorattestationresponse-attestationobject>
    fn AttestationObject(&self) -> RootedTraceableBox<HeapArrayBuffer> {
        self.attestation_object
            .get_typed_array()
            .expect("attestationObject ArrayBuffer must be initialized")
    }

    /// <https://w3c.github.io/webauthn/#dom-authenticatorattestationresponse-gettransports>
    fn GetTransports(&self) -> Vec<DOMString> {
        self.transports.iter().map(|t| t.clone().root()).collect()
    }

    /// <https://w3c.github.io/webauthn/#dom-authenticatorattestationresponse-getauthenticatordata>
    fn GetAuthenticatorData(&self) -> RootedTraceableBox<HeapArrayBuffer> {
        self.authenticator_data
            .get_typed_array()
            .expect("authenticatorData ArrayBuffer must be initialized")
    }

    /// <https://w3c.github.io/webauthn/#dom-authenticatorattestationresponse-getpublickey>
    fn GetPublicKey(&self) -> Option<RootedTraceableBox<HeapArrayBuffer>> {
        if self.public_key.is_initialized() {
            self.public_key.get_typed_array().ok()
        } else {
            None
        }
    }

    /// <https://w3c.github.io/webauthn/#dom-authenticatorattestationresponse-getpublickeyalgorithm>
    fn GetPublicKeyAlgorithm(&self) -> i32 {
        self.public_key_algorithm
    }
}
