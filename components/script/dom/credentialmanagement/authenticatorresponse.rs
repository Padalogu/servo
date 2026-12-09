/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ptr;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::jsapi::JSObject;
use js::typedarray::{ArrayBufferU8, HeapArrayBuffer};
use script_bindings::buffer_source::{HeapBufferSource, create_buffer_source};
use script_bindings::error::{Error, Fallible};
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::trace::RootedTraceableBox;

use crate::dom::bindings::codegen::Bindings::PublicKeyCredentialBinding::AuthenticatorResponseMethods;
use crate::dom::bindings::codegen::DomTypeHolder::DomTypeHolder;
use crate::dom::bindings::root::DomRoot;
use crate::dom::globalscope::GlobalScope;

/// Allocate a JS `ArrayBuffer` wrapped in `HeapBufferSource<ArrayBufferU8>` from a byte slice.
pub(crate) fn allocate_array_buffer(
    cx: &mut JSContext,
    bytes: &[u8],
) -> Fallible<HeapBufferSource<ArrayBufferU8>> {
    rooted!(&in(cx) let mut array_buffer_ptr = ptr::null_mut::<JSObject>());
    create_buffer_source::<ArrayBufferU8>(cx, bytes, array_buffer_ptr.handle_mut())
        .map_err(|()| Error::JSFailed)?;
    Ok(HeapBufferSource::<ArrayBufferU8>::new(
        array_buffer_ptr.handle(),
    ))
}

/// Allocate an optional `HeapBufferSource<ArrayBufferU8>` (`HeapBufferSource::default()` when `None`).
pub(crate) fn allocate_optional_array_buffer(
    cx: &mut JSContext,
    bytes: Option<&[u8]>,
) -> Fallible<HeapBufferSource<ArrayBufferU8>> {
    match bytes {
        Some(bytes) => allocate_array_buffer(cx, bytes),
        None => Ok(HeapBufferSource::default()),
    }
}

/// Copy bytes out of an initialized `HeapBufferSource<ArrayBufferU8>`, or `None` if uninitialized.
pub(crate) fn array_buffer_bytes(buf: &HeapBufferSource<ArrayBufferU8>) -> Option<Vec<u8>> {
    if buf.is_initialized() {
        buf.get_typed_array().ok().and_then(|typed| typed.to_vec())
    } else {
        None
    }
}

/// <https://w3c.github.io/webauthn/#authenticatorresponse>
#[dom_struct]
pub(crate) struct AuthenticatorResponse {
    reflector_: Reflector,
    #[ignore_malloc_size_of = "mozjs"]
    client_data_json: HeapBufferSource<ArrayBufferU8>,
}

impl AuthenticatorResponse {
    pub(crate) fn new_inherited(
        client_data_json: HeapBufferSource<ArrayBufferU8>,
    ) -> AuthenticatorResponse {
        AuthenticatorResponse {
            reflector_: Reflector::new(),
            client_data_json,
        }
    }

    #[expect(dead_code)]
    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        client_data_json: HeapBufferSource<ArrayBufferU8>,
    ) -> DomRoot<AuthenticatorResponse> {
        reflect_dom_object(
            cx,
            Box::new(AuthenticatorResponse::new_inherited(client_data_json)),
            global,
        )
    }

    pub(crate) fn client_data_json_bytes(&self) -> Vec<u8> {
        array_buffer_bytes(&self.client_data_json).unwrap_or_default()
    }
}

impl AuthenticatorResponseMethods<DomTypeHolder> for AuthenticatorResponse {
    /// <https://w3c.github.io/webauthn/#dom-authenticatorresponse-clientdatajson>
    fn ClientDataJSON(&self) -> RootedTraceableBox<HeapArrayBuffer> {
        self.client_data_json
            .get_typed_array()
            .expect("clientDataJSON ArrayBuffer must be initialized")
    }
}
