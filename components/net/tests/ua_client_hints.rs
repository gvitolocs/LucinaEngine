/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::Arc;

use http::header::{HeaderName, HeaderValue};
use http_body_util::combinators::BoxBody;
use hyper::body::{Bytes, Incoming};
use hyper::{Request as HyperRequest, Response as HyperResponse};
use net::http_loader::append_user_agent_client_hints_headers;
use net_traits::blob_url_store::UrlWithBlobClaim;
use net_traits::request::{Destination, Referrer, Request, RequestBuilder};
use net_traits::ua_client_hints::UserAgentClientHints;
use parking_lot::Mutex;
use servo_base::id::{TEST_PIPELINE_ID, TEST_WEBVIEW_ID};
use servo_url::ServoUrl;

use crate::{
    allow_server_certificate, fetch_with_context, make_body, make_ssl_server, new_fetch_context,
};

const LINUX_CHROME_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.6998.178 Safari/537.36";
const MACOS_CHROMIUM_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chromium/134.0.0.0 Safari/537.36";
const WINDOWS_CHROME_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";
const ANDROID_CHROME_UA: &str = "Mozilla/5.0 (Linux; Android 10; Mobile) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Mobile Safari/537.36";
/// The user agent this fork ships by default: it does not claim to be Chromium.
const FORK_UA: &str = "Mozilla/5.0 (X11; Linux x86_64; rv:153.0) Servo/0.8.0 Firefox/153.0";

fn request_with_url(url: &str) -> Request {
    RequestBuilder::new(
        None,
        UrlWithBlobClaim::new(ServoUrl::parse(url).unwrap(), None),
        Referrer::NoReferrer,
    )
    .build()
}

fn header_value(request: &Request, name: &'static str) -> Option<String> {
    request
        .headers
        .get(name)
        .map(|value| value.to_str().unwrap().to_owned())
}

#[test]
fn hints_are_derived_from_the_configured_user_agent() {
    let linux = UserAgentClientHints::derive(LINUX_CHROME_UA, "");
    assert!(linux.has_chromium_brand());
    assert_eq!(
        linux.sec_ch_ua(),
        "\"Chromium\";v=\"134\", \"Not:A-Brand\";v=\"24\""
    );
    assert_eq!(linux.sec_ch_ua_mobile(), "?0");
    assert_eq!(linux.sec_ch_ua_platform(), "\"Linux\"");
    assert_eq!(linux.ua_full_version(), "134.0.6998.178");

    let macos = UserAgentClientHints::derive(MACOS_CHROMIUM_UA, "");
    assert_eq!(macos.sec_ch_ua_platform(), "\"macOS\"");
    assert_eq!(macos.sec_ch_ua_mobile(), "?0");

    let windows = UserAgentClientHints::derive(WINDOWS_CHROME_UA, "");
    assert_eq!(windows.sec_ch_ua_platform(), "\"Windows\"");
    assert_eq!(windows.sec_ch_ua_mobile(), "?0");

    let android = UserAgentClientHints::derive(ANDROID_CHROME_UA, "");
    assert_eq!(android.sec_ch_ua_platform(), "\"Android\"");
    assert_eq!(android.sec_ch_ua_mobile(), "?1");
}

#[test]
fn a_user_agent_without_a_chromium_brand_claims_no_brands() {
    let hints = UserAgentClientHints::derive(FORK_UA, "");
    assert!(!hints.has_chromium_brand());
    assert!(hints.brands.is_empty());
    assert_eq!(hints.sec_ch_ua(), "");
}

#[test]
fn the_platform_preference_is_only_a_fallback() {
    // The user agent names no operating system, so the preference decides.
    let hints = UserAgentClientHints::derive(
        "Mozilla/5.0 (Unknown; ) AppleWebKit/537.36 Chrome/134.0.0.0 Safari/537.36",
        "Win32",
    );
    assert_eq!(hints.sec_ch_ua_platform(), "\"Windows\"");

    // A user agent that does name one wins over the preference.
    let hints = UserAgentClientHints::derive(LINUX_CHROME_UA, "Win32");
    assert_eq!(hints.sec_ch_ua_platform(), "\"Linux\"");
}

#[test]
fn hints_are_only_appended_to_potentially_trustworthy_urls() {
    let mut https_request = request_with_url("https://example.com/");
    append_user_agent_client_hints_headers(&mut https_request, LINUX_CHROME_UA);
    assert_eq!(
        header_value(&https_request, "sec-ch-ua").unwrap(),
        "\"Chromium\";v=\"134\", \"Not:A-Brand\";v=\"24\""
    );
    assert_eq!(
        header_value(&https_request, "sec-ch-ua-mobile").unwrap(),
        "?0"
    );
    assert_eq!(
        header_value(&https_request, "sec-ch-ua-platform").unwrap(),
        "\"Linux\""
    );

    let mut http_request = request_with_url("http://example.com/");
    append_user_agent_client_hints_headers(&mut http_request, LINUX_CHROME_UA);
    assert!(header_value(&http_request, "sec-ch-ua").is_none());
    assert!(header_value(&http_request, "sec-ch-ua-mobile").is_none());
    assert!(header_value(&http_request, "sec-ch-ua-platform").is_none());
}

#[test]
fn a_user_agent_that_is_not_chromium_sends_no_hints() {
    let mut request = request_with_url("https://example.com/");
    append_user_agent_client_hints_headers(&mut request, FORK_UA);
    assert!(header_value(&request, "sec-ch-ua").is_none());
    assert!(header_value(&request, "sec-ch-ua-mobile").is_none());
    assert!(header_value(&request, "sec-ch-ua-platform").is_none());
}

#[test]
fn a_header_the_request_already_sets_is_not_overwritten() {
    let mut request = request_with_url("https://example.com/");
    request.headers.insert(
        HeaderName::from_static("sec-ch-ua-mobile"),
        HeaderValue::from_static("?1"),
    );
    append_user_agent_client_hints_headers(&mut request, LINUX_CHROME_UA);
    assert_eq!(
        header_value(&request, "sec-ch-ua-mobile").unwrap(),
        "?1"
    );
    // The other two hints are still appended.
    assert!(header_value(&request, "sec-ch-ua").is_some());
    assert!(header_value(&request, "sec-ch-ua-platform").is_some());
}

#[test]
fn hints_reach_the_server_over_https() {
    let received = Arc::new(Mutex::new(None));
    let received_clone = received.clone();
    let handler = move |request: HyperRequest<Incoming>,
                        response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
        *received_clone.lock() = Some(request.headers().clone());
        *response.body_mut() = make_body(b"".to_vec());
    };

    let (server, mut url) = make_ssl_server(handler);
    url.as_mut_url().set_scheme("https").unwrap();

    let mut context = new_fetch_context(None, None);
    context.user_agent = LINUX_CHROME_UA.into();

    // The server certificate is self-signed, so it needs an exception naming this host and port.
    allow_server_certificate(&context.state.override_manager, &url, &server);

    let request = RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
        .destination(Destination::Document)
        .origin(url.origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .build();

    let response = fetch_with_context(request, &mut context);
    let _ = server.close();

    assert!(response.internal_response.unwrap().status.code().is_success());

    let headers = received.lock().take().expect("the server saw a request");
    let hint = |name: &'static str| {
        headers.get(HeaderName::from_static(name)).map(|value| value.to_str().unwrap())
    };
    assert_eq!(hint("sec-ch-ua"), Some("\"Chromium\";v=\"134\", \"Not:A-Brand\";v=\"24\""));
    assert_eq!(hint("sec-ch-ua-mobile"), Some("?0"));
    assert_eq!(hint("sec-ch-ua-platform"), Some("\"Linux\""));
}