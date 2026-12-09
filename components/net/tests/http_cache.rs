/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::Arc as StdArc;

use http::header::{
    CACHE_CONTROL, CONTENT_LENGTH, CONTENT_LOCATION, CONTENT_RANGE, EXPIRES, HeaderName,
    HeaderValue, PRAGMA, RANGE,
};
use http::{HeaderMap, Method, StatusCode};
use net::http_cache::{CacheKey, HttpCache, HttpCacheAssignment, ValidationStatus, refresh};
use net_traits::blob_url_store::UrlWithBlobClaim;
use net_traits::policy_container::PolicyContainer;
use net_traits::pub_domains::Site;
use net_traits::request::{
    CredentialsMode, InsecureRequestsPolicy, Origin, Referrer, RequestBuilder, RequestClient,
};
use net_traits::response::{Response, ResponseBody};
use net_traits::{ResourceFetchTiming, ResourceTimingType};
use servo_base::id::TEST_PIPELINE_ID;
use servo_config::prefs::Preferences;
use servo_url::ServoUrl;
use tokio::sync::mpsc::unbounded_channel as unbounded;

#[tokio::test]
async fn test_refreshing_resource_sets_done_chan_the_appropriate_value() {
    let response_bodies = vec![
        ResponseBody::Receiving(vec![]),
        ResponseBody::Empty,
        ResponseBody::Done(vec![]),
    ];
    let url = ServoUrl::parse("https://servo.org").unwrap();
    let request = RequestBuilder::new(
        None,
        UrlWithBlobClaim::new(url.clone(), None),
        Referrer::NoReferrer,
    )
    .pipeline_id(Some(TEST_PIPELINE_ID))
    .origin(url.origin())
    .build();
    let timing = ResourceFetchTiming::new(ResourceTimingType::Navigation);
    let mut response = Response::new(url.clone(), timing);
    // Expires header makes the response cacheable.
    response
        .headers
        .insert(EXPIRES, HeaderValue::from_str("-10").unwrap());
    let cache = HttpCache::new(HttpCacheAssignment::Public);
    for body in response_bodies {
        *response.body.lock() = body.clone();
        // First, store the 'normal' response.
        let mut resource = {
            let guard = cache.get_or_guard(CacheKey::new(&request)).await;
            guard.insert(&request, &response);
            cache.get_or_guard(CacheKey::new(&request)).await
        };
        // Second, mutate the response into a 304 response, and refresh the stored one.
        response.status = StatusCode::NOT_MODIFIED.into();
        let (send, recv) = unbounded();
        let mut done_chan = Some((send, recv));
        let refreshed_response = refresh(
            &request,
            response.clone(),
            &mut done_chan,
            resource.try_as_mut().unwrap(),
        );
        // Ensure a resource was found, and refreshed.
        assert!(refreshed_response.is_some());
        match body {
            ResponseBody::Receiving(_) => assert!(done_chan.is_some()),
            ResponseBody::Empty | ResponseBody::Done(_) => assert!(done_chan.is_none()),
        }
    }
}

#[tokio::test]
async fn test_skip_incomplete_cache_for_range_request_with_no_end_bound() {
    let actual_body_len = 10;
    let incomplete_response_body = &[1, 2, 3, 4, 5];
    let url = ServoUrl::parse("https://servo.org").unwrap();

    let cache = HttpCache::new(HttpCacheAssignment::Public);
    let mut headers = HeaderMap::new();

    headers.insert(
        RANGE,
        HeaderValue::from_str(&format!("bytes={}-", 0)).unwrap(),
    );
    let request = RequestBuilder::new(
        None,
        UrlWithBlobClaim::new(url.clone(), None),
        Referrer::NoReferrer,
    )
    .pipeline_id(Some(TEST_PIPELINE_ID))
    .origin(url.origin())
    .headers(headers)
    .build();

    // Store incomplete response to http_cache
    let timing = ResourceFetchTiming::new(ResourceTimingType::Navigation);
    let mut initial_incomplete_response = Response::new(url.clone(), timing);
    *initial_incomplete_response.body.lock() =
        ResponseBody::Done(incomplete_response_body.to_vec());
    initial_incomplete_response.headers.insert(
        CONTENT_RANGE,
        HeaderValue::from_str(&format!(
            "bytes 0-{}/{}",
            actual_body_len - 1,
            actual_body_len
        ))
        .unwrap(),
    );
    initial_incomplete_response.headers.insert(
        CONTENT_LENGTH,
        HeaderValue::from_str(&format!("{}", actual_body_len)).unwrap(),
    );
    initial_incomplete_response
        .headers
        .insert(EXPIRES, HeaderValue::from_str("0").unwrap());
    initial_incomplete_response.status = StatusCode::PARTIAL_CONTENT.into();
    cache.store(&request, &initial_incomplete_response).await;

    // Try to construct response from http_cache
    let mut done_chan = None;
    let consecutive_response = cache.construct_response(&request, &mut done_chan).await;
    assert!(
        consecutive_response.is_none(),
        "Should not construct response from incomplete response!"
    );
}

fn build_stale_while_revalidate_test_request() -> net_traits::request::Request {
    let url = ServoUrl::parse("https://servo.org").unwrap();
    RequestBuilder::new(
        None,
        UrlWithBlobClaim::new(url.clone(), None),
        Referrer::NoReferrer,
    )
    .pipeline_id(Some(TEST_PIPELINE_ID))
    .origin(url.origin())
    .build()
}

/// Store a response with the given `Cache-Control` value, then return the
/// freshness state [`ValidationStatus`] reported by the cache for a subsequent request.
async fn stale_while_revalidate_freshness_for_cache_control(
    cache_control: &str,
) -> ValidationStatus {
    let url = ServoUrl::parse("https://servo.org").unwrap();
    let request = build_stale_while_revalidate_test_request();

    let timing = ResourceFetchTiming::new(ResourceTimingType::Navigation);
    let mut response = Response::new(url, timing);
    *response.body.lock() = ResponseBody::Done(vec![1, 2, 3]);
    response
        .headers
        .insert(CACHE_CONTROL, HeaderValue::from_str(cache_control).unwrap());

    let cache = HttpCache::new(HttpCacheAssignment::Public);
    cache.store(&request, &response).await;

    let mut done_chan = None;
    cache
        .construct_response_freshness(&request, &mut done_chan)
        .await
        .expect("a response should be constructable from the cache")
}

#[tokio::test]
async fn test_stale_within_stale_while_revalidate_window_serves_immediately_and_revalidates_in_background()
 {
    let validation_status =
        stale_while_revalidate_freshness_for_cache_control("max-age=0, stale-while-revalidate=30")
            .await;
    assert_eq!(
        validation_status,
        ValidationStatus::Stale {
            revalidate_in_background: true
        },
        "stale response within the stale-while-revalidate window should be served immediately \
         and revalidated in the background"
    );
}

#[tokio::test]
async fn test_stale_without_stale_while_revalidate_requires_synchronous_validation() {
    let validation_status = stale_while_revalidate_freshness_for_cache_control("max-age=0").await;
    assert_eq!(
        validation_status,
        ValidationStatus::Stale {
            revalidate_in_background: false
        },
        "stale response without stale-while-revalidate must be synchronously revalidated"
    );
}

#[tokio::test]
async fn test_stale_while_revalidate_not_used_when_request_demands_revalidation() {
    let url = ServoUrl::parse("https://servo.org").unwrap();

    let timing = ResourceFetchTiming::new(ResourceTimingType::Navigation);
    let mut response = Response::new(url.clone(), timing);
    *response.body.lock() = ResponseBody::Done(vec![1, 2, 3]);
    response.headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_str("max-age=0, stale-while-revalidate=30").unwrap(),
    );

    let store_request = build_stale_while_revalidate_test_request();
    let cache = HttpCache::new(HttpCacheAssignment::Public);
    cache.store(&store_request, &response).await;

    let mut req_headers = HeaderMap::new();
    req_headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    let request = RequestBuilder::new(
        None,
        UrlWithBlobClaim::new(url.clone(), None),
        Referrer::NoReferrer,
    )
    .pipeline_id(Some(TEST_PIPELINE_ID))
    .origin(url.origin())
    .headers(req_headers)
    .build();

    let mut done_chan = None;
    let validation_status = cache
        .construct_response_freshness(&request, &mut done_chan)
        .await
        .expect("a response should be constructable from the cache");
    assert_eq!(
        validation_status,
        ValidationStatus::Stale {
            revalidate_in_background: false
        },
        "a no-cache request must trigger synchronous validation, not background revalidation"
    );
}

#[tokio::test]
async fn http_cache_get_items() {
    servo_config::prefs::set(Preferences {
        network_http_cache_size: 4,
        ..Default::default()
    });
    let cache = HttpCache::new(HttpCacheAssignment::Public);
    let url = ServoUrl::parse(&format!("https://www.servo.org/really_long_request")).unwrap();
    let request = RequestBuilder::new(
        None,
        UrlWithBlobClaim::new(url.clone(), None),
        Referrer::NoReferrer,
    )
    .pipeline_id(Some(TEST_PIPELINE_ID))
    .origin(url.origin())
    .build();
    let timing = ResourceFetchTiming::new(ResourceTimingType::Navigation);
    let mut response = Response::new(url, timing);
    response
        .headers
        .insert(CACHE_CONTROL, HeaderValue::from_static("max-age=36000"));
    *response.body.lock() = ResponseBody::Done(vec![1, 2, 3]);
    cache.store(&request, &response).await;

    let cache_result = cache.construct_response(&request, &mut None).await;

    assert!(cache_result.is_some());
    let cache_result = cache_result.unwrap();
    assert_eq!(
        &*cache_result.body.lock(),
        &ResponseBody::Done(vec![1, 2, 3])
    );
}

#[tokio::test]
async fn http_cache_size() {
    servo_config::prefs::set(Preferences {
        network_http_cache_size: 4,
        ..Default::default()
    });
    let cache = HttpCache::new(HttpCacheAssignment::Public);

    // Fill requests that are not done
    for i in 0..4 {
        let url = ServoUrl::parse(&format!("https://www.servo.org/{i}")).unwrap();
        let request = RequestBuilder::new(
            None,
            UrlWithBlobClaim::new(url.clone(), None),
            Referrer::NoReferrer,
        )
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .origin(url.origin())
        .build();
        let timing = ResourceFetchTiming::new(ResourceTimingType::Navigation);
        let mut response = Response::new(url, timing);
        response
            .headers
            .insert(CACHE_CONTROL, HeaderValue::from_static("max-age=36000"));
        *response.body.lock() = ResponseBody::Done(vec![1, 2, 3]);

        cache.store(&request, &response).await;
    }

    assert_eq!(cache.len(), 4);
}

#[tokio::test]
async fn http_cache_do_not_evict_unfinished_requests() {
    servo_config::prefs::set(Preferences {
        network_http_cache_size: 4,
        ..Default::default()
    });
    let cache = HttpCache::new(HttpCacheAssignment::Public);

    // Store a not yet finished request
    let not_finished_request = {
        let url = ServoUrl::parse(&format!("https://www.servo.org/really_long_request")).unwrap();
        let request = RequestBuilder::new(
            None,
            UrlWithBlobClaim::new(url.clone(), None),
            Referrer::NoReferrer,
        )
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .origin(url.origin())
        .build();
        let timing = ResourceFetchTiming::new(ResourceTimingType::Navigation);
        let mut response = Response::new(url, timing);
        response
            .headers
            .insert(CACHE_CONTROL, HeaderValue::from_static("max-age=36000"));
        *response.body.lock() = ResponseBody::Receiving(vec![1, 2, 3]);
        cache.store(&request, &response).await;
        request
    };

    // Fill requests that are not done
    for i in 0..12 {
        let url = ServoUrl::parse(&format!("https://www.servo.org/{i}")).unwrap();
        let request = RequestBuilder::new(
            None,
            UrlWithBlobClaim::new(url.clone(), None),
            Referrer::NoReferrer,
        )
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .origin(url.origin())
        .build();
        let timing = ResourceFetchTiming::new(ResourceTimingType::Navigation);
        let mut response = Response::new(url, timing);
        response
            .headers
            .insert(CACHE_CONTROL, HeaderValue::from_static("max-age=36000"));
        *response.body.lock() = ResponseBody::Done(vec![1, 2, 3]);

        cache.store(&request, &response).await;
    }

    let result = cache
        .construct_response(&not_finished_request, &mut None)
        .await;
    println!("cache {:?}", cache);
    assert!(result.is_some());
}

#[tokio::test]
async fn pragma_no_cache_with_cache_control() {
    let url = ServoUrl::parse("https://servo.org/pragma").unwrap();
    let request = RequestBuilder::new(
        None,
        UrlWithBlobClaim::new(url.clone(), None),
        Referrer::NoReferrer,
    )
    .pipeline_id(Some(TEST_PIPELINE_ID))
    .origin(url.origin())
    .build();

    let cache = HttpCache::new(HttpCacheAssignment::Public);

    let mut non_cacheable = Response::new(
        url.clone(),
        ResourceFetchTiming::new(ResourceTimingType::Navigation),
    );
    non_cacheable
        .headers
        .insert(CACHE_CONTROL, HeaderValue::from_static("max-age=2592000, public"));
    non_cacheable
        .headers
        .insert(PRAGMA, HeaderValue::from_static("no-cache"));
    *non_cacheable.body.lock() = ResponseBody::Done(b"v1".to_vec());
    cache.store(&request, &non_cacheable).await;
    assert!(cache.construct_response(&request, &mut None).await.is_none());

    let mut immutable_resp = Response::new(
        url,
        ResourceFetchTiming::new(ResourceTimingType::Navigation),
    );
    immutable_resp.headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("max-age=2592000, immutable"),
    );
    immutable_resp
        .headers
        .insert(PRAGMA, HeaderValue::from_static("no-cache"));
    *immutable_resp.body.lock() = ResponseBody::Done(b"v2".to_vec());
    cache.store(&request, &immutable_resp).await;
    assert!(cache.construct_response(&request, &mut None).await.is_some());
}

#[tokio::test]
async fn credentials_and_partition_key_isolate_cache_entries() {
    let url = ServoUrl::parse("https://servo.org/partitioned").unwrap();
    let site_a_url = ServoUrl::parse("https://a.example").unwrap();
    let site_b_url = ServoUrl::parse("https://b.example").unwrap();
    let make_client = |site_url: &ServoUrl| RequestClient {
        preloaded_resources: Default::default(),
        policy_container: StdArc::new(PolicyContainer::default()),
        origin: Origin::Origin(site_url.origin()),
        is_nested_browsing_context: false,
        insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
        has_trustworthy_ancestor_origin: true,
        network_partition_key: Some(Site::from_origin(&site_url.origin())),
    };

    let req_anon = RequestBuilder::new(
        None,
        UrlWithBlobClaim::new(url.clone(), None),
        Referrer::NoReferrer,
    )
    .pipeline_id(Some(TEST_PIPELINE_ID))
    .origin(url.origin())
    .credentials_mode(CredentialsMode::Omit)
    .client(make_client(&site_a_url))
    .build();

    let req_cred = RequestBuilder::new(
        None,
        UrlWithBlobClaim::new(url.clone(), None),
        Referrer::NoReferrer,
    )
    .pipeline_id(Some(TEST_PIPELINE_ID))
    .origin(url.origin())
    .credentials_mode(CredentialsMode::Include)
    .client(make_client(&site_a_url))
    .build();

    let req_other_site = RequestBuilder::new(
        None,
        UrlWithBlobClaim::new(url.clone(), None),
        Referrer::NoReferrer,
    )
    .pipeline_id(Some(TEST_PIPELINE_ID))
    .origin(url.origin())
    .credentials_mode(CredentialsMode::Include)
    .client(make_client(&site_b_url))
    .build();

    let cache = HttpCache::new(HttpCacheAssignment::Public);

    let mut resp_anon = Response::new(
        url.clone(),
        ResourceFetchTiming::new(ResourceTimingType::Navigation),
    );
    resp_anon
        .headers
        .insert(CACHE_CONTROL, HeaderValue::from_static("max-age=3600"));
    *resp_anon.body.lock() = ResponseBody::Done(b"anon".to_vec());
    cache.store(&req_anon, &resp_anon).await;

    assert!(cache.construct_response(&req_cred, &mut None).await.is_none());

    let mut resp_cred = Response::new(
        url,
        ResourceFetchTiming::new(ResourceTimingType::Navigation),
    );
    resp_cred
        .headers
        .insert(CACHE_CONTROL, HeaderValue::from_static("max-age=3600"));
    *resp_cred.body.lock() = ResponseBody::Done(b"cred".to_vec());
    cache.store(&req_cred, &resp_cred).await;

    // Anonymous entry remains intact after credentialled insert.
    let anon_hit = cache.construct_response(&req_anon, &mut None).await.unwrap();
    assert_eq!(&*anon_hit.body.lock(), &ResponseBody::Done(b"anon".to_vec()));
    let cred_hit = cache.construct_response(&req_cred, &mut None).await.unwrap();
    assert_eq!(&*cred_hit.body.lock(), &ResponseBody::Done(b"cred".to_vec()));
    // Cross-site top-level partition misses.
    assert!(
        cache
            .construct_response(&req_other_site, &mut None)
            .await
            .is_none()
    );
}

#[tokio::test]
async fn post_and_patch_with_content_location_and_freshness_cache_for_get() {
    let url = ServoUrl::parse("https://servo.org/resource").unwrap();
    let cache = HttpCache::new(HttpCacheAssignment::Public);

    for method in [Method::POST, Method::from_bytes(b"PATCH").unwrap()] {
        cache.clear();
        let req_write = RequestBuilder::new(
            None,
            UrlWithBlobClaim::new(url.clone(), None),
            Referrer::NoReferrer,
        )
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .origin(url.origin())
        .method(method)
        .build();

        let mut resp = Response::new(
            url.clone(),
            ResourceFetchTiming::new(ResourceTimingType::Navigation),
        );
        resp.headers.insert(
            CACHE_CONTROL,
            HeaderValue::from_static("private, max-age=1000"),
        );
        resp.headers
            .insert(CONTENT_LOCATION, HeaderValue::from_static(""));
        *resp.body.lock() = ResponseBody::Done(b"abc".to_vec());
        cache.store(&req_write, &resp).await;

        let req_get = RequestBuilder::new(
            None,
            UrlWithBlobClaim::new(url.clone(), None),
            Referrer::NoReferrer,
        )
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .origin(url.origin())
        .build();
        let cached = cache.construct_response(&req_get, &mut None).await;
        assert!(cached.is_some());
    }
}

#[tokio::test]
async fn no_vary_search_matching() {
    let cache = HttpCache::new(HttpCacheAssignment::Public);
    let make_req = |url_str: &str| {
        let url = ServoUrl::parse(url_str).unwrap();
        RequestBuilder::new(
            None,
            UrlWithBlobClaim::new(url.clone(), None),
            Referrer::NoReferrer,
        )
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .origin(url.origin())
        .build()
    };

    let nvs_header = HeaderName::from_static("no-vary-search");

    // 1. params + except
    let req1 = make_req("https://servo.org/api?dispatch=test&uuid=1&a=1&b=2");
    let mut resp1 = Response::new(
        req1.current_url(),
        ResourceFetchTiming::new(ResourceTimingType::Navigation),
    );
    resp1
        .headers
        .insert(CACHE_CONTROL, HeaderValue::from_static("max-age=10000"));
    resp1.headers.insert(
        nvs_header.clone(),
        HeaderValue::from_static("params, except=(\"dispatch\" \"uuid\")"),
    );
    *resp1.body.lock() = ResponseBody::Done(b"hit1".to_vec());
    cache.store(&req1, &resp1).await;

    assert!(
        cache
            .construct_response(&make_req("https://servo.org/api?dispatch=test&uuid=1"), &mut None)
            .await
            .is_some()
    );
    assert!(
        cache
            .construct_response(&make_req("https://servo.org/api?dispatch=test&uuid=2"), &mut None)
            .await
            .is_none()
    );

    // 2. params list + key-order
    cache.clear();
    let req2 = make_req("https://servo.org/api?utm=x&b=2&a=1");
    let mut resp2 = Response::new(
        req2.current_url(),
        ResourceFetchTiming::new(ResourceTimingType::Navigation),
    );
    resp2
        .headers
        .insert(CACHE_CONTROL, HeaderValue::from_static("max-age=10000"));
    resp2.headers.insert(
        nvs_header.clone(),
        HeaderValue::from_static("params=(\"utm\"), key-order"),
    );
    *resp2.body.lock() = ResponseBody::Done(b"hit2".to_vec());
    cache.store(&req2, &resp2).await;

    assert!(
        cache
            .construct_response(&make_req("https://servo.org/api?a=1&b=2&utm=y"), &mut None)
            .await
            .is_some()
    );
    assert!(
        cache
            .construct_response(&make_req("https://servo.org/api?a=1&b=99&utm=y"), &mut None)
            .await
            .is_none()
    );

    // 3. Invalid params list + except falls back to exact match.
    cache.clear();
    let req3 = make_req("https://servo.org/api?a=1");
    let mut resp3 = Response::new(
        req3.current_url(),
        ResourceFetchTiming::new(ResourceTimingType::Navigation),
    );
    resp3
        .headers
        .insert(CACHE_CONTROL, HeaderValue::from_static("max-age=10000"));
    resp3.headers.insert(
        nvs_header,
        HeaderValue::from_static("params=(\"a\"), except=(\"b\")"),
    );
    *resp3.body.lock() = ResponseBody::Done(b"hit3".to_vec());
    cache.store(&req3, &resp3).await;

    assert!(
        cache
            .construct_response(&make_req("https://servo.org/api?a=2"), &mut None)
            .await
            .is_none()
    );
}
