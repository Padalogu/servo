/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
/*
 * The origin of this IDL file is
 * https://www.w3.org/TR/credential-management-1/#federatedcredential-interface
 */

// https://www.w3.org/TR/credential-management-1/#federatedcredential-interface
[Pref="dom_credential_management_enabled", Exposed=Window, SecureContext]
interface FederatedCredential : Credential {
  [Throws] constructor(FederatedCredentialInit data);
  readonly attribute USVString provider;
  readonly attribute DOMString? protocol;
  readonly attribute USVString name;
  readonly attribute USVString iconURL;
};

// https://www.w3.org/TR/credential-management-1/#dictdef-federatedcredentialinit
dictionary FederatedCredentialInit : CredentialData {
  USVString name = "";
  USVString iconURL = "";
  USVString origin;
  required USVString provider;
  DOMString? protocol = null;
};
