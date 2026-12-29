/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::time::{Duration, SystemTime};

use net::cookie::{CookieRequestContext, SameSiteContext, ServoCookie};
use net::cookie_storage::CookieStorage;
use net_traits::CookieSource;
use net_traits::pub_domains::Site;
use servo_url::ServoUrl;
use time::macros::datetime;

#[test]
fn test_domain_match() {
    assert!(ServoCookie::domain_match("foo.com", "foo.com"));
    assert!(ServoCookie::domain_match("bar.foo.com", "foo.com"));
    assert!(ServoCookie::domain_match("baz.bar.foo.com", "foo.com"));

    assert!(!ServoCookie::domain_match("bar.foo.com", "bar.com"));
    assert!(!ServoCookie::domain_match("bar.com", "baz.bar.com"));
    assert!(!ServoCookie::domain_match("foo.com", "bar.com"));

    assert!(!ServoCookie::domain_match("bar.com", "bbar.com"));

    assert!(ServoCookie::domain_match("FOO.com", "foo.com"));
    assert!(ServoCookie::domain_match("foo.com", "FOO.COM"));
    assert!(ServoCookie::domain_match("BAR.foo.com", "foo.com"));
    assert!(ServoCookie::domain_match("bar.FOO.com", "FOO.COM"));
    assert!(!ServoCookie::domain_match("bar.foo.com", "BAR.COM"));
    assert!(!ServoCookie::domain_match("foo.com", "BAR.COM"));
    assert!(!ServoCookie::domain_match("bar.com", "BBAR.COM"));

    assert!(ServoCookie::domain_match("235.132.2.3", "235.132.2.3"));
    assert!(!ServoCookie::domain_match("235.132.2.3", "1.1.1.1"));
    assert!(!ServoCookie::domain_match("235.132.2.3", ".2.3"));
}

#[test]
fn test_path_match() {
    assert!(ServoCookie::path_match("/", "/"));
    assert!(ServoCookie::path_match("/index.html", "/"));
    assert!(ServoCookie::path_match("/w/index.html", "/"));
    assert!(ServoCookie::path_match("/w/index.html", "/w/index.html"));
    assert!(ServoCookie::path_match("/w/index.html", "/w/"));
    assert!(ServoCookie::path_match("/w/index.html", "/w"));

    assert!(!ServoCookie::path_match("/", "/w/"));
    assert!(!ServoCookie::path_match("/a", "/w/"));
    assert!(!ServoCookie::path_match("/", "/w"));
    assert!(!ServoCookie::path_match("/w/index.html", "/w/index"));
    assert!(!ServoCookie::path_match("/windex.html", "/w/"));
    assert!(!ServoCookie::path_match("/windex.html", "/w"));
}

#[test]
fn test_default_path() {
    assert_eq!(&*ServoCookie::default_path("/foo/bar/baz/"), "/foo/bar/baz");
    assert_eq!(&*ServoCookie::default_path("/foo/bar/baz"), "/foo/bar");
    assert_eq!(&*ServoCookie::default_path("/foo/"), "/foo");
    assert_eq!(&*ServoCookie::default_path("/foo"), "/");
    assert_eq!(&*ServoCookie::default_path("/"), "/");
    assert_eq!(&*ServoCookie::default_path(""), "/");
    assert_eq!(&*ServoCookie::default_path("foo"), "/");
}

#[test]
fn fn_cookie_constructor() {
    use net_traits::CookieSource;

    let url = &ServoUrl::parse("http://example.com/foo").unwrap();

    let gov_url = &ServoUrl::parse("http://gov.ac/foo").unwrap();
    // cookie name/value test
    assert!(cookie::Cookie::parse(" baz ").is_err());
    assert!(cookie::Cookie::parse(" = bar  ").is_err());
    assert!(cookie::Cookie::parse(" baz = ").is_ok());

    // cookie domains test
    let cookie = cookie::Cookie::parse(" baz = bar; Domain =  ").unwrap();
    assert!(ServoCookie::new_wrapped(cookie.clone(), url, CookieSource::HTTP).is_some());
    let cookie = ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).unwrap();
    assert_eq!(&**cookie.cookie.domain().as_ref().unwrap(), "example.com");

    // cookie public domains test
    let cookie = cookie::Cookie::parse(" baz = bar; Domain =  gov.ac").unwrap();
    assert!(ServoCookie::new_wrapped(cookie.clone(), url, CookieSource::HTTP).is_none());
    assert!(ServoCookie::new_wrapped(cookie, gov_url, CookieSource::HTTP).is_some());

    // public domain test is case-insensitive
    let sub_gov_url = &ServoUrl::parse("http://example.gov.ac/foo").unwrap();
    let cookie = cookie::Cookie::parse(" baz = bar; Domain =  GOV.AC").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, sub_gov_url, CookieSource::HTTP).is_none());

    // large negative Max-Age should clamp to zero without panicking
    let mut neg_cookie = cookie::Cookie::new("neg", "val");
    neg_cookie.set_max_age(time::Duration::MIN);
    let wrapped = ServoCookie::new_wrapped(neg_cookie, url, CookieSource::HTTP).unwrap();
    assert_eq!(wrapped.cookie.max_age(), Some(time::Duration::ZERO));

    // cookie domain matching test
    let cookie = cookie::Cookie::parse(" baz = bar ; Secure; Domain = bazample.com").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let cookie = cookie::Cookie::parse(" baz = bar ; Secure; Path = /foo/bar/").unwrap();
    assert!(
        ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none(),
        "Cookie with \"Secure\" attribute from non-secure source should be rejected"
    );

    let cookie = cookie::Cookie::parse(" baz = bar ; HttpOnly").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::NonHTTP).is_none());

    let secure_url = &ServoUrl::parse("https://example.com/foo").unwrap();
    let cookie = cookie::Cookie::parse(" baz = bar ; Secure; Path = /foo/bar/").unwrap();
    let cookie = ServoCookie::new_wrapped(cookie, secure_url, CookieSource::HTTP).unwrap();
    assert_eq!(cookie.cookie.value(), "bar");
    assert_eq!(cookie.cookie.name(), "baz");
    assert!(cookie.cookie.secure().unwrap_or(false));
    assert_eq!(&cookie.cookie.path().as_ref().unwrap()[..], "/foo/bar/");
    assert_eq!(&cookie.cookie.domain().as_ref().unwrap()[..], "example.com");
    assert!(cookie.host_only);

    let u = &ServoUrl::parse("http://example.com/foobar").unwrap();
    let cookie = cookie::Cookie::parse("foobar=value;path=/").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, u, CookieSource::HTTP).is_some());

    let cookie = cookie::Cookie::parse("foo=bar; max-age=99999999999999999999999999999").unwrap();
    let cookie = ServoCookie::new_wrapped(cookie, u, CookieSource::HTTP).unwrap();
    assert!(
        cookie
            .expiry_time
            .is_some_and(|exp| exp < SystemTime::now() + Duration::from_secs(401 * 24 * 60 * 60))
    );
}

#[test]
fn test_cookie_secure_prefix() {
    let url = &ServoUrl::parse("https://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Secure-SID=12345").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let url = &ServoUrl::parse("http://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Secure-SID=12345; Secure").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let url = &ServoUrl::parse("https://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Secure-SID=12345; Secure").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_some());

    let url = &ServoUrl::parse("https://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Secure-SID=12345; Domain=example.com").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let url = &ServoUrl::parse("http://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Secure-SID=12345; Secure; Domain=example.com").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let url = &ServoUrl::parse("https://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Secure-SID=12345; Secure; Domain=example.com").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_some());
}

#[test]
fn test_cookie_host_prefix() {
    let url = &ServoUrl::parse("https://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Host-SID=12345").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let url = &ServoUrl::parse("http://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Host-SID=12345; Secure").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let url = &ServoUrl::parse("https://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Host-SID=12345; Secure").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let url = &ServoUrl::parse("https://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Host-SID=12345; Domain=example.com").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let url = &ServoUrl::parse("https://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Host-SID=12345; Domain=example.com; Path=/").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let url = &ServoUrl::parse("http://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Host-SID=12345; Secure; Domain=example.com").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let url = &ServoUrl::parse("https://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Host-SID=12345; Secure; Domain=example.com").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let url = &ServoUrl::parse("https://example.com").unwrap();
    let cookie =
        cookie::Cookie::parse("__Host-SID=12345; Secure; Domain=example.com; Path=/").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let url = &ServoUrl::parse("https://example.com").unwrap();
    let cookie = cookie::Cookie::parse("__Host-SID=12345; Secure; Path=/").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_some());

    let cookie = cookie::Cookie::parse("__Host-SID=12345; Secure; Path=").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());

    let cookie = cookie::Cookie::parse("__Host-SID=12345; Secure; Path").unwrap();
    assert!(ServoCookie::new_wrapped(cookie, url, CookieSource::HTTP).is_none());
}

#[test]
fn test_cookie_http_and_host_http_prefixes() {
    let https_url = &ServoUrl::parse("https://example.com/cookies/").unwrap();
    let http_url = &ServoUrl::parse("http://example.com/cookies/").unwrap();

    // __Http- requires both Secure and HttpOnly.
    assert!(
        ServoCookie::from_cookie_string("__Http-a=1; Path=/", https_url, CookieSource::NonHTTP)
            .is_none()
    );
    assert!(
        ServoCookie::from_cookie_string(
            "__Http-a=1; Secure; Path=/",
            https_url,
            CookieSource::NonHTTP
        )
        .is_none()
    );
    assert!(
        ServoCookie::from_cookie_string(
            "__Http-a=1; Path=/; HttpOnly",
            https_url,
            CookieSource::HTTP
        )
        .is_none()
    );
    assert!(
        ServoCookie::from_cookie_string(
            "__Http-a=1; Secure; Path=/",
            https_url,
            CookieSource::HTTP
        )
        .is_none()
    );
    assert!(
        ServoCookie::from_cookie_string(
            "__Http-a=1; Secure; Path=/; HttpOnly",
            http_url,
            CookieSource::HTTP
        )
        .is_none()
    );
    assert!(
        ServoCookie::from_cookie_string(
            "__Http-a=1; Secure; Path=/cookies/; HttpOnly",
            https_url,
            CookieSource::HTTP
        )
        .is_some()
    );

    // __Host-Http- requires Secure, HttpOnly, host-only, and explicit Path=/.
    assert!(
        ServoCookie::from_cookie_string(
            "__Host-Http-a=1; Secure; Path=/",
            https_url,
            CookieSource::NonHTTP
        )
        .is_none()
    );
    assert!(
        ServoCookie::from_cookie_string(
            "__Host-Http-a=1; Secure; Path=/",
            https_url,
            CookieSource::HTTP
        )
        .is_none()
    );
    assert!(
        ServoCookie::from_cookie_string(
            "__Host-Http-a=1; Secure; Path=/cookies/; HttpOnly",
            https_url,
            CookieSource::HTTP
        )
        .is_none()
    );
    assert!(
        ServoCookie::from_cookie_string(
            "__Host-Http-a=1; Secure; Path=/; Domain=example.com; HttpOnly",
            https_url,
            CookieSource::HTTP
        )
        .is_none()
    );
    assert!(
        ServoCookie::from_cookie_string(
            "__Host-Http-a=1; Secure; Path=/; HttpOnly",
            https_url,
            CookieSource::HTTP
        )
        .is_some()
    );
}

fn delay_to_ensure_different_timestamp() {
    use std::thread;
    use std::time::Duration;

    // time::now()'s resolution on some platforms isn't granular enought to ensure
    // that two back-to-back calls to Cookie::new_wrapped generate different timestamps .
    thread::sleep(Duration::from_millis(500));
}

#[test]
fn test_sort_order() {
    use std::cmp::Ordering;

    let url = &ServoUrl::parse("http://example.com/foo").unwrap();
    let a_wrapped = cookie::Cookie::parse("baz=bar; Path=/foo/bar/").unwrap();
    let a = ServoCookie::new_wrapped(a_wrapped.clone(), url, CookieSource::HTTP).unwrap();
    delay_to_ensure_different_timestamp();
    let a_prime = ServoCookie::new_wrapped(a_wrapped, url, CookieSource::HTTP).unwrap();
    let b = cookie::Cookie::parse("baz=bar;Path=/foo/bar/baz/").unwrap();
    let b = ServoCookie::new_wrapped(b, url, CookieSource::HTTP).unwrap();

    assert!(b.cookie.path().as_ref().unwrap().len() > a.cookie.path().as_ref().unwrap().len());
    assert_eq!(CookieStorage::cookie_comparator(&a, &b), Ordering::Greater);
    assert_eq!(CookieStorage::cookie_comparator(&b, &a), Ordering::Less);
    assert_eq!(
        CookieStorage::cookie_comparator(&a, &a_prime),
        Ordering::Less
    );
    assert_eq!(
        CookieStorage::cookie_comparator(&a_prime, &a),
        Ordering::Greater
    );
    assert_eq!(CookieStorage::cookie_comparator(&a, &a), Ordering::Equal);
}

fn add_cookie_to_storage(storage: &mut CookieStorage, url: &ServoUrl, cookie_str: &str) {
    let source = CookieSource::HTTP;
    let cookie = cookie::Cookie::parse(cookie_str.to_owned()).unwrap();
    let cookie = ServoCookie::new_wrapped(cookie, url, source).unwrap();
    storage.push(cookie, url, source);
}

fn assert_ip_cookie_bucket_collision_eviction(ip_a: &str, ip_b: &str) {
    let mut storage = CookieStorage::new(5);
    let ip_a = ServoUrl::parse(ip_a).unwrap();
    let ip_b = ServoUrl::parse(ip_b).unwrap();
    let source = CookieSource::HTTP;

    for i in 1..=3 {
        add_cookie_to_storage(&mut storage, &ip_a, &format!("a{i}=val{i}"));
    }

    for i in 1..=5 {
        add_cookie_to_storage(&mut storage, &ip_b, &format!("b{i}=val{i}"));
    }

    let cookies_a = storage.cookies_for_url(&ip_a, source).unwrap();
    assert_eq!(cookies_a.split("; ").count(), 3);
    for i in 1..=3 {
        assert!(cookies_a.contains(&format!("a{i}=val{i}")));
    }
}

#[test]
fn test_ip_cookie_bucket_collision_eviction() {
    assert_ip_cookie_bucket_collision_eviction("http://192.168.0.1/path", "http://10.0.0.1/path");
    assert_ip_cookie_bucket_collision_eviction(
        "http://[2001:db8::1]/path",
        "http://[2001:db8::2]/path",
    );
}

#[test]
fn test_insecure_cookies_cannot_evict_secure_cookie() {
    let mut storage = CookieStorage::new(5);
    let secure_url = ServoUrl::parse("https://home.example.org:8888/cookie-parser?0001").unwrap();
    let source = CookieSource::HTTP;
    let mut cookies = Vec::new();

    cookies.push(cookie::Cookie::parse("foo=bar; Secure; Domain=home.example.org").unwrap());
    cookies.push(cookie::Cookie::parse("foo2=bar; Secure; Domain=.example.org").unwrap());
    cookies.push(cookie::Cookie::parse("foo3=bar; Secure; Path=/foo").unwrap());
    cookies.push(cookie::Cookie::parse("foo4=bar; Secure; Path=/foo/bar").unwrap());

    for bare_cookie in cookies {
        let cookie = ServoCookie::new_wrapped(bare_cookie, &secure_url, source).unwrap();
        storage.push(cookie, &secure_url, source);
    }

    let insecure_url = ServoUrl::parse("http://home.example.org:8888/cookie-parser?0001").unwrap();

    add_cookie_to_storage(
        &mut storage,
        &insecure_url,
        "foo=value; Domain=home.example.org",
    );
    add_cookie_to_storage(
        &mut storage,
        &insecure_url,
        "foo2=value; Domain=.example.org",
    );
    add_cookie_to_storage(&mut storage, &insecure_url, "foo3=value; Path=/foo/bar");
    add_cookie_to_storage(&mut storage, &insecure_url, "foo4=value; Path=/foo");

    let source = CookieSource::HTTP;
    assert_eq!(
        storage.cookies_for_url(&secure_url, source).unwrap(),
        "foo=bar; foo2=bar"
    );

    let url =
        ServoUrl::parse("https://home.example.org:8888/foo/cookie-parser-result?0001").unwrap();
    let source = CookieSource::HTTP;
    assert_eq!(
        storage.cookies_for_url(&url, source).unwrap(),
        "foo3=bar; foo4=value; foo=bar; foo2=bar"
    );

    let url =
        ServoUrl::parse("https://home.example.org:8888/foo/bar/cookie-parser-result?0001").unwrap();
    let source = CookieSource::HTTP;
    assert_eq!(
        storage.cookies_for_url(&url, source).unwrap(),
        "foo4=bar; foo3=bar; foo4=value; foo=bar; foo2=bar"
    );
}

#[test]
fn test_secure_cookies_eviction() {
    let mut storage = CookieStorage::new(5);
    let url = ServoUrl::parse("https://home.example.org:8888/cookie-parser?0001").unwrap();
    let source = CookieSource::HTTP;
    let mut cookies = Vec::new();

    cookies.push(cookie::Cookie::parse("foo=bar; Secure; Domain=home.example.org").unwrap());
    cookies.push(cookie::Cookie::parse("foo2=bar; Secure; Domain=.example.org").unwrap());
    cookies.push(cookie::Cookie::parse("foo3=bar; Secure; Path=/foo").unwrap());
    cookies.push(cookie::Cookie::parse("foo4=bar; Secure; Path=/foo/bar").unwrap());

    for bare_cookie in cookies {
        let cookie = ServoCookie::new_wrapped(bare_cookie, &url, source).unwrap();
        storage.push(cookie, &url, source);
    }

    add_cookie_to_storage(&mut storage, &url, "foo=value; Domain=home.example.org");
    add_cookie_to_storage(&mut storage, &url, "foo2=value; Domain=.example.org");
    add_cookie_to_storage(&mut storage, &url, "foo3=value; Path=/foo/bar");
    add_cookie_to_storage(&mut storage, &url, "foo4=value; Path=/foo");

    let source = CookieSource::HTTP;
    assert_eq!(storage.cookies_for_url(&url, source).unwrap(), "foo2=value");

    let url =
        ServoUrl::parse("https://home.example.org:8888/foo/cookie-parser-result?0001").unwrap();
    let source = CookieSource::HTTP;
    assert_eq!(
        storage.cookies_for_url(&url, source).unwrap(),
        "foo3=bar; foo4=value; foo2=value"
    );

    let url =
        ServoUrl::parse("https://home.example.org:8888/foo/bar/cookie-parser-result?0001").unwrap();
    let source = CookieSource::HTTP;
    assert_eq!(
        storage.cookies_for_url(&url, source).unwrap(),
        "foo4=bar; foo3=value; foo3=bar; foo4=value; foo2=value"
    );
}

#[test]
fn test_secure_cookies_eviction_non_http_source() {
    let mut storage = CookieStorage::new(5);
    let url = ServoUrl::parse("https://home.example.org:8888/cookie-parser?0001").unwrap();
    let source = CookieSource::NonHTTP;
    let mut cookies = Vec::new();

    cookies.push(cookie::Cookie::parse("foo=bar; Secure; Domain=home.example.org").unwrap());
    cookies.push(cookie::Cookie::parse("foo2=bar; Secure; Domain=.example.org").unwrap());
    cookies.push(cookie::Cookie::parse("foo3=bar; Secure; Path=/foo").unwrap());
    cookies.push(cookie::Cookie::parse("foo4=bar; Secure; Path=/foo/bar").unwrap());

    for bare_cookie in cookies {
        let cookie = ServoCookie::new_wrapped(bare_cookie, &url, source).unwrap();
        storage.push(cookie, &url, source);
    }

    add_cookie_to_storage(&mut storage, &url, "foo=value; Domain=home.example.org");
    add_cookie_to_storage(&mut storage, &url, "foo2=value; Domain=.example.org");
    add_cookie_to_storage(&mut storage, &url, "foo3=value; Path=/foo/bar");
    add_cookie_to_storage(&mut storage, &url, "foo4=value; Path=/foo");

    let source = CookieSource::HTTP;
    assert_eq!(storage.cookies_for_url(&url, source).unwrap(), "foo2=value");

    let url =
        ServoUrl::parse("https://home.example.org:8888/foo/cookie-parser-result?0001").unwrap();
    let source = CookieSource::HTTP;
    assert_eq!(
        storage.cookies_for_url(&url, source).unwrap(),
        "foo3=bar; foo4=value; foo2=value"
    );

    let url =
        ServoUrl::parse("https://home.example.org:8888/foo/bar/cookie-parser-result?0001").unwrap();
    let source = CookieSource::HTTP;
    assert_eq!(
        storage.cookies_for_url(&url, source).unwrap(),
        "foo4=bar; foo3=value; foo3=bar; foo4=value; foo2=value"
    );
}

fn add_retrieve_cookies(
    set_location: &str,
    set_cookies: &[String],
    final_location: &str,
) -> String {
    let mut storage = CookieStorage::new(5);
    let url = ServoUrl::parse(set_location).unwrap();
    let source = CookieSource::HTTP;

    // Add all cookies to the store
    for str_cookie in set_cookies {
        let cookie = ServoCookie::from_cookie_string(str_cookie, &url, source).unwrap();
        storage.push(cookie, &url, source);
    }

    // Get cookies for the test location
    let url = ServoUrl::parse(final_location).unwrap();
    storage
        .cookies_for_url(&url, source)
        .unwrap_or(String::new())
}

#[test]
fn test_cookie_eviction_expired() {
    let mut vec = Vec::new();
    for i in 1..6 {
        let st = format!(
            "extra{}=bar; Secure; expires=Sun, 18-Apr-2000 21:06:29 GMT",
            i
        );
        vec.push(st);
    }
    vec.push("foo=bar; Secure; expires=Sun, 18-Apr-2127 21:06:29 GMT".to_owned());
    let r = add_retrieve_cookies(
        "https://home.example.org:8888/cookie-parser?0001",
        &vec,
        "https://home.example.org:8888/cookie-parser-result?0001",
    );
    assert_eq!(&r, "foo=bar");
}

#[test]
fn test_cookie_eviction_all_secure_one_nonsecure() {
    let mut vec = Vec::new();
    for i in 1..5 {
        let st = format!(
            "extra{}=bar; Secure; expires=Sun, 18-Apr-2126 21:06:29 GMT",
            i
        );
        vec.push(st);
    }
    vec.push("foo=bar; expires=Sun, 18-Apr-2126 21:06:29 GMT".to_owned());
    vec.push("foo2=bar; Secure; expires=Sun, 18-Apr-2128 21:06:29 GMT".to_owned());
    let r = add_retrieve_cookies(
        "https://home.example.org:8888/cookie-parser?0001",
        &vec,
        "https://home.example.org:8888/cookie-parser-result?0001",
    );
    assert_eq!(
        &r,
        "extra1=bar; extra2=bar; extra3=bar; extra4=bar; foo2=bar"
    );
}

#[test]
fn test_cookie_eviction_all_secure_new_nonsecure() {
    let mut vec = Vec::new();
    for i in 1..6 {
        let st = format!(
            "extra{}=bar; Secure; expires=Sun, 18-Apr-2126 21:06:29 GMT",
            i
        );
        vec.push(st);
    }
    vec.push("foo=bar; expires=Sun, 18-Apr-2177 21:06:29 GMT".to_owned());
    let r = add_retrieve_cookies(
        "https://home.example.org:8888/cookie-parser?0001",
        &vec,
        "https://home.example.org:8888/cookie-parser-result?0001",
    );
    assert_eq!(
        &r,
        "extra1=bar; extra2=bar; extra3=bar; extra4=bar; extra5=bar"
    );
}

#[test]
fn test_cookie_eviction_all_nonsecure_new_secure() {
    let mut vec = Vec::new();
    for i in 1..6 {
        let st = format!("extra{}=bar; expires=Sun, 18-Apr-2126 21:06:29 GMT", i);
        vec.push(st);
    }
    vec.push("foo=bar; Secure; expires=Sun, 18-Apr-2177 21:06:29 GMT".to_owned());
    let r = add_retrieve_cookies(
        "https://home.example.org:8888/cookie-parser?0001",
        &vec,
        "https://home.example.org:8888/cookie-parser-result?0001",
    );
    assert_eq!(
        &r,
        "extra2=bar; extra3=bar; extra4=bar; extra5=bar; foo=bar"
    );
}

#[test]
fn test_cookie_eviction_all_nonsecure_new_nonsecure() {
    let mut vec = Vec::new();
    for i in 1..6 {
        let st = format!("extra{}=bar; expires=Sun, 18-Apr-2126 21:06:29 GMT", i);
        vec.push(st);
    }
    vec.push("foo=bar; expires=Sun, 18-Apr-2177 21:06:29 GMT".to_owned());
    let r = add_retrieve_cookies(
        "https://home.example.org:8888/cookie-parser?0001",
        &vec,
        "https://home.example.org:8888/cookie-parser-result?0001",
    );
    assert_eq!(
        &r,
        "extra2=bar; extra3=bar; extra4=bar; extra5=bar; foo=bar"
    );
}

#[test]
fn test_parse_date() {
    assert_eq!(
        ServoCookie::parse_date("26 Jun 2024 15:35:10 GMT"), // without day of week
        Some(datetime!(2024-06-26 15:35:10).assume_utc())
    );
    assert_eq!(
        ServoCookie::parse_date("26-Jun-2024 15:35:10 GMT"), // dashed
        Some(datetime!(2024-06-26 15:35:10).assume_utc())
    );
    assert_eq!(
        ServoCookie::parse_date("26 Jun 2024 15:35:10"), // no GMT
        Some(datetime!(2024-06-26 15:35:10).assume_utc())
    );
    assert_eq!(
        ServoCookie::parse_date("26 Jun 24 15:35:10 GMT"), // 2-digit year
        Some(datetime!(2024-06-26 15:35:10).assume_utc())
    );
    assert_eq!(
        ServoCookie::parse_date("26 jun 2024 15:35:10 gmt"), // Lowercase
        Some(datetime!(2024-06-26 15:35:10).assume_utc())
    );
}

#[test]
fn test_clear_storage_for_url_expires_matching_cookies() {
    let mut storage = CookieStorage::new(5);
    let source = CookieSource::HTTP;
    let url = ServoUrl::parse("http://example.com/").unwrap();

    add_cookie_to_storage(&mut storage, &url, "foo=bar");
    assert_eq!(
        storage.cookies_for_url(&url, source).as_deref(),
        Some("foo=bar")
    );

    storage.clear_storage(Some(&url));

    storage.remove_expired_cookies_for_url(&url);
    assert_eq!(storage.cookies_for_url(&url, source), None);
}

#[test]
fn test_clear_storage_without_url_clears_everything() {
    let mut storage = CookieStorage::new(5);
    let source = CookieSource::HTTP;
    let url = ServoUrl::parse("http://example.com/").unwrap();
    let other_url = ServoUrl::parse("http://example.org/").unwrap();

    add_cookie_to_storage(&mut storage, &url, "foo=bar");
    add_cookie_to_storage(&mut storage, &other_url, "baz=qux");

    storage.clear_storage(None);

    assert!(storage.cookie_site_descriptors().is_empty());
    assert_eq!(storage.cookies_for_url(&url, source), None);
    assert_eq!(storage.cookies_for_url(&other_url, source), None);
}

#[test]
fn test_delete_cookie_with_name_expires_only_matching_cookie() {
    let mut storage = CookieStorage::new(5);
    let source = CookieSource::HTTP;
    let url = ServoUrl::parse("http://example.com/").unwrap();

    add_cookie_to_storage(&mut storage, &url, "foo=bar");
    add_cookie_to_storage(&mut storage, &url, "baz=qux");

    storage.delete_cookie_with_name(&url, "foo".to_owned());

    storage.remove_expired_cookies_for_url(&url);
    assert_eq!(
        storage.cookies_for_url(&url, source).as_deref(),
        Some("baz=qux")
    );
}

#[test]
fn test_delete_cookie_with_name_does_not_affect_other_domains() {
    let mut storage = CookieStorage::new(5);
    let source = CookieSource::HTTP;
    let url = ServoUrl::parse("http://example.com/").unwrap();
    let other_url = ServoUrl::parse("http://example.org/").unwrap();

    add_cookie_to_storage(&mut storage, &url, "foo=bar");
    add_cookie_to_storage(&mut storage, &other_url, "foo=bar");

    storage.delete_cookie_with_name(&url, "foo".to_owned());

    storage.remove_all_expired_cookies();
    assert_eq!(storage.cookies_for_url(&url, source), None);
    assert_eq!(
        storage.cookies_for_url(&other_url, source).as_deref(),
        Some("foo=bar")
    );
}

#[test]
fn test_samesite_none_and_partitioned_require_secure_and_roundtrip() {
    let https_url = ServoUrl::parse("https://example.com/").unwrap();
    let http_url = ServoUrl::parse("http://example.com/").unwrap();

    // SameSite=None without Secure is rejected even on HTTPS.
    assert!(
        ServoCookie::from_cookie_string("ss=1; SameSite=None", &https_url, CookieSource::HTTP)
            .is_none()
    );
    // SameSite=None; Secure on HTTP is rejected.
    assert!(
        ServoCookie::from_cookie_string(
            "ss=1; SameSite=None; Secure",
            &http_url,
            CookieSource::HTTP
        )
        .is_none()
    );

    // Partitioned without Secure is rejected even on HTTPS.
    assert!(
        ServoCookie::from_cookie_string("chip=1; Partitioned", &https_url, CookieSource::HTTP)
            .is_none()
    );
    // Partitioned; Secure on HTTP is rejected.
    assert!(
        ServoCookie::from_cookie_string(
            "chip=1; Partitioned; Secure",
            &http_url,
            CookieSource::HTTP
        )
        .is_none()
    );

    // SameSite=None; Partitioned; Secure on HTTPS is accepted.
    let wrapped = ServoCookie::from_cookie_string(
        "sid=abc; Secure; SameSite=None; Partitioned; Path=/",
        &https_url,
        CookieSource::HTTP,
    )
    .expect("valid SameSite=None Partitioned Secure cookie");
    assert_eq!(wrapped.cookie.same_site(), Some(cookie::SameSite::None));
    assert_eq!(wrapped.cookie.partitioned(), Some(true));

    // Verify CookieStorage + JSON persistence roundtrip preserves same_site and partitioned.
    let mut storage = CookieStorage::new(10);
    storage.push(wrapped, &https_url, CookieSource::HTTP);

    let dir = tempfile::tempdir().expect("tempdir");
    servo_base::write_json_to_file(&storage, dir.path(), "cookie_jar.json");
    let mut reloaded = CookieStorage::new(10);
    servo_base::read_json_from_file(&mut reloaded, dir.path(), "cookie_jar.json");

    let cookies: Vec<_> = reloaded
        .cookies_data_for_url(&https_url, CookieSource::HTTP)
        .collect();
    assert_eq!(cookies.len(), 1);
    assert_eq!(cookies[0].name(), "sid");
    assert_eq!(cookies[0].value(), "abc");
    assert_eq!(cookies[0].same_site(), Some(cookie::SameSite::None));
    assert_eq!(cookies[0].partitioned(), Some(true));
}

#[test]
fn test_cookie_size_limit_and_oversized_cleanup() {
    let https_url = ServoUrl::parse("https://www.youtube.com/shorts").unwrap();

    // Exact 4096-byte name + value is accepted (3 + 4093 = 4096).
    let at_limit = format!("st1={}; Path=/; Secure", "a".repeat(4093));
    let valid_cookie =
        ServoCookie::from_cookie_string(&at_limit, &https_url, CookieSource::HTTP)
            .expect("4096-byte cookie should be accepted");

    // 4097-byte name + value is rejected per RFC 6265bis §5.6 (3 + 4094 = 4097).
    let over_limit = format!("st2={}; Path=/; Secure", "b".repeat(4094));
    assert!(
        ServoCookie::from_cookie_string(&over_limit, &https_url, CookieSource::HTTP).is_none(),
        "4097-byte cookie must be rejected by ServoCookie::from_cookie_string"
    );

    // CookieStorage::push also guards against directly constructed oversized cookies.
    let raw_over = cookie::Cookie::parse(format!("ST-big={}", "x".repeat(5000))).unwrap();
    let oversized_wrapped = ServoCookie {
        cookie: raw_over,
        host_only: false,
        persistent: false,
        creation_time: std::time::SystemTime::now(),
        last_access: std::time::SystemTime::now(),
        expiry_time: None,
        partition_key: None,
    };
    let mut storage = CookieStorage::new(150);
    storage.push(valid_cookie.clone(), &https_url, CookieSource::HTTP);
    storage.push(oversized_wrapped, &https_url, CookieSource::HTTP);
    let stored: Vec<_> = storage
        .cookies_data_for_url(&https_url, CookieSource::HTTP)
        .collect();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].name(), "st1");

    // Persisted jars containing a legacy oversized cookie are purged by remove_oversized_cookies().
    let dir = tempfile::tempdir().expect("tempdir");
    servo_base::write_json_to_file(&storage, dir.path(), "cookie_jar.json");
    let jar_path = dir.path().join("cookie_jar.json");
    let raw_json = std::fs::read_to_string(&jar_path).expect("read cookie_jar.json");
    let big_blob = "y".repeat(6000);
    let poisoned_json = raw_json.replace(&"a".repeat(4093), &big_blob);
    std::fs::write(&jar_path, poisoned_json).expect("write poisoned cookie_jar.json");
    let mut poisoned = CookieStorage::new(150);
    servo_base::read_json_from_file(&mut poisoned, dir.path(), "cookie_jar.json");
    assert!(poisoned.remove_oversized_cookies());
    assert!(!poisoned.remove_oversized_cookies());
    assert_eq!(poisoned.cookies_for_url(&https_url, CookieSource::HTTP), None);
}

#[test]
fn test_samesite_retrieval_and_default_lax() {
    let url = ServoUrl::parse("https://example.test/a").unwrap();
    let mut storage = CookieStorage::new(150);

    for header in [
        "strict=1; SameSite=Strict; Path=/",
        "lax=1; SameSite=Lax; Path=/",
        "default=1; Path=/",
        "none=1; SameSite=None; Secure; Path=/",
    ] {
        let cookie = ServoCookie::from_cookie_string(header, &url, CookieSource::HTTP).unwrap();
        storage.push(cookie, &url, CookieSource::HTTP);
    }

    let strict_ctx = CookieRequestContext {
        same_site: SameSiteContext::Strict,
        ..Default::default()
    };
    let lax_ctx = CookieRequestContext {
        same_site: SameSiteContext::Lax,
        ..Default::default()
    };
    let cross_ctx = CookieRequestContext {
        same_site: SameSiteContext::CrossSite,
        ..Default::default()
    };

    let strict_names: Vec<String> = storage
        .cookies_data_for_url_with_context(&url, CookieSource::HTTP, &strict_ctx)
        .map(|c| c.name().to_owned())
        .collect();
    assert_eq!(strict_names.len(), 4);
    assert!(strict_names.contains(&"strict".to_owned()));
    assert!(strict_names.contains(&"lax".to_owned()));
    assert!(strict_names.contains(&"default".to_owned()));
    assert!(strict_names.contains(&"none".to_owned()));

    let lax_names: Vec<String> = storage
        .cookies_data_for_url_with_context(&url, CookieSource::HTTP, &lax_ctx)
        .map(|c| c.name().to_owned())
        .collect();
    assert!(!lax_names.contains(&"strict".to_owned()));
    assert!(lax_names.contains(&"lax".to_owned()));
    assert!(lax_names.contains(&"default".to_owned()));
    assert!(lax_names.contains(&"none".to_owned()));

    assert_eq!(
        storage
            .cookies_for_url_with_context(&url, CookieSource::HTTP, &cross_ctx)
            .as_deref(),
        Some("none=1")
    );
}

#[test]
fn test_samesite_set_cookie_respects_allow_set_same_site() {
    let url = ServoUrl::parse("https://example.test/a").unwrap();
    let cross_subresource_ctx = CookieRequestContext {
        same_site: SameSiteContext::CrossSite,
        allow_set_same_site: false,
        ..Default::default()
    };
    let cross_top_post_ctx = CookieRequestContext {
        same_site: SameSiteContext::CrossSite,
        allow_set_same_site: true,
        ..Default::default()
    };

    assert!(
        ServoCookie::from_cookie_string_with_context(
            "s=1; SameSite=Strict",
            &url,
            CookieSource::HTTP,
            &cross_subresource_ctx,
        )
        .is_none()
    );
    assert!(
        ServoCookie::from_cookie_string_with_context(
            "l=1; SameSite=Lax",
            &url,
            CookieSource::HTTP,
            &cross_subresource_ctx,
        )
        .is_none()
    );
    assert!(
        ServoCookie::from_cookie_string_with_context(
            "d=1",
            &url,
            CookieSource::HTTP,
            &cross_subresource_ctx,
        )
        .is_none()
    );
    assert!(
        ServoCookie::from_cookie_string_with_context(
            "n=1; SameSite=None; Secure",
            &url,
            CookieSource::HTTP,
            &cross_subresource_ctx,
        )
        .is_some()
    );

    assert!(
        ServoCookie::from_cookie_string_with_context(
            "s=1; SameSite=Strict",
            &url,
            CookieSource::HTTP,
            &cross_top_post_ctx,
        )
        .is_some()
    );
    assert!(
        ServoCookie::from_cookie_string_with_context(
            "d=1",
            &url,
            CookieSource::HTTP,
            &cross_top_post_ctx,
        )
        .is_some()
    );
}

#[test]
fn test_partitioned_cookie_storage_isolation_and_removal() {
    let target_url = ServoUrl::parse("https://third.test/api").unwrap();
    let top_a = Site::from_origin(&ServoUrl::parse("https://alpha.test/").unwrap().origin());
    let top_b = Site::from_origin(&ServoUrl::parse("https://beta.test/").unwrap().origin());
    let top_c = Site::from_origin(&ServoUrl::parse("https://gamma.test/").unwrap().origin());

    let ctx_a = CookieRequestContext {
        same_site: SameSiteContext::CrossSite,
        allow_set_same_site: false,
        partition_key: Some(top_a.clone()),
        enforce_partition: true,
    };
    let ctx_b = CookieRequestContext {
        same_site: SameSiteContext::CrossSite,
        allow_set_same_site: false,
        partition_key: Some(top_b.clone()),
        enforce_partition: true,
    };
    let ctx_c = CookieRequestContext {
        same_site: SameSiteContext::CrossSite,
        allow_set_same_site: false,
        partition_key: Some(top_c),
        enforce_partition: true,
    };

    let mut storage = CookieStorage::new(150);

    for (ctx, val) in [(&ctx_a, "fromA"), (&ctx_b, "fromB")] {
        let cookie = ServoCookie::from_cookie_string_with_context(
            &format!("shared={val}; Secure; SameSite=None; Partitioned; Path=/"),
            &target_url,
            CookieSource::HTTP,
            ctx,
        )
        .unwrap();
        storage.push(cookie, &target_url, CookieSource::HTTP);
    }
    let unpartitioned = ServoCookie::from_cookie_string_with_context(
        "shared=global; Secure; SameSite=None; Path=/",
        &target_url,
        CookieSource::HTTP,
        &ctx_a,
    )
    .unwrap();
    storage.push(unpartitioned, &target_url, CookieSource::HTTP);

    let vals_a: Vec<String> = storage
        .cookies_data_for_url_with_context(&target_url, CookieSource::HTTP, &ctx_a)
        .map(|c| c.value().to_owned())
        .collect();
    assert_eq!(vals_a.len(), 2);
    assert!(vals_a.contains(&"fromA".to_owned()));
    assert!(vals_a.contains(&"global".to_owned()));

    let vals_b: Vec<String> = storage
        .cookies_data_for_url_with_context(&target_url, CookieSource::HTTP, &ctx_b)
        .map(|c| c.value().to_owned())
        .collect();
    assert_eq!(vals_b.len(), 2);
    assert!(vals_b.contains(&"fromB".to_owned()));
    assert!(vals_b.contains(&"global".to_owned()));

    let vals_c: Vec<String> = storage
        .cookies_data_for_url_with_context(&target_url, CookieSource::HTTP, &ctx_c)
        .map(|c| c.value().to_owned())
        .collect();
    assert_eq!(vals_c, vec!["global".to_owned()]);

    // Updating partition A must only replace partition A's entry, leaving partition B untouched.
    let updated_a = ServoCookie::from_cookie_string_with_context(
        "shared=fromA2; Secure; SameSite=None; Partitioned; Path=/",
        &target_url,
        CookieSource::HTTP,
        &ctx_a,
    )
    .unwrap();
    storage.push(updated_a, &target_url, CookieSource::HTTP);

    let vals_a_after: Vec<String> = storage
        .cookies_data_for_url_with_context(&target_url, CookieSource::HTTP, &ctx_a)
        .map(|c| c.value().to_owned())
        .collect();
    assert!(vals_a_after.contains(&"fromA2".to_owned()));
    assert!(!vals_a_after.contains(&"fromA".to_owned()));

    let vals_b_after: Vec<String> = storage
        .cookies_data_for_url_with_context(&target_url, CookieSource::HTTP, &ctx_b)
        .map(|c| c.value().to_owned())
        .collect();
    assert!(vals_b_after.contains(&"fromB".to_owned()));
}
