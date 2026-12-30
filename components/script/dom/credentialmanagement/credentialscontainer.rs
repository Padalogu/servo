/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use dom_struct::dom_struct;
use embedder_traits::{
    EmbedderMsg, WebAuthnAuthenticatorSelection, WebAuthnCredParam, WebAuthnCredentialDescriptor,
    WebAuthnError, WebAuthnGetAssertionOptions, WebAuthnMakeCredentialOptions,
};
use js::context::JSContext;
use js::jsval::UndefinedValue;
use js::realm::CurrentRealm;
use script_bindings::buffer_source::get_buffer_source_copy;
use script_bindings::codegen::GenericBindings::AbortSignalBinding::AbortSignalMethods;
use script_bindings::codegen::GenericBindings::CredentialsContainerBinding::{
    CredentialCreationOptions, CredentialRequestOptions,
};
use script_bindings::codegen::GenericBindings::PublicKeyCredentialBinding::PublicKeyCredentialDescriptor;
use script_bindings::codegen::GenericBindings::WindowBinding::WindowMethods;
use script_bindings::error::{Error, Fallible};
use script_bindings::inheritance::Castable;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::str::{DOMString, USVString};
use script_bindings::trace::RootedTraceableBox;
use serde_json::json;
use servo_base::generic_channel::GenericCallback;
use servo_url::ImmutableOrigin;
use url::Host;

use crate::dom::abort::abortsignal::AbortAlgorithm;
use crate::dom::bindings::codegen::Bindings::CredentialsContainerBinding::CredentialsContainerMethods;
use crate::dom::bindings::codegen::DomTypeHolder::DomTypeHolder;
use crate::dom::bindings::refcounted::{Trusted, TrustedPromise};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::credentialmanagement::authenticatorassertionresponse::AuthenticatorAssertionResponse;
use crate::dom::credentialmanagement::authenticatorattestationresponse::AuthenticatorAttestationResponse;
use crate::dom::credentialmanagement::authenticatorresponse::{
    AuthenticatorResponse, allocate_array_buffer, allocate_optional_array_buffer,
};
use crate::dom::credentialmanagement::credential::Credential;
use crate::dom::credentialmanagement::federatedcredential::FederatedCredential;
use crate::dom::credentialmanagement::publickeycredential::PublicKeyCredential;
use crate::dom::document::{Document, get_registrable_domain_suffix_of_or_is_equal_to};
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise};

#[dom_struct]
pub(crate) struct CredentialsContainer {
    reflector_: Reflector,
}

impl CredentialsContainer {
    pub(crate) fn new_inherited() -> CredentialsContainer {
        CredentialsContainer {
            reflector_: Reflector::new(),
        }
    }

    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<CredentialsContainer> {
        reflect_dom_object(cx, Box::new(CredentialsContainer::new_inherited()), global)
    }

    /// <https://www.w3.org/TR/credential-management-1/#abstract-opdef-request-a-credential>
    fn request_credential(
        &self,
        cx: &mut CurrentRealm,
        options: &CredentialRequestOptions<DomTypeHolder>,
    ) -> Fallible<RootedPromise> {
        let global = GlobalScope::from_current_realm(cx);
        let promise = Promise::new_in_realm(cx);

        if !global.is_secure_context() {
            promise.reject_error(
                cx,
                Error::Security(Some("WebAuthn requires a secure context".to_owned())),
            );
            return Ok(promise);
        }

        let document = global.as_window().Document();
        if !self.global().as_window().Document().is_fully_active() || !document.is_fully_active() {
            promise.reject_error(cx, Error::InvalidState(None));
            return Ok(promise);
        }

        if let Some(signal) = options.signal.as_ref().filter(|s| s.aborted()) {
            rooted!(&in(cx) let mut reason = UndefinedValue());
            signal.Reason(reason.handle_mut());
            promise.reject(cx, reason.handle());
            return Ok(promise);
        }

        let has_password = options.password;
        let has_federated = options.federated.is_some();
        let has_public_key = options.publicKey.is_some();

        if (!has_password && !has_federated && !has_public_key) ||
            (has_public_key && (has_password || has_federated))
        {
            promise.reject_error(cx, Error::NotSupported(None));
            return Ok(promise);
        }

        if let Err(err) = ensure_non_opaque_same_origin_with_ancestors(&document) {
            promise.reject_error(cx, err);
            return Ok(promise);
        }

        let Some(pk) = options.publicKey.as_ref() else {
            // Valid password/federated credential request with no stored credentials available:
            // resolve to `null` per Credential Management Level 1 instead of throwing NotSupportedError.
            promise.resolve_native(cx, &None::<DomRoot<Credential>>);
            return Ok(promise);
        };

        let (origin_str, rp_id) = match resolve_and_validate_rp_id(&global, pk.rpId.as_ref()) {
            Ok(values) => values,
            Err(err) => {
                promise.reject_error(cx, err);
                return Ok(promise);
            },
        };

        let Some(webview_id) = global.webview_id() else {
            promise.reject_error(cx, Error::NotAllowed(None));
            return Ok(promise);
        };

        let challenge = get_buffer_source_copy((&pk.challenge).into());
        let client_data_json = build_client_data_json(&global, "webauthn.get", &challenge, &origin_str);
        let allow_credentials = convert_credential_descriptors(&pk.allowCredentials);

        let ipc_options = WebAuthnGetAssertionOptions {
            origin: origin_str,
            rp_id,
            challenge,
            client_data_json: client_data_json.clone(),
            allow_credentials,
            user_verification: pk.userVerification.str().to_string(),
            timeout_ms: pk.timeout,
        };

        if let Some(signal) = options.signal.as_ref() {
            signal.add(&AbortAlgorithm::WebAuthn(promise.to_traced()));
        }

        let mut trusted_promise = Some(TrustedPromise::from(&promise));
        let trusted_global = Trusted::new(&*global);
        let mut client_data_json = Some(client_data_json);
        let task_source = global
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let doc_for_webauthn = self.global().as_window().Document();
        doc_for_webauthn.begin_webauthn_ceremony();
        let Ok(callback) = GenericCallback::new(move |result| {
            let Some(trusted_promise) = trusted_promise.take() else {
                return;
            };
            let trusted_global = trusted_global.clone();
            let client_data_json = client_data_json.take().unwrap_or_default();
            task_source.queue(task!(webauthn_get_response: move |cx| {
                let promise = trusted_promise.root(cx);
                let global = trusted_global.root();
                global.as_window().Document().end_webauthn_ceremony();
                if !promise.is_pending() {
                    return;
                }
                let result = match result {
                    Ok(inner) => inner,
                    Err(_) => Err(WebAuthnError::NotAllowed),
                };
                match result {
                    Ok(assertion) => {
                        match build_assertion_credential(cx, &global, &client_data_json, assertion) {
                            Ok(cred) => promise.resolve_native(cx, &cred),
                            Err(err) => promise.reject_error(cx, err),
                        }
                    },
                    Err(err) => promise.reject_error(cx, map_webauthn_error(err)),
                }
            }));
        }) else {
            doc_for_webauthn.end_webauthn_ceremony();
            promise.reject_error(cx, Error::Operation(None));
            return Ok(promise);
        };

        global.send_to_embedder(EmbedderMsg::WebAuthnGetAssertion(
            webview_id,
            ipc_options,
            callback,
        ));
        Ok(promise)
    }

    /// <https://www.w3.org/TR/credential-management-1/#abstract-opdef-store-a-credential>
    fn store_credential(
        &self,
        cx: &mut CurrentRealm,
        _credential: &Credential,
    ) -> Fallible<RootedPromise> {
        let global = GlobalScope::from_current_realm(cx);
        let promise = Promise::new_in_realm(cx);
        if !global.is_secure_context() {
            promise.reject_error(cx, Error::Security(None));
            return Ok(promise);
        }
        if !self.global().as_window().Document().is_fully_active() ||
            !global.as_window().Document().is_fully_active()
        {
            promise.reject_error(cx, Error::InvalidState(None));
            return Ok(promise);
        }
        promise.reject_error(cx, Error::NotSupported(None));
        Ok(promise)
    }

    /// <https://www.w3.org/TR/credential-management-1/#abstract-opdef-create-a-credential>
    fn create_credential(
        &self,
        cx: &mut CurrentRealm,
        options: &CredentialCreationOptions<DomTypeHolder>,
    ) -> Fallible<RootedPromise> {
        let global = GlobalScope::from_current_realm(cx);
        let promise = Promise::new_in_realm(cx);

        if !global.is_secure_context() {
            promise.reject_error(
                cx,
                Error::Security(Some("WebAuthn requires a secure context".to_owned())),
            );
            return Ok(promise);
        }

        let document = global.as_window().Document();
        if !self.global().as_window().Document().is_fully_active() || !document.is_fully_active() {
            promise.reject_error(cx, Error::InvalidState(None));
            return Ok(promise);
        }

        if let Some(signal) = options.signal.as_ref().filter(|s| s.aborted()) {
            rooted!(&in(cx) let mut reason = UndefinedValue());
            signal.Reason(reason.handle_mut());
            promise.reject(cx, reason.handle());
            return Ok(promise);
        }

        let has_password = options.password.is_some();
        let has_federated = options.federated.is_some();
        let has_public_key = options.publicKey.is_some();
        let type_count = usize::from(has_password) + usize::from(has_federated) + usize::from(has_public_key);
        if type_count != 1 {
            promise.reject_error(cx, Error::NotSupported(None));
            return Ok(promise);
        }

        if let Some(federated_data) = options.federated.as_ref() {
            if let Err(err) = ensure_non_opaque_same_origin_with_ancestors(&document) {
                promise.reject_error(cx, err);
                return Ok(promise);
            }
            let cred = FederatedCredential::new_with_proto(cx, &global, None, federated_data);
            promise.resolve_native(cx, &cred);
            return Ok(promise);
        }

        let Some(pk) = options.publicKey.as_ref() else {
            promise.reject_error(cx, Error::NotSupported(None));
            return Ok(promise);
        };

        if let Err(err) = ensure_non_opaque_same_origin_with_ancestors(&document) {
            promise.reject_error(cx, err);
            return Ok(promise);
        }

        let (origin_str, rp_id) = match resolve_and_validate_rp_id(&global, pk.rp.id.as_ref()) {
            Ok(values) => values,
            Err(err) => {
                promise.reject_error(cx, err);
                return Ok(promise);
            },
        };

        let user_id = get_buffer_source_copy((&pk.user.id).into());
        if user_id.is_empty() || user_id.len() > 64 {
            promise.reject_error(
                cx,
                Error::Type(c"user.id must be between 1 and 64 bytes".to_owned()),
            );
            return Ok(promise);
        }

        let pub_key_cred_params: Vec<WebAuthnCredParam> = pk
            .pubKeyCredParams
            .iter()
            .map(|p| WebAuthnCredParam {
                cred_type: p.type_.str().to_string(),
                alg: p.alg,
            })
            .collect();
        if pub_key_cred_params.is_empty() ||
            !pub_key_cred_params
                .iter()
                .any(|p| p.cred_type == "public-key")
        {
            promise.reject_error(
                cx,
                Error::NotSupported(Some("No supported publicKeyCredParams".to_owned())),
            );
            return Ok(promise);
        }

        let Some(webview_id) = global.webview_id() else {
            promise.reject_error(cx, Error::NotAllowed(None));
            return Ok(promise);
        };

        let challenge = get_buffer_source_copy((&pk.challenge).into());
        let client_data_json =
            build_client_data_json(&global, "webauthn.create", &challenge, &origin_str);
        let exclude_credentials = convert_credential_descriptors(&pk.excludeCredentials);
        let authenticator_selection = pk.authenticatorSelection.as_ref().map(|sel| {
            WebAuthnAuthenticatorSelection {
                authenticator_attachment: sel
                    .authenticatorAttachment
                    .as_ref()
                    .map(|s| s.str().to_string()),
                resident_key: sel.residentKey.as_ref().map(|s| s.str().to_string()),
                require_resident_key: sel.requireResidentKey,
                user_verification: sel.userVerification.str().to_string(),
            }
        });

        let ipc_options = WebAuthnMakeCredentialOptions {
            origin: origin_str,
            rp_id,
            rp_name: pk.rp.parent.name.str().to_string(),
            user_id,
            user_name: pk.user.parent.name.str().to_string(),
            user_display_name: pk.user.displayName.str().to_string(),
            challenge,
            client_data_json: client_data_json.clone(),
            pub_key_cred_params,
            exclude_credentials,
            authenticator_selection,
            attestation: pk.attestation.str().to_string(),
            timeout_ms: pk.timeout,
        };

        if let Some(signal) = options.signal.as_ref() {
            signal.add(&AbortAlgorithm::WebAuthn(promise.to_traced()));
        }

        let mut trusted_promise = Some(TrustedPromise::from(&promise));
        let trusted_global = Trusted::new(&*global);
        let mut client_data_json = Some(client_data_json);
        let task_source = global
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let doc_for_webauthn = self.global().as_window().Document();
        doc_for_webauthn.begin_webauthn_ceremony();
        let Ok(callback) = GenericCallback::new(move |result| {
            let Some(trusted_promise) = trusted_promise.take() else {
                return;
            };
            let trusted_global = trusted_global.clone();
            let client_data_json = client_data_json.take().unwrap_or_default();
            task_source.queue(task!(webauthn_create_response: move |cx| {
                let promise = trusted_promise.root(cx);
                let global = trusted_global.root();
                global.as_window().Document().end_webauthn_ceremony();
                if !promise.is_pending() {
                    return;
                }
                let result = match result {
                    Ok(inner) => inner,
                    Err(_) => Err(WebAuthnError::NotAllowed),
                };
                match result {
                    Ok(attestation) => {
                        match build_attestation_credential(
                            cx,
                            &global,
                            &client_data_json,
                            attestation,
                        ) {
                            Ok(cred) => promise.resolve_native(cx, &cred),
                            Err(err) => promise.reject_error(cx, err),
                        }
                    },
                    Err(err) => promise.reject_error(cx, map_webauthn_error(err)),
                }
            }));
        }) else {
            doc_for_webauthn.end_webauthn_ceremony();
            promise.reject_error(cx, Error::Operation(None));
            return Ok(promise);
        };

        global.send_to_embedder(EmbedderMsg::WebAuthnCreateCredential(
            webview_id,
            ipc_options,
            callback,
        ));
        Ok(promise)
    }
}

fn ensure_non_opaque_same_origin_with_ancestors(document: &Document) -> Result<(), Error> {
    if !document.origin().is_tuple() {
        return Err(Error::Security(None));
    }
    if !document.is_same_origin_with_ancestors() {
        return Err(Error::NotAllowed(None));
    }
    Ok(())
}

fn resolve_and_validate_rp_id(
    global: &GlobalScope,
    requested_rp_id: Option<&DOMString>,
) -> Fallible<(String, String)> {
    let origin = global.origin();
    let immutable = origin.immutable();
    let ImmutableOrigin::Tuple(scheme, host, _port) = immutable else {
        return Err(Error::Security(Some(
            "Opaque origin is not allowed for WebAuthn".to_owned(),
        )));
    };

    let is_localhost_http = scheme == "http" && is_loopback_host(host);
    if scheme != "https" && !is_localhost_http {
        return Err(Error::Security(Some(
            "WebAuthn requires an HTTPS or loopback origin".to_owned(),
        )));
    }

    let caller_domain = host.to_string();
    let rp_id = match requested_rp_id {
        Some(id) => {
            let s = id.str();
            if s.is_empty() {
                return Err(Error::Security(Some(
                    "RP ID must not be empty".to_owned(),
                )));
            }
            s.to_string()
        },
        None => caller_domain,
    };

    if get_registrable_domain_suffix_of_or_is_equal_to(&rp_id, host.clone()).is_none() {
        return Err(Error::Security(Some(
            "RP ID is not a registrable domain suffix of the effective domain".to_owned(),
        )));
    }

    Ok((immutable.ascii_serialization().into_owned(), rp_id))
}

fn is_loopback_host(host: &Host<String>) -> bool {
    match host {
        Host::Domain(domain) => domain == "localhost" || domain.ends_with(".localhost"),
        Host::Ipv4(addr) => addr.is_loopback(),
        Host::Ipv6(addr) => addr.is_loopback(),
    }
}

fn build_client_data_json(
    global: &GlobalScope,
    ceremony_type: &str,
    challenge: &[u8],
    origin_str: &str,
) -> Vec<u8> {
    let cross_origin = global
        .top_level_creation_url()
        .is_some_and(|top_url| top_url.origin() != *global.origin().immutable());
    let payload = json!({
        "type": ceremony_type,
        "challenge": URL_SAFE_NO_PAD.encode(challenge),
        "origin": origin_str,
        "crossOrigin": cross_origin,
    });
    payload.to_string().into_bytes()
}

fn convert_credential_descriptors(
    descriptors: &[RootedTraceableBox<PublicKeyCredentialDescriptor>],
) -> Vec<WebAuthnCredentialDescriptor> {
    descriptors
        .iter()
        .map(|d| WebAuthnCredentialDescriptor {
            cred_type: d.type_.str().to_string(),
            id: get_buffer_source_copy((&d.id).into()),
            transports: d
                .transports
                .as_ref()
                .map(|list| list.iter().map(|t| t.str().to_string()).collect())
                .unwrap_or_default(),
        })
        .collect()
}

fn build_attestation_credential(
    cx: &mut JSContext,
    global: &GlobalScope,
    client_data_json: &[u8],
    attestation: embedder_traits::WebAuthnAttestationResult,
) -> Fallible<DomRoot<PublicKeyCredential>> {
    let id = USVString(URL_SAFE_NO_PAD.encode(&attestation.credential_id));
    let raw_id = allocate_array_buffer(cx, &attestation.credential_id)?;
    let client_data_buf = allocate_array_buffer(cx, client_data_json)?;
    let attestation_obj_buf = allocate_array_buffer(cx, &attestation.attestation_object)?;
    let authenticator_data_buf = allocate_array_buffer(cx, &attestation.authenticator_data)?;
    let public_key_buf =
        allocate_optional_array_buffer(cx, attestation.public_key_spki.as_deref())?;
    let transports = attestation
        .transports
        .into_iter()
        .map(DOMString::from)
        .collect();
    let response = AuthenticatorAttestationResponse::new(
        cx,
        global,
        client_data_buf,
        attestation_obj_buf,
        authenticator_data_buf,
        public_key_buf,
        attestation.public_key_algorithm.unwrap_or(0),
        transports,
    );
    let attachment = attestation.authenticator_attachment.map(DOMString::from);
    Ok(PublicKeyCredential::new(
        cx,
        global,
        id,
        raw_id,
        response.upcast::<AuthenticatorResponse>(),
        attachment,
    ))
}

fn build_assertion_credential(
    cx: &mut JSContext,
    global: &GlobalScope,
    client_data_json: &[u8],
    assertion: embedder_traits::WebAuthnAssertionResult,
) -> Fallible<DomRoot<PublicKeyCredential>> {
    let id = USVString(URL_SAFE_NO_PAD.encode(&assertion.credential_id));
    let raw_id = allocate_array_buffer(cx, &assertion.credential_id)?;
    let client_data_buf = allocate_array_buffer(cx, client_data_json)?;
    let authenticator_data_buf = allocate_array_buffer(cx, &assertion.authenticator_data)?;
    let signature_buf = allocate_array_buffer(cx, &assertion.signature)?;
    let user_handle_buf = allocate_optional_array_buffer(cx, assertion.user_handle.as_deref())?;
    let response = AuthenticatorAssertionResponse::new(
        cx,
        global,
        client_data_buf,
        authenticator_data_buf,
        signature_buf,
        user_handle_buf,
    );
    let attachment = assertion.authenticator_attachment.map(DOMString::from);
    Ok(PublicKeyCredential::new(
        cx,
        global,
        id,
        raw_id,
        response.upcast::<AuthenticatorResponse>(),
        attachment,
    ))
}

fn map_webauthn_error(err: WebAuthnError) -> Error {
    let msg = Some(err.to_string());
    match err {
        WebAuthnError::NotAllowed => Error::NotAllowed(msg),
        WebAuthnError::NotSupported => Error::NotSupported(msg),
        WebAuthnError::InvalidState => Error::InvalidState(msg),
        WebAuthnError::Security => Error::Security(msg),
        WebAuthnError::Abort => Error::Abort(msg),
        WebAuthnError::Unknown => Error::Operation(msg),
    }
}

impl CredentialsContainerMethods<DomTypeHolder> for CredentialsContainer {
    /// <https://www.w3.org/TR/credential-management-1/#dom-credentialscontainer-get>
    fn Get(
        &self,
        cx: &mut CurrentRealm,
        options: &CredentialRequestOptions<DomTypeHolder>,
    ) -> Fallible<RootedPromise> {
        self.request_credential(cx, options)
    }

    /// <https://www.w3.org/TR/credential-management-1/#dom-credentialscontainer-store>
    fn Store(&self, cx: &mut CurrentRealm, credential: &Credential) -> Fallible<RootedPromise> {
        self.store_credential(cx, credential)
    }

    /// <https://www.w3.org/TR/credential-management-1/#dom-credentialscontainer-create>
    fn Create(
        &self,
        cx: &mut CurrentRealm,
        options: &CredentialCreationOptions<DomTypeHolder>,
    ) -> Fallible<RootedPromise> {
        self.create_credential(cx, options)
    }

    /// <https://www.w3.org/TR/credential-management-1/#dom-credentialscontainer-preventsilentaccess>
    fn PreventSilentAccess(&self, cx: &mut CurrentRealm) -> Fallible<RootedPromise> {
        let global = GlobalScope::from_current_realm(cx);
        let promise = Promise::new_in_realm(cx);
        if !global.is_secure_context() {
            promise.reject_error(cx, Error::Security(None));
            return Ok(promise);
        }

        if !self.global().as_window().Document().is_fully_active() ||
            !global.as_window().Document().is_fully_active()
        {
            promise.reject_error(cx, Error::InvalidState(None));
            return Ok(promise);
        }

        promise.resolve_native(cx, &());
        Ok(promise)
    }
}
