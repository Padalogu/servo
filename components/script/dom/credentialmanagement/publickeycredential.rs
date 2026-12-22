/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ffi::{CStr, CString};
use std::ptr;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use dom_struct::dom_struct;
use embedder_traits::EmbedderMsg;
use js::context::JSContext;
use js::conversions::ToJSValConvertible;
use js::jsapi::{JSObject, NewArrayObject1};
use js::jsval::{ObjectValue, UndefinedValue};
use js::realm::CurrentRealm;
use js::rust::{HandleObject, HandleValue, MutableHandleObject};
use js::rust::wrappers2::{JS_ClearPendingException, JS_NewPlainObject, JS_ParseJSON};
use js::typedarray::{ArrayBufferU8, HeapArrayBuffer};
use script_bindings::buffer_source::{HeapBufferSource, create_buffer_source};
use script_bindings::domstring::TracedDOMString;
use script_bindings::error::{Error, Fallible};
use script_bindings::inheritance::Castable;
use script_bindings::js::{JS_DefineProperty, PropertyFlags};
use script_bindings::record::Record;
use script_bindings::reflector::reflect_dom_object;
use script_bindings::str::{DOMString, USVString};
use script_bindings::trace::RootedTraceableBox;
use serde_json::{Map, Value, json};
use servo_base::generic_channel::GenericCallback;

use crate::dom::bindings::codegen::Bindings::CredentialBinding::CredentialMethods;
use crate::dom::bindings::codegen::Bindings::PublicKeyCredentialBinding::{
    AuthenticationExtensionsClientOutputs, PublicKeyCredentialCreationOptionsJSON,
    PublicKeyCredentialDescriptorJSON, PublicKeyCredentialMethods,
    PublicKeyCredentialRequestOptionsJSON,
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
    fn GetClientCapabilities(cx: &mut CurrentRealm, global: &Window) -> RootedPromise {
        fn build_capabilities(uvpaa: bool) -> Record<DOMString, bool> {
            let mut capabilities = Record::<DOMString, bool>::new();
            capabilities.insert(DOMString::from_static("conditionalCreate"), false);
            capabilities.insert(DOMString::from_static("conditionalGet"), false);
            capabilities.insert(DOMString::from_static("hybridTransport"), false);
            capabilities.insert(DOMString::from_static("passkeyPlatformAuthenticator"), uvpaa);
            capabilities.insert(DOMString::from_static("relatedOrigins"), false);
            capabilities.insert(DOMString::from_static("signalAllAcceptedCredentials"), false);
            capabilities.insert(DOMString::from_static("signalCurrentUserDetails"), false);
            capabilities.insert(DOMString::from_static("signalUnknownCredential"), false);
            capabilities.insert(
                DOMString::from_static("userVerifyingPlatformAuthenticator"),
                uvpaa,
            );
            capabilities
        }

        let promise = Promise::new_in_realm(cx);
        let global_scope = global.as_global_scope();
        if !global_scope.is_secure_context() {
            promise.resolve_native(cx, &build_capabilities(false));
            return promise;
        }
        let Some(webview_id) = global_scope.webview_id() else {
            promise.resolve_native(cx, &build_capabilities(false));
            return promise;
        };

        let mut trusted_promise = Some(TrustedPromise::from(&promise));
        let task_source = global_scope
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let Ok(callback) = GenericCallback::new(move |result: Result<bool, _>| {
            let uvpaa = result.unwrap_or(false);
            let Some(trusted_promise) = trusted_promise.take() else {
                return;
            };
            task_source.queue(task!(webauthn_client_capabilities_response: move |cx| {
                let promise = trusted_promise.root(cx);
                promise.resolve_native(cx, &build_capabilities(uvpaa));
            }));
        }) else {
            promise.resolve_native(cx, &build_capabilities(false));
            return promise;
        };

        global_scope.send_to_embedder(EmbedderMsg::WebAuthnIsUvpaa(webview_id, callback));
        promise
    }

    /// <https://w3c.github.io/webauthn/#sctn-parseCreationOptionsFromJSON>
    #[expect(unsafe_code)]
    fn ParseCreationOptionsFromJSON(
        cx: &mut JSContext,
        _global: &Window,
        options: &PublicKeyCredentialCreationOptionsJSON,
        mut return_value: MutableHandleObject,
    ) -> Fallible<()> {
        let challenge_bytes = decode_base64url(&options.challenge.0)?;
        let user_id_bytes = decode_base64url(&options.user.id.0)?;

        rooted!(&in(cx) let root = unsafe { JS_NewPlainObject(cx) });
        if root.get().is_null() {
            return Err(Error::JSFailed);
        }

        // rp
        rooted!(&in(cx) let rp_obj = unsafe { JS_NewPlainObject(cx) });
        if rp_obj.get().is_null() {
            return Err(Error::JSFailed);
        }
        define_string_prop(cx, rp_obj.handle(), c"name", &options.rp.parent.name)?;
        if let Some(ref id) = options.rp.id {
            define_string_prop(cx, rp_obj.handle(), c"id", id)?;
        }
        define_object_prop(cx, root.handle(), c"rp", rp_obj.get())?;

        // user
        rooted!(&in(cx) let user_obj = unsafe { JS_NewPlainObject(cx) });
        if user_obj.get().is_null() {
            return Err(Error::JSFailed);
        }
        define_array_buffer_prop(cx, user_obj.handle(), c"id", &user_id_bytes)?;
        define_string_prop(cx, user_obj.handle(), c"name", &options.user.name)?;
        define_string_prop(cx, user_obj.handle(), c"displayName", &options.user.displayName)?;
        define_object_prop(cx, root.handle(), c"user", user_obj.get())?;

        // challenge
        define_array_buffer_prop(cx, root.handle(), c"challenge", &challenge_bytes)?;

        // pubKeyCredParams
        rooted!(&in(cx) let params_arr = unsafe { NewArrayObject1(cx.raw_cx(), 0) });
        if params_arr.get().is_null() {
            return Err(Error::JSFailed);
        }
        for (idx, param) in options.pubKeyCredParams.iter().enumerate() {
            rooted!(&in(cx) let param_obj = unsafe { JS_NewPlainObject(cx) });
            if param_obj.get().is_null() {
                return Err(Error::JSFailed);
            }
            define_string_prop(cx, param_obj.handle(), c"type", &param.type_)?;
            define_jsval_prop(cx, param_obj.handle(), c"alg", &param.alg)?;
            define_index_object_prop(cx, params_arr.handle(), idx, param_obj.get())?;
        }
        define_object_prop(cx, root.handle(), c"pubKeyCredParams", params_arr.get())?;

        if let Some(timeout) = options.timeout {
            define_jsval_prop(cx, root.handle(), c"timeout", &timeout)?;
        }

        // excludeCredentials
        rooted!(&in(cx) let exclude_arr = build_descriptor_array(cx, &options.excludeCredentials)?);
        define_object_prop(cx, root.handle(), c"excludeCredentials", exclude_arr.get())?;

        if let Some(ref sel) = options.authenticatorSelection {
            rooted!(&in(cx) let sel_obj = unsafe { JS_NewPlainObject(cx) });
            if sel_obj.get().is_null() {
                return Err(Error::JSFailed);
            }
            if let Some(ref attachment) = sel.authenticatorAttachment {
                define_string_prop(cx, sel_obj.handle(), c"authenticatorAttachment", attachment)?;
            }
            if let Some(ref rk) = sel.residentKey {
                define_string_prop(cx, sel_obj.handle(), c"residentKey", rk)?;
            }
            define_jsval_prop(cx, sel_obj.handle(), c"requireResidentKey", &sel.requireResidentKey)?;
            define_string_prop(cx, sel_obj.handle(), c"userVerification", &sel.userVerification)?;
            define_object_prop(cx, root.handle(), c"authenticatorSelection", sel_obj.get())?;
        }

        define_jsval_prop(cx, root.handle(), c"hints", &options.hints)?;
        define_string_prop(cx, root.handle(), c"attestation", &options.attestation)?;
        define_jsval_prop(cx, root.handle(), c"attestationFormats", &options.attestationFormats)?;

        if let Some(ref ext) = options.extensions {
            define_object_prop(cx, root.handle(), c"extensions", ext.get())?;
        }

        return_value.set(root.get());
        Ok(())
    }

    /// <https://w3c.github.io/webauthn/#sctn-parseRequestOptionsFromJSON>
    #[expect(unsafe_code)]
    fn ParseRequestOptionsFromJSON(
        cx: &mut JSContext,
        _global: &Window,
        options: &PublicKeyCredentialRequestOptionsJSON,
        mut return_value: MutableHandleObject,
    ) -> Fallible<()> {
        let challenge_bytes = decode_base64url(&options.challenge.0)?;

        rooted!(&in(cx) let root = unsafe { JS_NewPlainObject(cx) });
        if root.get().is_null() {
            return Err(Error::JSFailed);
        }

        define_array_buffer_prop(cx, root.handle(), c"challenge", &challenge_bytes)?;

        if let Some(timeout) = options.timeout {
            define_jsval_prop(cx, root.handle(), c"timeout", &timeout)?;
        }
        if let Some(ref rp_id) = options.rpId {
            define_string_prop(cx, root.handle(), c"rpId", rp_id)?;
        }

        rooted!(&in(cx) let allow_arr = build_descriptor_array(cx, &options.allowCredentials)?);
        define_object_prop(cx, root.handle(), c"allowCredentials", allow_arr.get())?;

        define_string_prop(cx, root.handle(), c"userVerification", &options.userVerification)?;
        define_jsval_prop(cx, root.handle(), c"hints", &options.hints)?;

        if let Some(ref ext) = options.extensions {
            define_object_prop(cx, root.handle(), c"extensions", ext.get())?;
        }

        return_value.set(root.get());
        Ok(())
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

fn decode_base64url(encoded: &str) -> Fallible<Vec<u8>> {
    URL_SAFE_NO_PAD
        .decode(encoded.as_bytes())
        .map_err(|_| Error::Encoding(Some("Invalid base64url string".to_owned())))
}

fn define_prop(cx: &mut JSContext, obj: HandleObject, name: &CStr, value: HandleValue) -> Fallible<()> {
    let ok = JS_DefineProperty(
        cx,
        obj,
        name,
        value,
        PropertyFlags::ENUMERABLE | PropertyFlags::WRITABLE | PropertyFlags::CONFIGURABLE,
    );
    if ok { Ok(()) } else { Err(Error::JSFailed) }
}

fn define_jsval_prop<T: ToJSValConvertible>(
    cx: &mut JSContext,
    obj: HandleObject,
    name: &CStr,
    value: &T,
) -> Fallible<()> {
    rooted!(&in(cx) let mut rval = UndefinedValue());
    value.to_jsval(cx, rval.handle_mut());
    define_prop(cx, obj, name, rval.handle())
}

fn define_string_prop(
    cx: &mut JSContext,
    obj: HandleObject,
    name: &CStr,
    value: &DOMString,
) -> Fallible<()> {
    define_jsval_prop(cx, obj, name, value)
}

fn define_object_prop(
    cx: &mut JSContext,
    obj: HandleObject,
    name: &CStr,
    value: *mut JSObject,
) -> Fallible<()> {
    rooted!(&in(cx) let val = ObjectValue(value));
    define_prop(cx, obj, name, val.handle())
}

fn define_index_object_prop(
    cx: &mut JSContext,
    arr: HandleObject,
    index: usize,
    value: *mut JSObject,
) -> Fallible<()> {
    let name = CString::new(index.to_string()).map_err(|_| Error::JSFailed)?;
    define_object_prop(cx, arr, name.as_c_str(), value)
}

fn define_array_buffer_prop(
    cx: &mut JSContext,
    obj: HandleObject,
    name: &CStr,
    bytes: &[u8],
) -> Fallible<()> {
    rooted!(&in(cx) let mut ab = ptr::null_mut::<JSObject>());
    create_buffer_source::<ArrayBufferU8>(cx, bytes, ab.handle_mut())
        .map_err(|()| Error::JSFailed)?;
    define_object_prop(cx, obj, name, ab.get())
}

#[expect(unsafe_code)]
fn build_descriptor_array(
    cx: &mut JSContext,
    descriptors: &[PublicKeyCredentialDescriptorJSON],
) -> Fallible<*mut JSObject> {
    rooted!(&in(cx) let arr = unsafe { NewArrayObject1(cx.raw_cx(), 0) });
    if arr.get().is_null() {
        return Err(Error::JSFailed);
    }
    for (idx, desc) in descriptors.iter().enumerate() {
        let id_bytes = decode_base64url(&desc.id.0)?;
        rooted!(&in(cx) let desc_obj = unsafe { JS_NewPlainObject(cx) });
        if desc_obj.get().is_null() {
            return Err(Error::JSFailed);
        }
        define_array_buffer_prop(cx, desc_obj.handle(), c"id", &id_bytes)?;
        define_string_prop(cx, desc_obj.handle(), c"type", &desc.type_)?;
        if let Some(ref transports) = desc.transports {
            define_jsval_prop(cx, desc_obj.handle(), c"transports", transports)?;
        }
        define_index_object_prop(cx, arr.handle(), idx, desc_obj.get())?;
    }
    Ok(arr.get())
}
