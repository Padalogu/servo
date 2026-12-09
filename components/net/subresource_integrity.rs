/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::iter::Filter;
use std::str::Split;
use std::sync::LazyLock;

use aws_lc_rs::digest::{self};
use base64::Engine;
use net_traits::response::{Response, ResponseBody, ResponseType};
use parking_lot::MutexGuard;
use regex::Regex;

type StaticCharVec = &'static [char];
/// A "space character" according to:
///
/// <https://html.spec.whatwg.org/multipage/#space-character>
static HTML_SPACE_CHARACTERS: StaticCharVec =
    &['\u{0020}', '\u{0009}', '\u{000a}', '\u{000c}', '\u{000d}'];

#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
/// The algorithm used. The order is specified <https://w3c.github.io/webappsec-subresource-integrity>
pub enum Algorithm {
    Sha256 = 1,
    Sha384 = 2,
    Sha512 = 3,
}

impl TryFrom<&str> for Algorithm {
    /// Any error means that it is unsuported.
    type Error = ();

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "sha256" => Ok(Algorithm::Sha256),
            "sha384" => Ok(Algorithm::Sha384),
            "sha512" => Ok(Algorithm::Sha512),
            _ => Err(()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct SriEntry<'a> {
    pub algorithm: Algorithm,
    pub val: &'a str,
    // TODO : Current version of spec does not define any option.
    // Can be refactored into appropriate datastructure when future
    // spec has more details.
    pub opt: Option<&'a str>,
}

impl<'a> SriEntry<'a> {
    pub fn new(algorithm: Algorithm, val: &'a str, opt: Option<&'a str>) -> SriEntry<'a> {
        SriEntry {
            algorithm,
            val,
            opt,
        }
    }
}

static BASE64_GRAMMAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9+/_-]+={0,2}$").unwrap());

fn parse_token<'a>(token: &'a str) -> Option<SriEntry<'a>> {
    // Step 2.1-2.2. Split on first U+003F (?) into algorithm-expression and options.
    let (algorithm_expression, opt) = match token.split_once('?') {
        Some((expr, opt)) => (expr, Some(opt)),
        None => (token, None),
    };

    // Step 2.4-2.7. Split on first U+002D (-) so base64url hyphens in the digest stay intact.
    let (algorithm, digest) = algorithm_expression.split_once('-')?;

    // Step 2.6. If algorithm is not a valid SRI hash algorithm token, then continue.
    let algorithm = algorithm.try_into().ok()?;

    // Step 2.3. Check if digest follows the base64 grammar defined by CSP spec.
    if !BASE64_GRAMMAR.is_match(digest) {
        return None;
    }

    Some(SriEntry::new(algorithm, digest, opt))
}

/// <https://w3c.github.io/webappsec-subresource-integrity/#parse-metadata>
pub fn parsed_metadata<'a>(integrity_metadata: &'a str) -> Vec<SriEntry<'a>> {
    // https://w3c.github.io/webappsec-csp/#grammardef-base64-value

    // Step 1. Let result be the empty set.
    let mut result = vec![];

    // Step 2. For each item returned by splitting metadata on spaces:
    let tokens = split_html_space_chars(integrity_metadata);
    for token in tokens {
        // Step 2.8. Let metadata be the ordered map «["alg" → algorithm, "val" → base64-value]».
        // Step 2.9. Append metadata to result.
        let Some(sri) = parse_token(token) else {
            continue;
        };
        result.push(sri);
    }

    result
}

/// <https://w3c.github.io/webappsec-subresource-integrity/#get-the-strongest-metadata>
pub fn get_strongest_metadata<'a>(integrity_metadata_list: Vec<SriEntry<'a>>) -> Vec<SriEntry<'a>> {
    let mut result: Vec<SriEntry> = vec![integrity_metadata_list[0].clone()];
    let mut current_algorithm = result[0].algorithm;

    for integrity_metadata in integrity_metadata_list.into_iter().skip(1) {
        let prioritized_hash = if integrity_metadata.algorithm < current_algorithm {
            Some(current_algorithm)
        } else if integrity_metadata.algorithm > current_algorithm {
            Some(integrity_metadata.algorithm)
        } else {
            None
        };

        if prioritized_hash.is_none() {
            result.push(integrity_metadata);
        } else if let Some(algorithm) = prioritized_hash &&
            algorithm != current_algorithm
        {
            result = vec![integrity_metadata];
            current_algorithm = algorithm;
        }
    }

    result
}

/// <https://w3c.github.io/webappsec-subresource-integrity/#apply-algorithm-to-response>
fn apply_algorithm_to_response(
    body: MutexGuard<ResponseBody>,
    algorithm: &'static digest::Algorithm,
) -> digest::Digest {
    let bytes: &[u8] = match *body {
        ResponseBody::Done(ref vec) => vec.as_slice(),
        ResponseBody::Empty => &[],
        ResponseBody::Receiving(_) => {
            unreachable!("Tried to calculate digest of incomplete response body")
        },
    };
    digest::digest(algorithm, bytes)
}

fn digest_matches_encoded(digest_bytes: &[u8], expected: &str) -> bool {
    if expected.contains(['-', '_']) && !expected.contains(['+', '/']) {
        base64::engine::general_purpose::URL_SAFE.encode(digest_bytes) == expected ||
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest_bytes) == expected
    } else if !expected.contains(['-', '_']) {
        base64::engine::general_purpose::STANDARD.encode(digest_bytes) == expected ||
            base64::engine::general_purpose::STANDARD_NO_PAD.encode(digest_bytes) == expected
    } else {
        false
    }
}

/// <https://w3c.github.io/webappsec-subresource-integrity/#is-response-eligible>
fn is_eligible_for_integrity_validation(response: &Response) -> bool {
    matches!(
        response.response_type,
        ResponseType::Basic | ResponseType::Default | ResponseType::Cors
    )
}

/// <https://w3c.github.io/webappsec-subresource-integrity/#does-response-match-metadatalist>
pub fn is_response_integrity_valid(integrity_metadata: &str, response: &Response) -> bool {
    let parsed_metadata_list: Vec<SriEntry> = parsed_metadata(integrity_metadata);

    // Step 2 & 4
    if parsed_metadata_list.is_empty() {
        return true;
    }

    // Step 3
    if !is_eligible_for_integrity_validation(response) {
        return false;
    }

    // Step 5
    let metadata: Vec<SriEntry> = get_strongest_metadata(parsed_metadata_list);
    for item in metadata {
        let body = response.body.lock();
        let digest = item.val;

        let hashed = match item.algorithm {
            Algorithm::Sha256 => apply_algorithm_to_response(body, &digest::SHA256),
            Algorithm::Sha384 => apply_algorithm_to_response(body, &digest::SHA384),
            Algorithm::Sha512 => apply_algorithm_to_response(body, &digest::SHA512),
        };

        if digest_matches_encoded(hashed.as_ref(), digest) {
            return true;
        }
    }

    false
}

pub fn split_html_space_chars(s: &str) -> Filter<Split<'_, StaticCharVec>, fn(&&str) -> bool> {
    fn not_empty(&split: &&str) -> bool {
        !split.is_empty()
    }
    s.split(HTML_SPACE_CHARACTERS)
        .filter(not_empty as fn(&&str) -> bool)
}
