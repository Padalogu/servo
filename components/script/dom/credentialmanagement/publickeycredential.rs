/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use dom_struct::dom_struct;
use embedder_traits::EmbedderMsg;
use js::context::JSContext;
use js::jsval::UndefinedValue;
use js::realm::CurrentRealm;
use js::rust::MutableHandleObject;
use js::rust::wrappers2::{JS_ClearPendingException, JS_NewPlainObject, JS_ParseJSON};
use js::typedarray::{ArrayBufferU8, HeapArrayBuffer};
use script_bindings::buffer_source::HeapBufferSource;
use script_bindings::domstring::TracedDOMString;
use script_bindings::inheritance::Castable;
use script_bindings::record::Record;
use script_bindings::reflector::reflect_dom_object;
use script_bindings::str::{DOMString, USVString};
use script_bindings::trace::RootedTraceableBox;
use serde_json::{Map, Value, json};
use servo_base::generic_channel::GenericCallback;

use crate::dom::bindings::codegen::Bindings::CredentialBinding::CredentialMethods;
use crate::dom::bindings::codegen::Bindings::PublicKeyCredentialBinding::{
    AuthenticationExtensionsClientOutputs, PublicKeyCredentialMethods,
};
use crate::dom::bindings::codegen::DomTypeHolder::DomTypeHolder;
use crate::dom::bindings::refcounted::TrustedPromise;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::credentialmanagement::authenticatorassertionresponse::AuthenticatorAssertionResponse;
use crate::dom::credentialmanagement::authenticatorattestationresponse::AuthenticatorAttestationResponse;
use crate::dom::credentialmanagement::authenticatorresponse::{
    AuthenticatorResponse, array_buffer_bytes,
};
use crate::dom::credentialmanagement::credential::Credential;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise};
use crate::dom::window::Window;

/// <https://w3c.github.io/webauthn/#publickeycredential>
#[dom_struct]
pub(crate) struct PublicKeyCredential {
    credential: Credential,
    #[ignore_malloc_size_of = "mozjs"]
    raw_id: HeapBufferSource<ArrayBufferU8>,
    response: Dom<AuthenticatorResponse>,
    authenticator_attachment: Option<TracedDOMString>,
}

impl PublicKeyCredential {
    pub(crate) fn new_inherited(
        id: USVString,
        raw_id: HeapBufferSource<ArrayBufferU8>,
        response: &AuthenticatorResponse,
        authenticator_attachment: Option<DOMString>,
    ) -> PublicKeyCredential {
        PublicKeyCredential {
            credential: Credential::new_inherited(id, DOMString::from_static("public-key")),
            raw_id,
            response: Dom::from_ref(response),
            authenticator_attachment: authenticator_attachment.map(DOMString::traced),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        id: USVString,
        raw_id: HeapBufferSource<ArrayBufferU8>,
        response: &AuthenticatorResponse,
        authenticator_attachment: Option<DOMString>,
    ) -> DomRoot<PublicKeyCredential> {
        reflect_dom_object(
            cx,
            Box::new(PublicKeyCredential::new_inherited(
                id,
                raw_id,
                response,
                authenticator_attachment,
            )),
            global,
        )
    }
}

impl PublicKeyCredentialMethods<DomTypeHolder> for PublicKeyCredential {
    /// <https://w3c.github.io/webauthn/#dom-publickeycredential-rawid>
    fn RawId(&self) -> RootedTraceableBox<HeapArrayBuffer> {
        self.raw_id
            .get_typed_array()
            .expect("rawId ArrayBuffer must be initialized")
    }

    /// <https://w3c.github.io/webauthn/#dom-publickeycredential-response>
    fn Response(&self) -> DomRoot<AuthenticatorResponse> {
        DomRoot::from_ref(&self.response)
    }

    /// <https://w3c.github.io/webauthn/#dom-publickeycredential-authenticatorattachment>
    fn GetAuthenticatorAttachment(&self) -> Option<DOMString> {
        self.authenticator_attachment
            .as_ref()
            .map(|attachment| attachment.clone().root())
    }

    /// <https://w3c.github.io/webauthn/#dom-publickeycredential-getclientextensionresults>
    fn GetClientExtensionResults(&self) -> AuthenticationExtensionsClientOutputs {
        AuthenticationExtensionsClientOutputs::empty()
    }

    /// <https://w3c.github.io/webauthn/#dom-publickeycredential-isuserverifyingplatformauthenticatoravailable>
    fn IsUserVerifyingPlatformAuthenticatorAvailable(
        cx: &mut CurrentRealm,
        global: &Window,
    ) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        let global_scope = global.as_global_scope();
        if !global_scope.is_secure_context() {
            promise.resolve_native(cx, &false);
            return promise;
        }
        let Some(webview_id) = global_scope.webview_id() else {
            promise.resolve_native(cx, &false);
            return promise;
        };

        let mut trusted_promise = Some(TrustedPromise::from(&promise));
        let task_source = global_scope
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let Ok(callback) = GenericCallback::new(move |result: Result<bool, _>| {
            let available = result.unwrap_or(false);
            let Some(trusted_promise) = trusted_promise.take() else {
                return;
            };
            task_source.queue(task!(webauthn_uvpaa_response: move |cx| {
                let promise = trusted_promise.root(cx);
                promise.resolve_native(cx, &available);
            }));
        }) else {
            promise.resolve_native(cx, &false);
            return promise;
        };

        global_scope.send_to_embedder(EmbedderMsg::WebAuthnIsUvpaa(webview_id, callback));
        promise
    }

    /// <https://w3c.github.io/webauthn/#dom-publickeycredential-isconditionalmediationavailable>
    fn IsConditionalMediationAvailable(cx: &mut CurrentRealm, _global: &Window) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        promise.resolve_native(cx, &false);
        promise
    }

    /// <https://w3c.github.io/webauthn/#dom-publickeycredential-getclientcapabilities>
    fn GetClientCapabilities(cx: &mut CurrentRealm, _global: &Window) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        let mut capabilities = Record::<DOMString, bool>::new();
        capabilities.insert(DOMString::from_static("conditionalCreate"), false);
        capabilities.insert(DOMString::from_static("conditionalGet"), false);
        capabilities.insert(DOMString::from_static("hybridTransport"), false);
        capabilities.insert(DOMString::from_static("passkeyPlatformAuthenticator"), false);
        capabilities.insert(
            DOMString::from_static("userVerifyingPlatformAuthenticator"),
            false,
        );
        promise.resolve_native(cx, &capabilities);
        promise
    }

    /// <https://w3c.github.io/webauthn/#dom-publickeycredential-tojson>
    #[expect(unsafe_code)]
    fn ToJSON(&self, cx: &mut JSContext, mut return_value: MutableHandleObject) {
        let raw_id_bytes = array_buffer_bytes(&self.raw_id).unwrap_or_default();
        let client_data_b64 = URL_SAFE_NO_PAD.encode(self.response.client_data_json_bytes());

        let response_json = if let Some(attestation) =
            self.response.downcast::<AuthenticatorAttestationResponse>()
        {
            let mut obj = Map::new();
            obj.insert("clientDataJSON".to_owned(), json!(client_data_b64));
            obj.insert(
                "attestationObject".to_owned(),
                json!(URL_SAFE_NO_PAD.encode(attestation.attestation_object_bytes())),
            );
            obj.insert(
                "authenticatorData".to_owned(),
                json!(URL_SAFE_NO_PAD.encode(attestation.authenticator_data_bytes())),
            );
            if let Some(pk) = attestation.public_key_bytes() {
                obj.insert("publicKey".to_owned(), json!(URL_SAFE_NO_PAD.encode(pk)));
                obj.insert(
                    "publicKeyAlgorithm".to_owned(),
                    json!(attestation.public_key_algorithm()),
                );
            }
            obj.insert("transports".to_owned(), json!(attestation.transport_strings()));
            Value::Object(obj)
        } else if let Some(assertion) = self.response.downcast::<AuthenticatorAssertionResponse>() {
            let mut obj = Map::new();
            obj.insert("clientDataJSON".to_owned(), json!(client_data_b64));
            obj.insert(
                "authenticatorData".to_owned(),
                json!(URL_SAFE_NO_PAD.encode(assertion.authenticator_data_bytes())),
            );
            obj.insert(
                "signature".to_owned(),
                json!(URL_SAFE_NO_PAD.encode(assertion.signature_bytes())),
            );
            if let Some(user_handle) = assertion.user_handle_bytes() {
                obj.insert(
                    "userHandle".to_owned(),
                    json!(URL_SAFE_NO_PAD.encode(user_handle)),
                );
            }
            Value::Object(obj)
        } else {
            json!({ "clientDataJSON": client_data_b64 })
        };

        let mut root = Map::new();
        root.insert("id".to_owned(), json!(self.credential.Id().0));
        root.insert(
            "rawId".to_owned(),
            json!(URL_SAFE_NO_PAD.encode(&raw_id_bytes)),
        );
        root.insert("type".to_owned(), json!("public-key"));
        if let Some(attachment) = &self.authenticator_attachment {
            root.insert(
                "authenticatorAttachment".to_owned(),
                json!(attachment.clone().root().to_string()),
            );
        }
        root.insert("clientExtensionResults".to_owned(), json!({}));
        root.insert("response".to_owned(), response_json);

        let json_utf16: Vec<u16> = Value::Object(root).to_string().encode_utf16().collect();
        rooted!(&in(cx) let mut rval = UndefinedValue());
        unsafe {
            if JS_ParseJSON(cx, json_utf16.as_ptr(), json_utf16.len() as u32, rval.handle_mut()) &&
                rval.is_object()
            {
                return_value.set(rval.to_object());
                return;
            }
            JS_ClearPendingException(cx);
            return_value.set(JS_NewPlainObject(cx));
        }
    }
}
