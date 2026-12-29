/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::Arc;

use content_security_policy::CspList;
use http::HeaderMap;
use malloc_size_of_derive::MallocSizeOf;
use serde::{Deserialize, Serialize};

use crate::ReferrerPolicy;

/// When a policy container is associated with a request, it has an additional state of "Client". As
/// per the spec:
///
/// `"client" is changed to a policy container during fetching. It provides a convenient way for
/// standards to not have to set request’s policy container.`
///
/// This can be achieved with an `Option` however this struct is used with the intent to reduce
/// ambiguity when mapping our implementation to the spec.
///
/// <https://fetch.spec.whatwg.org/#concept-request-policy-container>
#[derive(Clone, Debug, Default, Deserialize, MallocSizeOf, Serialize)]
pub enum RequestPolicyContainer {
    #[default]
    Client,
    PolicyContainer(#[conditional_malloc_size_of] Arc<PolicyContainer>),
}

impl RequestPolicyContainer {
    pub fn policy_container(&self) -> Option<&PolicyContainer> {
        match self {
            RequestPolicyContainer::Client => None,
            RequestPolicyContainer::PolicyContainer(policy_container) => Some(policy_container),
        }
    }
}

/// <https://html.spec.whatwg.org/multipage/#policy-containers>
#[derive(Clone, Debug, Default, Deserialize, MallocSizeOf, Serialize)]
pub struct PolicyContainer {
    #[ignore_malloc_size_of = "Defined in rust-content-security-policy"]
    /// <https://html.spec.whatwg.org/multipage/#policy-container-csp-list>
    pub csp_list: Option<CspList>,
    /// <https://html.spec.whatwg.org/multipage/#policy-container-embedder-policy>
    pub embedder_policy: EmbedderPolicy,
    /// <https://html.spec.whatwg.org/multipage/#cross-origin-opener-policy>
    pub opener_policy: OpenerPolicy,
    /// <https://html.spec.whatwg.org/multipage/#policy-container-referrer-policy>
    pub referrer_policy: ReferrerPolicy,
}

impl PolicyContainer {
    pub fn set_csp_list(&mut self, csp_list: Option<CspList>) {
        self.csp_list = csp_list;
    }

    pub fn set_embedder_policy(&mut self, embedder_policy: EmbedderPolicy) {
        self.embedder_policy = embedder_policy;
    }

    pub fn set_opener_policy(&mut self, opener_policy: OpenerPolicy) {
        self.opener_policy = opener_policy;
    }

    pub fn set_referrer_policy(&mut self, referrer_policy: ReferrerPolicy) {
        self.referrer_policy = referrer_policy;
    }

    pub fn get_referrer_policy(&self) -> ReferrerPolicy {
        // https://w3c.github.io/webappsec-referrer-policy/#referrer-policy-empty-string
        if self.referrer_policy == ReferrerPolicy::EmptyString {
            return ReferrerPolicy::default();
        }

        self.referrer_policy
    }
}

/// <https://html.spec.whatwg.org/multipage/#embedder-policy>
#[derive(Clone, Debug, Default, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub struct EmbedderPolicy {
    /// <https://html.spec.whatwg.org/multipage/#embedder-policy-value-2>
    pub value: EmbedderPolicyValue,
    /// <https://html.spec.whatwg.org/multipage/#embedder-policy-reporting-endpoint>
    pub reporting_endpoint: Option<String>,
    /// <https://html.spec.whatwg.org/multipage/#embedder-policy-report-only-value>
    pub report_only_value: EmbedderPolicyValue,
    /// <https://html.spec.whatwg.org/multipage/#embedder-policy-report-only-reporting-endpoint>
    pub report_only_reporting_endpoint: Option<String>,
}

/// <https://html.spec.whatwg.org/multipage/#embedder-policy-value>
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub enum EmbedderPolicyValue {
    /// "unsafe-none"
    #[default]
    UnsafeNone,
    /// "require-corp"
    RequireCorp,
    /// "credentialless"
    Credentialless,
}

impl EmbedderPolicyValue {
    /// <https://html.spec.whatwg.org/multipage/#compatible-with-cross-origin-isolation>
    pub fn is_compatible_with_cross_origin_isolation(self) -> bool {
        matches!(
            self,
            EmbedderPolicyValue::RequireCorp | EmbedderPolicyValue::Credentialless
        )
    }
}

/// <https://html.spec.whatwg.org/multipage/#cross-origin-opener-policy-value>
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub enum OpenerPolicyValue {
    /// "unsafe-none"
    #[default]
    UnsafeNone,
    /// "same-origin-allow-popups"
    SameOriginAllowPopups,
    /// "same-origin"
    SameOrigin,
    /// "same-origin-plus-COEP"
    SameOriginPlusCoep,
}

impl OpenerPolicyValue {
    pub fn is_same_origin(self) -> bool {
        matches!(
            self,
            OpenerPolicyValue::SameOrigin | OpenerPolicyValue::SameOriginPlusCoep
        )
    }
}

/// <https://html.spec.whatwg.org/multipage/#cross-origin-opener-policy>
#[derive(Clone, Debug, Default, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub struct OpenerPolicy {
    pub value: OpenerPolicyValue,
    pub reporting_endpoint: Option<String>,
    pub report_only_value: OpenerPolicyValue,
    pub report_only_reporting_endpoint: Option<String>,
}

impl EmbedderPolicy {
    /// <https://html.spec.whatwg.org/multipage/#obtain-an-embedder-policy>
    /// Parses `Cross-Origin-Embedder-Policy` and `Cross-Origin-Embedder-Policy-Report-Only`
    /// as RFC 8941 structured header items. Callers must only invoke this for potentially
    /// trustworthy / secure contexts (non-trustworthy contexts default to `unsafe-none`).
    pub fn parse_from_headers(headers: Option<&HeaderMap>) -> Self {
        let Some(headers) = headers else {
            return Self::default();
        };

        let (value, reporting_endpoint) =
            parse_coep_header(headers, "cross-origin-embedder-policy");
        let (report_only_value, report_only_reporting_endpoint) =
            parse_coep_header(headers, "cross-origin-embedder-policy-report-only");

        Self {
            value,
            reporting_endpoint,
            report_only_value,
            report_only_reporting_endpoint,
        }
    }
}

impl OpenerPolicy {
    /// <https://html.spec.whatwg.org/multipage/#obtain-coop>
    /// Parses `Cross-Origin-Opener-Policy` and `Cross-Origin-Opener-Policy-Report-Only`
    /// as RFC 8941 structured header items, combining `same-origin` with COEP when
    /// `embedder_policy` is compatible with cross-origin isolation.
    pub fn parse_from_headers(
        headers: Option<&HeaderMap>,
        embedder_policy: &EmbedderPolicy,
    ) -> Self {
        let Some(headers) = headers else {
            return Self::default();
        };

        let (value, reporting_endpoint) = parse_coop_header(
            headers,
            "cross-origin-opener-policy",
            embedder_policy
                .value
                .is_compatible_with_cross_origin_isolation(),
        );
        let (report_only_value, report_only_reporting_endpoint) = parse_coop_header(
            headers,
            "cross-origin-opener-policy-report-only",
            embedder_policy
                .value
                .is_compatible_with_cross_origin_isolation() ||
                embedder_policy
                    .report_only_value
                    .is_compatible_with_cross_origin_isolation(),
        );

        Self {
            value,
            reporting_endpoint,
            report_only_value,
            report_only_reporting_endpoint,
        }
    }
}

fn parse_coep_header(headers: &HeaderMap, header_name: &str) -> (EmbedderPolicyValue, Option<String>) {
    let Some(raw) = get_combined_header(headers, header_name) else {
        return (EmbedderPolicyValue::UnsafeNone, None);
    };
    let Some((token, report_to)) = parse_rfc8941_token_item(&raw) else {
        return (EmbedderPolicyValue::UnsafeNone, None);
    };
    match token.as_str() {
        "require-corp" => (EmbedderPolicyValue::RequireCorp, report_to),
        "credentialless" => (EmbedderPolicyValue::Credentialless, report_to),
        _ => (EmbedderPolicyValue::UnsafeNone, None),
    }
}

fn parse_coop_header(
    headers: &HeaderMap,
    header_name: &str,
    coep_compatible: bool,
) -> (OpenerPolicyValue, Option<String>) {
    let Some(raw) = get_combined_header(headers, header_name) else {
        return (OpenerPolicyValue::UnsafeNone, None);
    };
    let Some((token, report_to)) = parse_rfc8941_token_item(&raw) else {
        return (OpenerPolicyValue::UnsafeNone, None);
    };
    match token.as_str() {
        "same-origin" => {
            let value = if coep_compatible {
                OpenerPolicyValue::SameOriginPlusCoep
            } else {
                OpenerPolicyValue::SameOrigin
            };
            (value, report_to)
        },
        "same-origin-allow-popups" => (OpenerPolicyValue::SameOriginAllowPopups, report_to),
        _ => (OpenerPolicyValue::UnsafeNone, None),
    }
}

/// Combines all occurrences of `header_name` in `headers` with `", "` per Fetch's
/// "get a structured field value" algorithm.
fn get_combined_header(headers: &HeaderMap, header_name: &str) -> Option<String> {
    let mut combined = String::new();
    let mut found = false;
    for value in headers.get_all(header_name) {
        let s = value.to_str().ok()?;
        let trimmed = s.trim_matches(|c| c == ' ' || c == '\t');
        if found {
            combined.push_str(", ");
        }
        combined.push_str(trimmed);
        found = true;
    }
    found.then_some(combined)
}

/// Parses an RFC 8941 Structured Header Item whose bare item is a Token, validating all
/// parameters per RFC 8941 Section 4.2.3 and returning `(token, report_to_string_param)`.
fn parse_rfc8941_token_item(input: &str) -> Option<(String, Option<String>)> {
    let bytes = input.as_bytes();
    let mut pos = 0;

    // Discard leading SP (0x20).
    while pos < bytes.len() && bytes[pos] == b' ' {
        pos += 1;
    }

    // Parse bare item as Token (RFC 8941 Section 4.2.6).
    let token = parse_sf_token(bytes, &mut pos)?;

    // Parse parameters (RFC 8941 Section 4.2.3.2).
    let mut report_to: Option<String> = None;
    while pos < bytes.len() && bytes[pos] == b';' {
        pos += 1;
        while pos < bytes.len() && bytes[pos] == b' ' {
            pos += 1;
        }
        let key = parse_sf_key(bytes, &mut pos)?;
        let string_val = if pos < bytes.len() && bytes[pos] == b'=' {
            pos += 1;
            parse_sf_bare_item_value(bytes, &mut pos)?
        } else {
            // Parameter without `=` has boolean true value.
            None
        };
        if key == "report-to" {
            report_to = string_val;
        }
    }

    // Discard trailing SP (0x20).
    while pos < bytes.len() && bytes[pos] == b' ' {
        pos += 1;
    }

    // Any remaining trailing characters (including `,` from combined headers) fail parsing.
    if pos != bytes.len() {
        return None;
    }

    Some((token, report_to))
}

fn is_sf_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric() ||
        matches!(
            b,
            b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_' |
                b'`' | b'|' | b'~'
        )
}

fn parse_sf_token(bytes: &[u8], pos: &mut usize) -> Option<String> {
    let start = *pos;
    let &first = bytes.get(start)?;
    if !(first.is_ascii_alphabetic() || first == b'*') {
        return None;
    }
    *pos += 1;
    while let Some(&b) = bytes.get(*pos) {
        if is_sf_tchar(b) || b == b':' || b == b'/' {
            *pos += 1;
        } else {
            break;
        }
    }
    std::str::from_utf8(&bytes[start..*pos])
        .ok()
        .map(str::to_owned)
}

fn parse_sf_key(bytes: &[u8], pos: &mut usize) -> Option<String> {
    let start = *pos;
    let &first = bytes.get(start)?;
    if !(first.is_ascii_lowercase() || first == b'*') {
        return None;
    }
    *pos += 1;
    while let Some(&b) = bytes.get(*pos) {
        if b.is_ascii_lowercase() ||
            b.is_ascii_digit() ||
            matches!(b, b'_' | b'-' | b'.' | b'*')
        {
            *pos += 1;
        } else {
            break;
        }
    }
    std::str::from_utf8(&bytes[start..*pos])
        .ok()
        .map(str::to_owned)
}

/// Parses an RFC 8941 bare item value. Returns `Some(Some(s))` if it is a String,
/// `Some(None)` if it is another valid bare item type, and `None` on syntax error.
fn parse_sf_bare_item_value(bytes: &[u8], pos: &mut usize) -> Option<Option<String>> {
    let &first = bytes.get(*pos)?;
    match first {
        // String (RFC 8941 Section 4.2.5)
        b'"' => {
            *pos += 1;
            let mut out = String::new();
            while let Some(&b) = bytes.get(*pos) {
                *pos += 1;
                if b == b'\\' {
                    let &escaped = bytes.get(*pos)?;
                    *pos += 1;
                    if escaped != b'\\' && escaped != b'"' {
                        return None;
                    }
                    out.push(escaped as char);
                } else if b == b'"' {
                    return Some(Some(out));
                } else if (0x20..=0x7E).contains(&b) {
                    out.push(b as char);
                } else {
                    return None;
                }
            }
            None
        },
        // Boolean (RFC 8941 Section 4.2.8)
        b'?' => {
            *pos += 1;
            let &flag = bytes.get(*pos)?;
            if flag != b'0' && flag != b'1' {
                return None;
            }
            *pos += 1;
            Some(None)
        },
        // Byte sequence (RFC 8941 Section 4.2.7)
        b':' => {
            *pos += 1;
            while let Some(&b) = bytes.get(*pos) {
                *pos += 1;
                if b == b':' {
                    return Some(None);
                }
                if !(b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=')) {
                    return None;
                }
            }
            None
        },
        // Integer or Decimal (RFC 8941 Section 4.2.4)
        b'-' | b'0'..=b'9' => {
            if first == b'-' {
                *pos += 1;
            }
            let int_start = *pos;
            while let Some(&b) = bytes.get(*pos) {
                if b.is_ascii_digit() {
                    *pos += 1;
                } else {
                    break;
                }
            }
            let int_digits = *pos - int_start;
            if int_digits == 0 {
                return None;
            }
            if bytes.get(*pos) == Some(&b'.') {
                if int_digits > 12 {
                    return None;
                }
                *pos += 1;
                let frac_start = *pos;
                while let Some(&b) = bytes.get(*pos) {
                    if b.is_ascii_digit() {
                        *pos += 1;
                    } else {
                        break;
                    }
                }
                let frac_digits = *pos - frac_start;
                if frac_digits == 0 || frac_digits > 3 {
                    return None;
                }
            } else if int_digits > 15 {
                return None;
            }
            Some(None)
        },
        // Token (RFC 8941 Section 4.2.6)
        b'A'..=b'Z' | b'a'..=b'z' | b'*' => {
            parse_sf_token(bytes, pos)?;
            Some(None)
        },
        _ => None,
    }
}
