/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
/*
 * The origin of this IDL file is
 * https://w3c.github.io/webauthn/#publickeycredential
 */

// https://w3c.github.io/webauthn/#publickeycredential
[SecureContext, Exposed=Window, Pref="dom_credential_management_enabled"]
interface PublicKeyCredential : Credential {
  readonly attribute ArrayBuffer rawId;
  readonly attribute AuthenticatorResponse response;
  readonly attribute DOMString? authenticatorAttachment;
  AuthenticationExtensionsClientOutputs getClientExtensionResults();
  static Promise<boolean> isUserVerifyingPlatformAuthenticatorAvailable();
  static Promise<boolean> isConditionalMediationAvailable();
  static Promise<record<DOMString, boolean>> getClientCapabilities();
  [Throws] static object parseCreationOptionsFromJSON(PublicKeyCredentialCreationOptionsJSON options);
  [Throws] static object parseRequestOptionsFromJSON(PublicKeyCredentialRequestOptionsJSON options);
  object toJSON();
};

// https://w3c.github.io/webauthn/#authenticatorresponse
[SecureContext, Exposed=Window, Pref="dom_credential_management_enabled"]
interface AuthenticatorResponse {
  readonly attribute ArrayBuffer clientDataJSON;
};

// https://w3c.github.io/webauthn/#authenticatorattestationresponse
[SecureContext, Exposed=Window, Pref="dom_credential_management_enabled"]
interface AuthenticatorAttestationResponse : AuthenticatorResponse {
  readonly attribute ArrayBuffer attestationObject;
  sequence<DOMString> getTransports();
  ArrayBuffer getAuthenticatorData();
  ArrayBuffer? getPublicKey();
  long getPublicKeyAlgorithm();
};

// https://w3c.github.io/webauthn/#authenticatorassertionresponse
[SecureContext, Exposed=Window, Pref="dom_credential_management_enabled"]
interface AuthenticatorAssertionResponse : AuthenticatorResponse {
  readonly attribute ArrayBuffer authenticatorData;
  readonly attribute ArrayBuffer signature;
  readonly attribute ArrayBuffer? userHandle;
};

// https://w3c.github.io/webauthn/#dictdef-publickeycredentialentity
dictionary PublicKeyCredentialEntity {
  required DOMString name;
};

// https://w3c.github.io/webauthn/#dictdef-publickeycredentialrpentity
dictionary PublicKeyCredentialRpEntity : PublicKeyCredentialEntity {
  DOMString id;
};

// https://w3c.github.io/webauthn/#dictdef-publickeycredentialuserentity
dictionary PublicKeyCredentialUserEntity : PublicKeyCredentialEntity {
  required BufferSource id;
  required DOMString displayName;
};

// https://w3c.github.io/webauthn/#dictdef-publickeycredentialparameters
dictionary PublicKeyCredentialParameters {
  required DOMString type;
  required long alg;
};

// https://w3c.github.io/webauthn/#dictdef-publickeycredentialdescriptor
dictionary PublicKeyCredentialDescriptor {
  required DOMString type;
  required BufferSource id;
  sequence<DOMString> transports;
};

// https://w3c.github.io/webauthn/#dictdef-authenticatorselectioncriteria
dictionary AuthenticatorSelectionCriteria {
  DOMString authenticatorAttachment;
  DOMString residentKey;
  boolean requireResidentKey = false;
  DOMString userVerification = "preferred";
};

// https://w3c.github.io/webauthn/#dictdef-publickeycredentialcreationoptions
dictionary PublicKeyCredentialCreationOptions {
  required PublicKeyCredentialRpEntity rp;
  required PublicKeyCredentialUserEntity user;
  required BufferSource challenge;
  required sequence<PublicKeyCredentialParameters> pubKeyCredParams;
  unsigned long timeout;
  sequence<PublicKeyCredentialDescriptor> excludeCredentials = [];
  AuthenticatorSelectionCriteria authenticatorSelection;
  DOMString attestation = "none";
  object extensions;
};

// https://w3c.github.io/webauthn/#dictdef-publickeycredentialrequestoptions
dictionary PublicKeyCredentialRequestOptions {
  required BufferSource challenge;
  unsigned long timeout;
  DOMString rpId;
  sequence<PublicKeyCredentialDescriptor> allowCredentials = [];
  DOMString userVerification = "preferred";
  object extensions;
};

// https://w3c.github.io/webauthn/#dictdef-authenticationextensionsclientoutputs
dictionary AuthenticationExtensionsClientOutputs {
};

// https://w3c.github.io/webauthn/#dictdef-publickeycredentialuserentityjson
dictionary PublicKeyCredentialUserEntityJSON {
  required USVString id;
  required DOMString name;
  required DOMString displayName;
};

// https://w3c.github.io/webauthn/#dictdef-publickeycredentialdescriptorjson
dictionary PublicKeyCredentialDescriptorJSON {
  required USVString id;
  required DOMString type;
  sequence<DOMString> transports;
};

// https://w3c.github.io/webauthn/#dictdef-publickeycredentialcreationoptionsjson
dictionary PublicKeyCredentialCreationOptionsJSON {
  required PublicKeyCredentialRpEntity rp;
  required PublicKeyCredentialUserEntityJSON user;
  required USVString challenge;
  required sequence<PublicKeyCredentialParameters> pubKeyCredParams;
  unsigned long timeout;
  sequence<PublicKeyCredentialDescriptorJSON> excludeCredentials = [];
  AuthenticatorSelectionCriteria authenticatorSelection;
  sequence<DOMString> hints = [];
  DOMString attestation = "none";
  sequence<DOMString> attestationFormats = [];
  object extensions;
};

// https://w3c.github.io/webauthn/#dictdef-publickeycredentialrequestoptionsjson
dictionary PublicKeyCredentialRequestOptionsJSON {
  required USVString challenge;
  unsigned long timeout;
  DOMString rpId;
  sequence<PublicKeyCredentialDescriptorJSON> allowCredentials = [];
  DOMString userVerification = "preferred";
  sequence<DOMString> hints = [];
  object extensions;
};
