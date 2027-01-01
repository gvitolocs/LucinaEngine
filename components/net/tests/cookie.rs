/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::time::{Duration, SystemTime};

use cookie::SameSite;
use net::cookie::{SameSiteContext, ServoCookie, is_same_site};
use net::cookie_storage::CookieStorage;
use net_traits::CookieSource;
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
fn test_expired_cookie_removes_existing_cookie_without_being_stored() {
    let mut storage = CookieStorage::new(5);
    let source = CookieSource::HTTP;
    let url = ServoUrl::parse("http://example.com/").unwrap();

    add_cookie_to_storage(&mut storage, &url, "foo=bar");
    add_cookie_to_storage(&mut storage, &url, "baz=qux");
    add_cookie_to_storage(&mut storage, &url, "foo=bar; max-age=0");

    // The existing cookie is removed right away, without waiting for expired cookies to be evicted.
    assert_eq!(
        storage.cookies_for_url(&url, source).as_deref(),
        Some("baz=qux")
    );
}

#[test]
fn test_expired_cookie_is_not_stored() {
    let mut storage = CookieStorage::new(5);
    let source = CookieSource::HTTP;
    let url = ServoUrl::parse("http://example.com/").unwrap();

    add_cookie_to_storage(&mut storage, &url, "foo=bar; max-age=0");
    add_cookie_to_storage(
        &mut storage,
        &url,
        "baz=qux; expires=Sun, 18-Apr-2000 21:06:29 GMT",
    );

    assert_eq!(storage.cookies_for_url(&url, source), None);
}

#[test]
fn test_expired_cookie_does_not_evict_cookie_when_storage_is_full() {
    let mut storage = CookieStorage::new(5);
    let source = CookieSource::HTTP;
    let url = ServoUrl::parse("http://example.com/").unwrap();

    for i in 1..6 {
        add_cookie_to_storage(&mut storage, &url, &format!("extra{i}=bar"));
    }
    add_cookie_to_storage(&mut storage, &url, "foo=bar; max-age=0");

    storage.remove_expired_cookies_for_url(&url);
    assert_eq!(
        storage.cookies_for_url(&url, source).as_deref(),
        Some("extra1=bar; extra2=bar; extra3=bar; extra4=bar; extra5=bar")
    );
}

#[test]
fn test_session_cookies_are_stripped_when_reloading_the_cookie_jar() {
    fn site_names(storage: &CookieStorage) -> Vec<String> {
        let mut names: Vec<String> = storage
            .cookie_site_descriptors()
            .into_iter()
            .map(|descriptor| descriptor.name)
            .collect();
        names.sort();
        names
    }

    let mut storage = CookieStorage::new(5);
    let source = CookieSource::HTTP;
    let url = ServoUrl::parse("https://example.com/").unwrap();
    let session_only_site = ServoUrl::parse("https://example.org/").unwrap();

    // `Max-Age` and `Expires` both make a cookie persistent; a cookie without either is
    // session-only (`persistent == false`).
    add_cookie_to_storage(&mut storage, &url, "Identify_SessionId=persisted; Max-Age=3600");
    add_cookie_to_storage(
        &mut storage,
        &url,
        "Flow=persisted; expires=Sun, 18-Apr-2126 21:06:29 GMT",
    );
    add_cookie_to_storage(&mut storage, &url, "esctx=session-only");
    add_cookie_to_storage(
        &mut storage,
        &session_only_site,
        "AuthenticationConnectionId=session-only",
    );

    // Round-trip through the same JSON serialization used for `cookie_jar.json`, then
    // apply the filter `create_http_states` applies at startup.
    let json = serde_json::to_string(&storage).unwrap();
    let mut reloaded: CookieStorage = serde_json::from_str(&json).unwrap();
    reloaded.retain_persistent_cookies();

    // The host whose cookies were all session-only has no bucket left, so it is never reported
    // as a site with cookies (`ListCookies` uses `cookie_site_descriptors`).
    assert_eq!(site_names(&reloaded), vec!["example.com".to_owned()]);
    assert_eq!(
        reloaded.cookies_for_url(&url, source).as_deref(),
        Some("Identify_SessionId=persisted; Flow=persisted")
    );

    // Stripping is idempotent: the persistent cookies survive a second pass.
    reloaded.retain_persistent_cookies();
    assert_eq!(site_names(&reloaded), vec!["example.com".to_owned()]);
    assert_eq!(
        reloaded.cookies_for_url(&url, source).as_deref(),
        Some("Identify_SessionId=persisted; Flow=persisted")
    );

    // The session-only host has nothing left to send either.
    assert_eq!(reloaded.cookies_for_url(&session_only_site, source), None);

    // A jar with no cookies at all is a no-op.
    let mut empty = CookieStorage::new(5);
    empty.retain_persistent_cookies();
    assert!(empty.cookie_site_descriptors().is_empty());
    assert_eq!(empty.cookies_for_url(&url, source), None);
}

/// A retrieval made from a subresource of a document on `site`.
fn subresource_context(site: &str) -> SameSiteContext {
    SameSiteContext {
        site_for_cookies: Some(site.to_owned()),
        is_top_level_navigation: false,
        is_safe_method: false,
    }
}

/// A retrieval made from a cross-site iframe or other nested browsing context on `site`.
fn nested_context(site: &str) -> SameSiteContext {
    SameSiteContext {
        site_for_cookies: Some(site.to_owned()),
        is_top_level_navigation: false,
        is_safe_method: true,
    }
}

/// A retrieval made from a top-level navigation to `site` with a safe method.
fn navigation_context(site: &str) -> SameSiteContext {
    SameSiteContext {
        site_for_cookies: Some(site.to_owned()),
        is_top_level_navigation: true,
        is_safe_method: true,
    }
}

#[test]
fn test_is_same_site() {
    assert!(is_same_site("example.com", "example.com"));
    assert!(is_same_site("cdn.example.com", "example.com"));
    assert!(is_same_site("example.com", "sub.example.com"));
    assert!(is_same_site("www.example.co.uk", "example.co.uk"));
    assert!(is_same_site("127.0.0.1", "127.0.0.1"));

    assert!(!is_same_site("example.com", "example.org"));
    assert!(!is_same_site("example.com", "notexample.com"));
    assert!(!is_same_site("example.co.uk", "example.com"));
    assert!(!is_same_site("127.0.0.1", "10.0.0.1"));
    assert!(!is_same_site("", "example.com"));
    assert!(!is_same_site("example.com", ""));
}

#[test]
fn test_samesite_none_requires_secure() {
    let url = ServoUrl::parse("https://example.com/").unwrap();
    let source = CookieSource::HTTP;

    assert!(
        ServoCookie::from_cookie_string("foo=bar; SameSite=None", &url, source).is_none(),
        "SameSite=None without Secure should be rejected"
    );

    let cookie = ServoCookie::from_cookie_string("foo=bar; SameSite=None; Secure", &url, source)
        .expect("SameSite=None with Secure should be accepted");
    assert_eq!(cookie.cookie.same_site(), Some(SameSite::None));
    assert!(cookie.cookie.secure().unwrap_or(false));

    // `Strict` and `Lax` do not require `Secure`.
    assert!(ServoCookie::from_cookie_string("foo=bar; SameSite=Strict", &url, source).is_some());
    assert!(ServoCookie::from_cookie_string("foo=bar; SameSite=Lax", &url, source).is_some());
}

#[test]
fn test_partitioned_requires_secure() {
    let url = ServoUrl::parse("https://example.com/").unwrap();
    let source = CookieSource::HTTP;

    assert!(
        ServoCookie::from_cookie_string("foo=bar; Partitioned", &url, source).is_none(),
        "Partitioned without Secure should be rejected"
    );

    let cookie = ServoCookie::from_cookie_string("foo=bar; Partitioned; Secure", &url, source)
        .expect("Partitioned with Secure should be accepted");
    assert!(cookie.partitioned);
    // The partition is recorded when the cookie is stored, not when it is parsed.
    assert!(cookie.partition_key.is_none());
}

#[test]
fn test_samesite_retrieval_rules() {
    let mut storage = CookieStorage::new(5);
    let source = CookieSource::HTTP;
    let url = ServoUrl::parse("https://example.com/").unwrap();
    let storing_context = subresource_context("example.com");

    for cookie_str in [
        "strict=1; SameSite=Strict",
        "lax=1; SameSite=Lax",
        "none=1; SameSite=None; Secure",
        "default=1",
    ] {
        let cookie = ServoCookie::from_cookie_string(cookie_str, &url, source).unwrap();
        storage.push_in_context(cookie, &url, source, &storing_context);
    }

    // Same-site request: every cookie is sent.
    assert_eq!(
        storage
            .cookies_for_url_in_context(&url, source, &subresource_context("example.com"))
            .as_deref(),
        Some("strict=1; lax=1; none=1; default=1")
    );

    // Cross-site subresource: only `SameSite=None; Secure` is sent.
    assert_eq!(
        storage
            .cookies_for_url_in_context(&url, source, &subresource_context("other.com"))
            .as_deref(),
        Some("none=1")
    );

    // Cross-site iframe: an iframe load is not a top-level navigation, so `Lax` is not sent either.
    assert_eq!(
        storage
            .cookies_for_url_in_context(&url, source, &nested_context("other.com"))
            .as_deref(),
        Some("none=1")
    );

    // Cross-site top-level navigation with a safe method: `Lax` and unattributed cookies are sent,
    // `Strict` ones are not.
    assert_eq!(
        storage
            .cookies_for_url_in_context(&url, source, &navigation_context("other.com"))
            .as_deref(),
        Some("lax=1; none=1; default=1")
    );

    // A cross-site navigation with an unsafe method does not get the `Lax` cookies.
    let mut unsafe_navigation = navigation_context("other.com");
    unsafe_navigation.is_safe_method = false;
    assert_eq!(
        storage
            .cookies_for_url_in_context(&url, source, &unsafe_navigation)
            .as_deref(),
        Some("none=1")
    );

    // A top-level navigation to the cookie's own site is same-site, so `Strict` cookies are sent.
    assert_eq!(
        storage
            .cookies_for_url_in_context(&url, source, &navigation_context("example.com"))
            .as_deref(),
        Some("strict=1; lax=1; none=1; default=1")
    );
}

#[test]
fn test_partitioned_cookies_are_isolated_per_top_level_site() {
    let mut storage = CookieStorage::new(5);
    let source = CookieSource::HTTP;
    let url = ServoUrl::parse("https://widget.example/").unwrap();

    let first = subresource_context("first.example");
    let second = subresource_context("second.example");

    // A CHIPS cookie is `SameSite=None; Secure; Partitioned`, so that it is sent in the partition
    // it belongs to rather than being blocked by the `Lax` default.
    let cookie = ServoCookie::from_cookie_string(
        "session=abc; SameSite=None; Secure; Partitioned",
        &url,
        source,
    )
    .unwrap();
    storage.push_in_context(cookie, &url, source, &first);

    let cookie = ServoCookie::from_cookie_string(
        "session=xyz; SameSite=None; Secure; Partitioned",
        &url,
        source,
    )
    .unwrap();
    storage.push_in_context(cookie, &url, source, &second);

    // Each top-level site keeps its own partitioned cookie.
    assert_eq!(
        storage
            .cookies_for_url_in_context(&url, source, &first)
            .as_deref(),
        Some("session=abc")
    );
    assert_eq!(
        storage
            .cookies_for_url_in_context(&url, source, &second)
            .as_deref(),
        Some("session=xyz")
    );

    // A third top-level site sees neither of them.
    assert_eq!(
        storage
            .cookies_for_url_in_context(&url, source, &subresource_context("third.example"))
            .as_deref(),
        None
    );
}

#[test]
fn test_cookie_jar_deserializes_without_partition_fields() {
    let mut storage = CookieStorage::new(5);
    let url = ServoUrl::parse("https://example.com/").unwrap();
    let source = CookieSource::HTTP;
    add_cookie_to_storage(&mut storage, &url, "foo=bar");

    let json = serde_json::to_string(&storage).unwrap();

    // Strip the partition fields to simulate a jar written before they were introduced.
    let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
    let cookies_map = value
        .get_mut("cookies_map")
        .and_then(|cookies_map| cookies_map.as_object_mut())
        .unwrap();
    for cookies in cookies_map.values_mut() {
        for cookie in cookies.as_array_mut().unwrap() {
            let cookie = cookie.as_object_mut().unwrap();
            cookie.remove("partitioned");
            cookie.remove("partition_key");
        }
    }

    let mut reloaded: CookieStorage = serde_json::from_value(value).unwrap();
    assert_eq!(reloaded.cookies_for_url(&url, source).as_deref(), Some("foo=bar"));
}

fn store_in_context(
    storage: &mut CookieStorage,
    url: &ServoUrl,
    cookie_str: &str,
    context: &SameSiteContext,
) {
    let source = CookieSource::HTTP;
    let cookie = ServoCookie::from_cookie_string(cookie_str, url, source).unwrap();
    storage.push_in_context(cookie, url, source, context);
}

/// The `name=value` pairs a retrieval returned, sorted so that tests do not depend on the
/// `creation_time` ordering of cookies which share a path.
fn sent_cookies(retrieval: Option<String>) -> Vec<String> {
    let cookie_string = retrieval.unwrap_or_default();
    let mut cookies: Vec<String> = cookie_string.split("; ").map(str::to_owned).collect();
    cookies.sort();
    cookies
}

#[test]
fn test_partitioned_and_unpartitioned_cookie_with_same_name_are_distinct() {
    let source = CookieSource::HTTP;
    let url = ServoUrl::parse("https://widget.example/").unwrap();
    let here = subresource_context("first.example");
    let other = subresource_context("second.example");

    let unpartitioned = "session=unpartitioned; SameSite=None; Secure";
    let partitioned = "session=partitioned; SameSite=None; Secure; Partitioned";
    let delete = "session=gone; SameSite=None; Secure; Max-Age=0";
    let both = vec!["session=partitioned", "session=unpartitioned"];

    // A `Partitioned` cookie and an unpartitioned one sharing a name, domain and path are two
    // distinct cookies, so neither may replace the other, whichever order they were set in.
    for order in [[unpartitioned, partitioned], [partitioned, unpartitioned]] {
        let mut storage = CookieStorage::new(5);
        for cookie_str in order {
            store_in_context(&mut storage, &url, cookie_str, &here);
        }
        let retrieval = storage.cookies_for_url_in_context(&url, source, &here);
        assert_eq!(sent_cookies(retrieval), both);
    }

    let mut storage = CookieStorage::new(5);
    store_in_context(&mut storage, &url, unpartitioned, &here);
    store_in_context(&mut storage, &url, partitioned, &here);

    // The unpartitioned cookie is sent from every top-level site, the partitioned one is not.
    let retrieval = storage.cookies_for_url_in_context(&url, source, &other);
    assert_eq!(sent_cookies(retrieval), vec!["session=unpartitioned"]);

    // Deleting the unpartitioned cookie leaves the partitioned one of the same name alone.
    store_in_context(&mut storage, &url, delete, &here);
    let retrieval = storage.cookies_for_url_in_context(&url, source, &here);
    assert_eq!(sent_cookies(retrieval), vec!["session=partitioned"]);
}

#[test]
fn test_partitioned_cookie_survives_a_cookie_jar_round_trip() {
    let mut storage = CookieStorage::new(5);
    let url = ServoUrl::parse("https://widget.example/").unwrap();
    let source = CookieSource::HTTP;
    let storing_context = subresource_context("first.example");

    let cookie = ServoCookie::from_cookie_string(
        "session=abc; SameSite=None; Secure; Partitioned",
        &url,
        source,
    )
    .unwrap();
    storage.push_in_context(cookie, &url, source, &storing_context);

    let json = serde_json::to_string(&storage).unwrap();
    let mut reloaded: CookieStorage = serde_json::from_str(&json).unwrap();

    assert_eq!(
        reloaded
            .cookies_for_url_in_context(&url, source, &storing_context)
            .as_deref(),
        Some("session=abc")
    );
    assert_eq!(
        reloaded
            .cookies_for_url_in_context(&url, source, &subresource_context("second.example"))
            .as_deref(),
        None
    );
}
