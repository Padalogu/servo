/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use servo_base::generic_channel::{self, GenericCallback};
use servo_url::ServoUrl;
use storage::CacheStorageThreadFactory;
use storage_traits::cache_storage::{
    CacheQueryParams, CacheStorageThreadHandle, CacheStorageThreadMessage,
    CacheStorageThreadResponse, CachedHttpEntry, CachedResponseType,
};
use storage_traits::client_storage::{ClientStorageThreadHandle, StorageProxyMap};

fn dummy_proxy() -> StorageProxyMap {
    let (tx, _rx) = generic_channel::channel().unwrap();
    StorageProxyMap {
        bottle_id: 1,
        handle: ClientStorageThreadHandle::new(tx),
    }
}

fn send_and_recv(
    handle: &CacheStorageThreadHandle,
    build: impl FnOnce(GenericCallback<CacheStorageThreadResponse>) -> CacheStorageThreadMessage,
) -> CacheStorageThreadResponse {
    let (tx, rx) = generic_channel::channel().unwrap();
    let callback = GenericCallback::new(move |msg| {
        if let Ok(resp) = msg {
            let _ = tx.send(resp);
        }
    })
    .unwrap();
    handle.send(build(callback)).unwrap();
    rx.recv().unwrap()
}

fn shutdown(handle: &CacheStorageThreadHandle) {
    let (sender, receiver) = generic_channel::channel().unwrap();
    handle
        .send(CacheStorageThreadMessage::Exit(sender))
        .unwrap();
    receiver.recv().unwrap();

    // Workaround for https://github.com/servo/servo/issues/32912
    #[cfg(windows)]
    std::thread::sleep(std::time::Duration::from_millis(1000));
}

fn sample_entry(url: &str, method: &str, vary: Option<&str>, req_accept: Option<&str>, body: &[u8]) -> CachedHttpEntry {
    let mut request_headers = Vec::new();
    if let Some(val) = req_accept {
        request_headers.push(("accept".to_owned(), val.as_bytes().to_vec()));
    }
    let mut response_headers = vec![("content-type".to_owned(), b"application/octet-stream".to_vec())];
    if let Some(v) = vary {
        response_headers.push(("Vary".to_owned(), v.as_bytes().to_vec()));
    }
    CachedHttpEntry {
        request_url: url.to_owned(),
        request_method: method.to_owned(),
        request_headers,
        request_reload_navigation: false,
        request_history_navigation: false,
        response_url: url.to_owned(),
        response_status: 200,
        response_status_text: b"OK".to_vec(),
        response_headers,
        response_body: body.to_vec(),
        response_type: CachedResponseType::Default,
        response_has_body: !body.is_empty(),
    }
}

#[test]
fn test_exit() {
    let handle: CacheStorageThreadHandle = CacheStorageThreadFactory::new(None, false);
    shutdown(&handle);
}

#[test]
fn test_cache_storage_query_persistence_quota_and_site_clear() {
    let temp = tempfile::tempdir().unwrap();
    let origin = ServoUrl::parse("https://discord.com/invite/abc").unwrap().origin();
    let other_origin = ServoUrl::parse("https://example.org/").unwrap().origin();

    {
        let handle: CacheStorageThreadHandle =
            CacheStorageThreadFactory::new(Some(temp.path().to_path_buf()), false);

        assert!(matches!(
            send_and_recv(&handle, |callback| CacheStorageThreadMessage::OpenCache {
                op_id: 1,
                cache_name: "libdiscore".to_owned(),
                callback,
                proxy: dummy_proxy(),
                origin: origin.clone(),
            }),
            CacheStorageThreadResponse::OpenCacheResult { op_id: 1, result: Ok(()), .. }
        ));

        assert!(matches!(
            send_and_recv(&handle, |callback| CacheStorageThreadMessage::HasCache {
                op_id: 2,
                cache_name: "libdiscore".to_owned(),
                callback,
                proxy: dummy_proxy(),
                origin: origin.clone(),
            }),
            CacheStorageThreadResponse::HasCacheResult { op_id: 2, result: Ok(true) }
        ));

        let entry1 = sample_entry(
            "https://discord.com/assets/worker.wasm?v=1",
            "GET",
            Some("Accept"),
            Some("application/wasm"),
            b"wasm-v1",
        );
        let entry2 = sample_entry(
            "https://discord.com/assets/data.json",
            "GET",
            None,
            None,
            b"{\"ok\":true}",
        );

        assert!(matches!(
            send_and_recv(&handle, |callback| CacheStorageThreadMessage::Put {
                op_id: 3,
                cache_name: "libdiscore".to_owned(),
                cache_id: None,
                entries: vec![entry1, entry2],
                callback,
                origin: origin.clone(),
            }),
            CacheStorageThreadResponse::PutResult { op_id: 3, result: Ok(()) }
        ));

        // Vary mismatch should return None when ignore_vary is false, and Some when ignore_vary is true.
        match send_and_recv(&handle, |callback| CacheStorageThreadMessage::Match {
            op_id: 4,
            cache_name: "libdiscore".to_owned(),
            cache_id: None,
            request_url: "https://discord.com/assets/worker.wasm?v=1#frag".to_owned(),
            request_method: "GET".to_owned(),
            request_headers: vec![("accept".to_owned(), b"text/plain".to_vec())],
            query: CacheQueryParams::default(),
            callback,
            origin: origin.clone(),
        }) {
            CacheStorageThreadResponse::MatchResult { op_id: 4, result: Ok(None) } => {},
            other => panic!("unexpected Vary mismatch result: {other:?}"),
        }

        match send_and_recv(&handle, |callback| CacheStorageThreadMessage::Match {
            op_id: 5,
            cache_name: "libdiscore".to_owned(),
            cache_id: None,
            request_url: "https://discord.com/assets/worker.wasm?other=2".to_owned(),
            request_method: "POST".to_owned(),
            request_headers: vec![("accept".to_owned(), b"text/plain".to_vec())],
            query: CacheQueryParams {
                ignore_search: true,
                ignore_method: true,
                ignore_vary: true,
            },
            callback,
            origin: origin.clone(),
        }) {
            CacheStorageThreadResponse::MatchResult {
                op_id: 5,
                result: Ok(Some(matched)),
            } => assert_eq!(matched.response_body, b"wasm-v1"),
            other => panic!("unexpected ignore_* match result: {other:?}"),
        }

        // StorageMatch across caches and unknown cache_name
        match send_and_recv(&handle, |callback| CacheStorageThreadMessage::StorageMatch {
            op_id: 6,
            request_url: "https://discord.com/assets/data.json".to_owned(),
            request_method: "GET".to_owned(),
            request_headers: Vec::new(),
            query: CacheQueryParams::default(),
            cache_name: Some("missing".to_owned()),
            callback,
            origin: origin.clone(),
        }) {
            CacheStorageThreadResponse::MatchResult { op_id: 6, result: Ok(None) } => {},
            other => panic!("unexpected StorageMatch missing result: {other:?}"),
        }

        match send_and_recv(&handle, |callback| CacheStorageThreadMessage::StorageMatch {
            op_id: 7,
            request_url: "https://discord.com/assets/data.json".to_owned(),
            request_method: "GET".to_owned(),
            request_headers: Vec::new(),
            query: CacheQueryParams::default(),
            cache_name: None,
            callback,
            origin: origin.clone(),
        }) {
            CacheStorageThreadResponse::MatchResult {
                op_id: 7,
                result: Ok(Some(matched)),
            } => assert_eq!(matched.response_body, b"{\"ok\":true}"),
            other => panic!("unexpected StorageMatch any result: {other:?}"),
        }

        // Replace existing entry in place
        let updated_entry2 = sample_entry(
            "https://discord.com/assets/data.json",
            "GET",
            None,
            None,
            b"{\"ok\":2}",
        );
        assert!(matches!(
            send_and_recv(&handle, |callback| CacheStorageThreadMessage::Put {
                op_id: 8,
                cache_name: "libdiscore".to_owned(),
                cache_id: None,
                entries: vec![updated_entry2],
                callback,
                origin: origin.clone(),
            }),
            CacheStorageThreadResponse::PutResult { op_id: 8, result: Ok(()) }
        ));

        match send_and_recv(&handle, |callback| CacheStorageThreadMessage::MatchAll {
            op_id: 9,
            cache_name: "libdiscore".to_owned(),
            cache_id: None,
            request_url: Some("https://discord.com/assets/data.json".to_owned()),
            request_method: "GET".to_owned(),
            request_headers: Vec::new(),
            query: CacheQueryParams::default(),
            callback,
            origin: origin.clone(),
        }) {
            CacheStorageThreadResponse::MatchAllResult { op_id: 9, result: Ok(items) } => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].response_body, b"{\"ok\":2}");
            },
            other => panic!("unexpected MatchAll result: {other:?}"),
        }

        // Oversized entry (>16 MiB) must be rejected with QuotaExceededError
        let oversized = sample_entry(
            "https://discord.com/assets/huge.bin",
            "GET",
            None,
            None,
            &vec![0u8; 17 * 1024 * 1024],
        );
        match send_and_recv(&handle, |callback| CacheStorageThreadMessage::Put {
            op_id: 10,
            cache_name: "libdiscore".to_owned(),
            cache_id: None,
            entries: vec![oversized],
            callback,
            origin: origin.clone(),
        }) {
            CacheStorageThreadResponse::PutResult { op_id: 10, result: Err(err) } => {
                assert_eq!(err, "QuotaExceededError");
            },
            other => panic!("expected QuotaExceededError, got {other:?}"),
        }

        // Also seed another origin to ensure ClearDataForSites only clears matching site
        assert!(matches!(
            send_and_recv(&handle, |callback| CacheStorageThreadMessage::OpenCache {
                op_id: 11,
                cache_name: "other".to_owned(),
                callback,
                proxy: dummy_proxy(),
                origin: other_origin.clone(),
            }),
            CacheStorageThreadResponse::OpenCacheResult { op_id: 11, result: Ok(()), .. }
        ));

        shutdown(&handle);
    }

    // Re-open from the same persistent config_dir and verify caches_v1.json reload + ClearDataForSites
    let handle2: CacheStorageThreadHandle =
        CacheStorageThreadFactory::new(Some(temp.path().to_path_buf()), false);

    match send_and_recv(&handle2, |callback| CacheStorageThreadMessage::StorageKeys {
        op_id: 12,
        callback,
        origin: origin.clone(),
    }) {
        CacheStorageThreadResponse::StorageKeysResult { op_id: 12, result: Ok(keys) } => {
            assert_eq!(keys, vec!["libdiscore".to_owned()]);
        },
        other => panic!("unexpected reloaded StorageKeys: {other:?}"),
    }

    match send_and_recv(&handle2, |callback| CacheStorageThreadMessage::Match {
        op_id: 13,
        cache_name: "libdiscore".to_owned(),
        cache_id: None,
        request_url: "https://discord.com/assets/data.json".to_owned(),
        request_method: "GET".to_owned(),
        request_headers: Vec::new(),
        query: CacheQueryParams::default(),
        callback,
        origin: origin.clone(),
    }) {
        CacheStorageThreadResponse::MatchResult {
            op_id: 13,
            result: Ok(Some(matched)),
        } => assert_eq!(matched.response_body, b"{\"ok\":2}"),
        other => panic!("unexpected reloaded Match: {other:?}"),
    }

    let (clear_tx, clear_rx) = generic_channel::channel().unwrap();
    handle2
        .send(CacheStorageThreadMessage::ClearDataForSites {
            sites: vec!["discord.com".to_owned()],
            sender: clear_tx,
        })
        .unwrap();
    clear_rx.recv().unwrap();

    match send_and_recv(&handle2, |callback| CacheStorageThreadMessage::StorageKeys {
        op_id: 14,
        callback,
        origin: origin.clone(),
    }) {
        CacheStorageThreadResponse::StorageKeysResult { op_id: 14, result: Ok(keys) } => {
            assert!(keys.is_empty());
        },
        other => panic!("unexpected post-clear StorageKeys for discord: {other:?}"),
    }

    match send_and_recv(&handle2, |callback| CacheStorageThreadMessage::StorageKeys {
        op_id: 15,
        callback,
        origin: other_origin,
    }) {
        CacheStorageThreadResponse::StorageKeysResult { op_id: 15, result: Ok(keys) } => {
            assert_eq!(keys, vec!["other".to_owned()]);
        },
        other => panic!("unexpected post-clear StorageKeys for other_origin: {other:?}"),
    }

    shutdown(&handle2);
}
