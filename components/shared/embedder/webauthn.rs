/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::fmt::{Display, Formatter};

use serde::{Deserialize, Serialize};

/// Errors returned by an embedder WebAuthn / CTAP authenticator backend.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum WebAuthnError {
    NotAllowed,
    NotSupported,
    InvalidState,
    Security,
    Abort,
    Unknown,
}

impl Display for WebAuthnError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::NotAllowed => "The operation either timed out or was not allowed",
            Self::NotSupported => "The operation is not supported",
            Self::InvalidState => "The authenticator was in an invalid state",
            Self::Security => "The operation is insecure",
            Self::Abort => "The operation was aborted",
            Self::Unknown => "An unknown WebAuthn error occurred",
        };
        f.write_str(message)
    }
}

impl std::error::Error for WebAuthnError {}

/// A `PublicKeyCredentialParameters` entry forwarded to the embedder.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WebAuthnCredParam {
    pub cred_type: String,
    pub alg: i32,
}

/// A `PublicKeyCredentialDescriptor` entry forwarded to the embedder.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WebAuthnCredentialDescriptor {
    pub cred_type: String,
    pub id: Vec<u8>,
    pub transports: Vec<String>,
}

/// Normalized `AuthenticatorSelectionCriteria` forwarded to the embedder.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WebAuthnAuthenticatorSelection {
    pub authenticator_attachment: Option<String>,
    pub resident_key: Option<String>,
    pub require_resident_key: bool,
    pub user_verification: String,
}

/// Options for `navigator.credentials.create({ publicKey })`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WebAuthnMakeCredentialOptions {
    pub origin: String,
    pub rp_id: String,
    pub rp_name: String,
    pub user_id: Vec<u8>,
    pub user_name: String,
    pub user_display_name: String,
    pub challenge: Vec<u8>,
    pub client_data_json: Vec<u8>,
    pub pub_key_cred_params: Vec<WebAuthnCredParam>,
    pub exclude_credentials: Vec<WebAuthnCredentialDescriptor>,
    pub authenticator_selection: Option<WebAuthnAuthenticatorSelection>,
    pub attestation: String,
    pub timeout_ms: Option<u32>,
}

/// Options for `navigator.credentials.get({ publicKey })`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WebAuthnGetAssertionOptions {
    pub origin: String,
    pub rp_id: String,
    pub challenge: Vec<u8>,
    pub client_data_json: Vec<u8>,
    pub allow_credentials: Vec<WebAuthnCredentialDescriptor>,
    pub user_verification: String,
    pub timeout_ms: Option<u32>,
}

/// Result of a successful WebAuthn `MakeCredential` ceremony.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WebAuthnAttestationResult {
    pub credential_id: Vec<u8>,
    pub attestation_object: Vec<u8>,
    pub authenticator_data: Vec<u8>,
    pub public_key_spki: Option<Vec<u8>>,
    pub public_key_algorithm: Option<i32>,
    pub transports: Vec<String>,
    pub authenticator_attachment: Option<String>,
}

/// Result of a successful WebAuthn `GetAssertion` ceremony.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WebAuthnAssertionResult {
    pub credential_id: Vec<u8>,
    pub authenticator_data: Vec<u8>,
    pub signature: Vec<u8>,
    pub user_handle: Option<Vec<u8>>,
    pub authenticator_attachment: Option<String>,
}

pub type WebAuthnCreateResult = Result<WebAuthnAttestationResult, WebAuthnError>;
pub type WebAuthnGetResult = Result<WebAuthnAssertionResult, WebAuthnError>;
