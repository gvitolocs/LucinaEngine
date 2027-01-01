/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! DX-C009: a certificate exception belongs to one host, one port and one certificate, and only the
//! browser can add one.

use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::unbounded;
use devtools_traits::{ChromeToDevtoolsControlMsg, DevtoolsControlMsg, NetworkEvent};
use http::Method;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Empty};
use hyper::Request as HyperRequest;
use hyper::Response as HyperResponse;
use hyper::body::{Bytes, Incoming};
use net::async_runtime::spawn_blocking_task;
use net::connector::{
    CACertificates, CertificateErrorOverrideManager, MAX_CERTIFICATE_EXCEPTIONS, TlsConfig,
    TlsHandshakeInfo, create_http_client, create_tls_config, server_name_for_host,
};
use net::fetch::methods::FetchContext;
use net::filemanager_thread::FileManager;
use net::protocols::ProtocolRegistry;
use net::request_interceptor::RequestInterceptor;
use net::test::HttpState;
use net::test_util::{
    Server, make_alternating_certificate_tls_server, make_counting_tls_server,
    make_counting_tls_server_pair,
};
use net_traits::blob_url_store::{BlobTokenCommunicator, UrlWithBlobClaim};
use net_traits::filemanager_thread::FileTokenCheck;
use net_traits::request::{
    Destination, InsecureRequestsPolicy, InternalRequest, Origin, Referrer, Request, RequestBuilder,
    RequestClient, RequestMode, create_request_body_with_content,
};
use net_traits::response::Response;
use net_traits::{NetworkError, TlsSecurityState};
use parking_lot::RwLock;
use rustc_hash::FxHashMap;
use rustls_pki_types::{CertificateDer, ServerName};
use servo_base::id::{TEST_PIPELINE_ID, TEST_WEBVIEW_ID};
use servo_url::{ImmutableOrigin, ServoUrl};
use tokio::sync::Mutex as TokioMutex;

use crate::{
    DEFAULT_USER_AGENT, create_generic_embedder_proxy, fetch_with_context, make_body,
    make_ssl_server, mock_origin, new_fetch_context,
};

fn answers_ok(
    _request: HyperRequest<Incoming>,
    response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>,
) {
    *response.body_mut() = make_body(b"Yay!".to_vec());
}

/// The certificate a test server presents. Every test server loads the same PEM
/// (`test_util::load_certificates_from_pem`), so two of them present one certificate.
fn server_certificate(server: &Server) -> CertificateDer<'static> {
    server
        .certificates
        .as_ref()
        .expect("a TLS server presents a certificate")[0]
        .clone()
}

/// A TLS server, the URL it answers on and the certificate it presents.
fn tls_server() -> (Server, UrlWithBlobClaim, CertificateDer<'static>) {
    let (server, url) = make_ssl_server(answers_ok);
    let mut url = url;
    url.as_mut_url()
        .set_scheme("https")
        .expect("the test server URL can carry https");
    let certificate = server_certificate(&server);
    (server, url, certificate)
}

/// Waits for `done` to hold. The network layer runs on its own threads, so something a test sets in
/// motion is not necessarily finished by the time the test's thread looks. The bounds are the ones
/// `tests/connector.rs` uses for the same wait.
fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "timed out: {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The TLS config of a network state that shares `manager`'s exception store. Worth having on its own:
/// a TLS session store belongs to the config and a connection pool to the state, so two states over one
/// config is how a test sees a session the first state's connection left behind.
fn tls_for(manager: &CertificateErrorOverrideManager, ignore: bool) -> TlsConfig {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    create_tls_config(CACertificates::Default, ignore, manager.clone())
}

/// The name the exception store keys a host under, with the same conversion the connection applies.
fn host_name(host: &str) -> ServerName<'static> {
    server_name_for_host(host).expect("the host name is usable as a TLS server name")
}

fn server_port(url: &UrlWithBlobClaim) -> u16 {
    url.port()
        .expect("the test server URL names the port it listens on")
}

/// A response is a network error, or it carries a status. `HttpStatus::code()` panics on the first.
fn outcome(response: &Response) -> String {
    match response.get_network_error() {
        Some(error) => format!("network error: {error:?}"),
        None => format!("status {}", response.status.raw_code()),
    }
}

fn document_request(url: UrlWithBlobClaim) -> Request {
    RequestBuilder::new(Some(TEST_WEBVIEW_ID), url, Referrer::NoReferrer)
        .method(Method::GET)
        .body(None)
        .destination(Destination::Document)
        .origin(mock_origin())
        .pipeline_id(Some(TEST_PIPELINE_ID))
        .policy_container(Default::default())
        .build()
}

/// A request to the engine's own exception address, in the shape the error document's script makes it:
/// a POST whose body is the token the network layer wrote into the page.
fn allowcert_request(
    body: &str,
    internal: InternalRequest,
    mode: RequestMode,
    destination: Destination,
) -> Request {
    RequestBuilder::new(
        Some(TEST_WEBVIEW_ID),
        UrlWithBlobClaim::new(ServoUrl::parse("chrome:allowcert").unwrap(), None),
        Referrer::NoReferrer,
    )
    .method(Method::POST)
    .body(Some(create_request_body_with_content(body.to_owned())))
    .destination(destination)
    .mode(mode)
    .is_internal_request(internal)
    .origin(mock_origin())
    .pipeline_id(Some(TEST_PIPELINE_ID))
    .policy_container(Default::default())
    .build()
}

/// A network state whose exception store is `manager`, so one store can be seen from two states that
/// share nothing else. A TLS connection that is already open is verified only when it is made, so a
/// test that wants to see what a withdrawn exception does needs a state with a connection pool of its
/// own.
fn state_with(manager: &CertificateErrorOverrideManager, ignore: bool) -> Arc<HttpState> {
    state_with_tls(manager, &tls_for(manager, ignore))
}

/// [`state_with`] over a TLS config the caller keeps, for a second state that has to share the session
/// store and nothing else.
fn state_with_tls(manager: &CertificateErrorOverrideManager, tls: &TlsConfig) -> Arc<HttpState> {
    let client = create_http_client(tls.clone());
    Arc::new(HttpState {
        hsts_list: RwLock::new(net::hsts::HstsList::default()),
        // 150 is the cookie bound `tests/main.rs` uses for the test state.
        cookie_jar: RwLock::new(net::cookie_storage::CookieStorage::new(150)),
        auth_cache: RwLock::new(net::resource_thread::AuthCache::default()),
        cors_cache: RwLock::new(net::fetch::cors_cache::CorsCache::default()),
        history_states: RwLock::new(FxHashMap::default()),
        http_cache: net::http_cache::HttpCache::new(net::http_cache::HttpCacheAssignment::Public),
        client,
        override_manager: manager.clone(),
        embedder_proxy: create_generic_embedder_proxy(),
    })
}

fn context_for(state: Arc<HttpState>, ignore: bool) -> FetchContext {
    let sender = create_generic_embedder_proxy();
    FetchContext {
        state,
        user_agent: DEFAULT_USER_AGENT.into(),
        devtools_chan: None,
        filemanager: FileManager::new(sender.clone(), BlobTokenCommunicator::stub_for_testing()),
        file_token: FileTokenCheck::NotRequired,
        request_interceptor: Arc::new(TokioMutex::new(RequestInterceptor::new(sender))),
        cancellation_listener: Arc::new(Default::default()),
        protocols: Arc::new(ProtocolRegistry::with_internal_protocols()),
        websocket_chan: None,
        ca_certificates: CACertificates::Default,
        ignore_certificate_errors: ignore,
        preloaded_resources: Default::default(),
        in_flight_keep_alive_records: Default::default(),
    }
}

/// Fail once, and hand back the token the network layer recorded for that failure.
fn recorded_failure(context: &mut FetchContext, url: &UrlWithBlobClaim) -> Vec<u8> {
    let response = fetch_with_context(document_request(url.clone()), context);
    let NetworkError::SslValidation(_reason, token) = response
        .get_network_error()
        .expect("the self-signed test certificate should fail normal verification")
    else {
        panic!(
            "a failing certificate is reported as a certificate error: {}",
            outcome(&response)
        );
    };
    token.clone()
}

/// Property 1 and 5: normal verification still rejects the certificate, a refusal adds nothing, and an
/// exception is honoured only for the exact port and certificate it names.
#[test]
fn a_certificate_exception_covers_one_host_one_port_and_one_certificate() {
    let (server, url, certificate) = tls_server();
    let (other, other_url, _) = tls_server();
    let name = host_name("localhost");
    let port = server_port(&url);
    let other_port = server_port(&other_url);
    assert_ne!(
        port, other_port,
        "the two test servers listen on different ports"
    );

    let mut context = new_fetch_context(None, None);
    let manager = context.state.override_manager.clone();

    let response = fetch_with_context(document_request(url.clone()), &mut context);
    assert!(
        matches!(
            response.get_network_error(),
            Some(NetworkError::SslValidation(..))
        ),
        "with no exception the certificate is refused: {}",
        outcome(&response)
    );
    assert_eq!(
        manager.exception_count(),
        0,
        "a refused certificate adds no exception"
    );

    // The same host name and certificate on another port.
    manager.add_exception(name.clone(), other_port, &certificate);
    let response = fetch_with_context(document_request(url.clone()), &mut context);
    assert!(
        matches!(
            response.get_network_error(),
            Some(NetworkError::SslValidation(..))
        ),
        "an exception for another port does not cover this one: {}",
        outcome(&response)
    );

    // The same host name and port with another certificate: the test certificate with its last byte
    // inverted, so the only difference from the exception that works is the certificate.
    let mut inverted = certificate.as_ref().to_vec();
    let last = inverted.len() - 1;
    inverted[last] ^= 0xFF;
    let other_certificate = CertificateDer::from(inverted);
    manager.add_exception(name.clone(), port, &other_certificate);
    assert!(
        manager.has_exception(&name, port, &other_certificate),
        "the store keeps the exception it was given"
    );
    let response = fetch_with_context(document_request(url.clone()), &mut context);
    assert!(
        matches!(
            response.get_network_error(),
            Some(NetworkError::SslValidation(..))
        ),
        "an exception for another certificate does not cover this one: {}",
        outcome(&response)
    );

    // The exact triple, which is the one case that has to work.
    manager.add_exception(name.clone(), port, &certificate);
    let response = fetch_with_context(document_request(url.clone()), &mut context);
    assert!(
        !response.is_network_error(),
        "the connection this exception covers goes through: {}",
        outcome(&response)
    );

    let _ = server.close();
    let _ = other.close();
}

/// Property 1: the host an exception names is part of it. The test server listens on the dual-stack
/// wildcard, so `127.0.0.1` reaches the same port and the same certificate that `localhost` does.
#[test]
fn a_certificate_exception_does_not_cover_another_host() {
    let (server, url, certificate) = tls_server();
    let port = server_port(&url);
    let localhost = host_name("localhost");
    let address = host_name("127.0.0.1");
    let by_address = UrlWithBlobClaim::new(
        ServoUrl::parse(&format!("https://127.0.0.1:{port}")).expect("a URL of this shape parses"),
        None,
    );

    let mut context = new_fetch_context(None, None);
    let manager = context.state.override_manager.clone();
    let response = fetch_with_context(document_request(by_address.clone()), &mut context);
    assert!(
        matches!(
            response.get_network_error(),
            Some(NetworkError::SslValidation(..))
        ),
        "reached by address the certificate fails as well: {}",
        outcome(&response)
    );

    manager.add_exception(localhost, port, &certificate);
    let response = fetch_with_context(document_request(by_address.clone()), &mut context);
    assert!(
        matches!(
            response.get_network_error(),
            Some(NetworkError::SslValidation(..))
        ),
        "an exception for `localhost` says nothing about the same server by address: {}",
        outcome(&response)
    );

    manager.add_exception(address, port, &certificate);
    let response = fetch_with_context(document_request(by_address), &mut context);
    assert!(
        !response.is_network_error(),
        "an exception for this host, port and certificate is honoured: {}",
        outcome(&response)
    );

    let _ = server.close();
}

/// Property 2: the internal address is closed to a request the engine did not make. Web content asks in
/// every request mode and for every kind of global; nothing is added, and the same request made as an
/// internal one is.
#[test]
fn only_the_engines_own_request_can_add_a_certificate_exception() {
    let (server, url, _) = tls_server();
    let mut context = new_fetch_context(None, None);
    let manager = context.state.override_manager.clone();
    let token = recorded_failure(&mut context, &url);
    let body = String::from_utf8(token.clone()).expect("a token is hex text");
    assert_eq!(
        manager.exception_count(),
        0,
        "a recorded failure is not an exception"
    );
    assert_eq!(manager.failure_count(), 1, "one failure is recorded");

    // `main_fetch` runs scheme fetch for a `chrome:` request from an opaque origin in these two modes,
    // so these are the requests that reach the exception route and have to be refused there.
    for mode in [RequestMode::Navigate, RequestMode::NoCors] {
        for destination in [
            Destination::None,
            Destination::Document,
            Destination::Frame,
            Destination::IFrame,
            Destination::Embed,
            Destination::Object,
            Destination::Script,
            Destination::Style,
            Destination::Worker,
            Destination::SharedWorker,
            Destination::ServiceWorker,
            Destination::Xslt,
        ] {
            let response = fetch_with_context(
                allowcert_request(&body, InternalRequest::No, mode.clone(), destination),
                &mut context,
            );
            assert!(
                response.is_network_error(),
                "a web content request from {mode:?} to a {destination:?} global was not refused: {}",
                outcome(&response)
            );
            assert!(
                matches!(
                    response.get_network_error(),
                    Some(NetworkError::HttpError(_))
                ),
                "a web content request from {mode:?} to a {destination:?} global was not refused by \
                 the exception route: {}",
                outcome(&response)
            );
            assert_eq!(
                manager.exception_count(),
                0,
                "a web content request from {mode:?} to a {destination:?} global added an exception"
            );
            assert_eq!(
                manager.failure_count(),
                1,
                "a web content request from {mode:?} to a {destination:?} global spent the failure"
            );
        }
    }

    // The other two modes are refused before the route is reached, and must still add nothing.
    for mode in [RequestMode::SameOrigin, RequestMode::CorsMode] {
        let response = fetch_with_context(
            allowcert_request(
                &body,
                InternalRequest::No,
                mode.clone(),
                Destination::Document,
            ),
            &mut context,
        );
        assert!(
            response.is_network_error(),
            "a {mode:?} request from web content was not refused: {}",
            outcome(&response)
        );
        assert_eq!(
            manager.exception_count(),
            0,
            "a {mode:?} request from web content added an exception"
        );
    }

    // The same request, made by the engine for its own error document, is honoured. Everything else in
    // the request is as it was for the refusals above, so the internal flag is what differs.
    let response = fetch_with_context(
        allowcert_request(
            &body,
            InternalRequest::Yes,
            RequestMode::NoCors,
            Destination::Document,
        ),
        &mut context,
    );
    assert!(
        !response.is_network_error(),
        "the internal request was refused: {}",
        outcome(&response)
    );
    assert_eq!(
        manager.exception_count(),
        1,
        "the internal request added exactly one exception"
    );

    let _ = server.close();
}

/// Property 2: the request names a failure the network layer recorded. A token of the right shape that
/// names nothing adds nothing.
#[test]
fn a_request_that_names_no_recorded_failure_adds_nothing() {
    let (server, url, _) = tls_server();
    let mut context = new_fetch_context(None, None);
    let manager = context.state.override_manager.clone();
    let mode = RequestMode::NoCors;

    // 32 zeros: the shape `mint_failure_token` gives (16 bytes, two hex characters each), for a failure
    // that was never recorded.
    let response = fetch_with_context(
        allowcert_request(
            "00000000000000000000000000000000",
            InternalRequest::Yes,
            mode.clone(),
            Destination::Document,
        ),
        &mut context,
    );
    assert!(
        response.is_network_error(),
        "a token that names no failure was accepted: {}",
        outcome(&response)
    );
    assert_eq!(manager.exception_count(), 0);
    assert_eq!(manager.failure_count(), 0);

    let token = recorded_failure(&mut context, &url);
    // The recorded token with its first character changed, so it has the length and the alphabet of a
    // minted token and is still not one.
    let mut near_miss = String::from_utf8(token.clone()).expect("a token is hex text");
    let first = if near_miss.starts_with('0') { '1' } else { '0' };
    near_miss.replace_range(..1, &first.to_string());
    let response = fetch_with_context(
        allowcert_request(
            &near_miss,
            InternalRequest::Yes,
            mode.clone(),
            Destination::Document,
        ),
        &mut context,
    );
    assert!(
        response.is_network_error(),
        "a token nobody minted was accepted: {}",
        outcome(&response)
    );
    assert_eq!(
        manager.exception_count(),
        0,
        "a token nobody minted added an exception"
    );
    assert_eq!(
        manager.failure_count(),
        1,
        "a token nobody minted took the recorded failure away"
    );

    // The recorded token does work, which is what makes the two refusals above about the token.
    let response = fetch_with_context(
        allowcert_request(
            &String::from_utf8(token).expect("a token is hex text"),
            InternalRequest::Yes,
            mode,
            Destination::Document,
        ),
        &mut context,
    );
    assert!(
        !response.is_network_error(),
        "the recorded token was refused: {}",
        outcome(&response)
    );
    assert_eq!(manager.exception_count(), 1);

    let _ = server.close();
}

/// A page's own request to the engine's exception address, in the shape the script crate gives an
/// `XMLHttpRequest`: cors mode with `unsafe_request`, a client whose origin is the document's, and no
/// destination (`dom/xmlhttprequest/xmlhttprequest.rs:760`, and `fetch/fetch.rs:923` for the client, whose
/// fields are the ones `dom/globalscope/globalscope.rs:2357` gives a window). The client is what
/// [`allowcert_request`] leaves out and these tests need: mixed content blocking reads the settings origin
/// from the client, and the certificate error document's own origin is opaque
/// (`dom/document/document.rs:1264`).
fn page_request(
    body: &str,
    internal: InternalRequest,
    mode: RequestMode,
    origin: ImmutableOrigin,
) -> Request {
    RequestBuilder::new(
        Some(TEST_WEBVIEW_ID),
        UrlWithBlobClaim::new(ServoUrl::parse("chrome:allowcert").unwrap(), None),
        Referrer::NoReferrer,
    )
    .method(Method::POST)
    .unsafe_request(true)
    .body(Some(create_request_body_with_content(body.to_owned())))
    .mode(mode)
    .is_internal_request(internal)
    .origin(origin.clone())
    .client(RequestClient {
        preloaded_resources: Default::default(),
        policy_container: Default::default(),
        origin: Origin::Origin(origin),
        is_nested_browsing_context: false,
        // The error document inherits its policy, which for a page that asked for nothing is
        // `DoNotUpgrade` (`dom/navigation.rs:302`).
        insecure_requests_policy: InsecureRequestsPolicy::DoNotUpgrade,
        upgrade_insecure_navigations_set: Default::default(),
        has_trustworthy_ancestor_origin: false,
        network_partition_key: None,
    })
    .pipeline_id(Some(TEST_PIPELINE_ID))
    .policy_container(Default::default())
    .build()
}

/// DX-R043 cause 1, the wanted behaviour: the certificate error document's own request reaches the
/// internal route. It is a cors-mode request from an opaque origin, which is exactly what the page sends,
/// and main fetch used to answer it with a network error before scheme fetch ever ran, so no exception
/// could be granted from the error page at all.
#[test]
fn the_certificate_error_documents_own_request_reaches_the_internal_route() {
    let (server, url, certificate) = tls_server();
    let mut context = new_fetch_context(None, None);
    let manager = context.state.override_manager.clone();
    let name = host_name("localhost");
    let port = server_port(&url);
    let token = recorded_failure(&mut context, &url);
    let body = String::from_utf8(token).expect("a token is hex text");

    let response = fetch_with_context(
        page_request(
            &body,
            InternalRequest::Yes,
            RequestMode::CorsMode,
            ImmutableOrigin::new_opaque(),
        ),
        &mut context,
    );
    assert!(
        !response.is_network_error(),
        "the error document's own request was refused: {}",
        outcome(&response)
    );
    assert_eq!(
        manager.exception_count(),
        1,
        "and it added exactly one exception"
    );
    assert!(
        manager.has_exception(&name, port, &certificate),
        "the one exception is for the host, port and certificate that failed"
    );

    // The reload the page does after sending: the same connection the error page failed on now stands.
    let response = fetch_with_context(document_request(url.clone()), &mut context);
    assert!(
        !response.is_network_error(),
        "the connection the exception covers is refused: {}",
        outcome(&response)
    );
    assert_eq!(
        response
            .tls_security_info
            .as_ref()
            .expect("a TLS connection reports its security information")
            .state,
        TlsSecurityState::SecureWithCertificateException,
        "and it is reported as secure with a certificate exception, not as plainly secure"
    );

    let _ = server.close();
}

/// DX-R043 cause 1, the other half: what is exempted is the engine's own request, not the address. The
/// same request without the internal flag stays behind every check that protects a page from other
/// content, in every request mode and from every kind of origin, and adds nothing to the store.
#[test]
fn a_pages_own_request_to_the_internal_address_is_still_refused() {
    let (server, url, _) = tls_server();
    let mut context = new_fetch_context(None, None);
    let manager = context.state.override_manager.clone();
    let token = recorded_failure(&mut context, &url);
    let body = String::from_utf8(token.clone()).expect("a token is hex text");

    // `mock_origin` is the plain non-local `http` origin. The secure one is a host that does not resolve
    // (`.invalid` is reserved for tests by RFC 6761 section 2) and is never connected to: only its scheme
    // matters here.
    let origins = [
        (
            "a secure origin",
            ServoUrl::parse("https://cert-exception.invalid")
                .expect("a URL of this shape parses")
                .origin(),
        ),
        ("an insecure origin", mock_origin()),
        ("an opaque origin", ImmutableOrigin::new_opaque()),
    ];

    for (what, origin) in origins {
        for mode in [
            RequestMode::CorsMode,
            RequestMode::NoCors,
            RequestMode::SameOrigin,
            RequestMode::Navigate,
        ] {
            let response = fetch_with_context(
                page_request(&body, InternalRequest::No, mode.clone(), origin.clone()),
                &mut context,
            );
            assert!(
                response.is_network_error(),
                "a {what}'s {mode:?} request to the internal address was not refused: {}",
                outcome(&response)
            );
            assert_eq!(
                manager.exception_count(),
                0,
                "a {what}'s {mode:?} request added an exception"
            );
            assert_eq!(
                manager.failure_count(),
                1,
                "a {what}'s {mode:?} request spent the recorded failure"
            );
            assert_eq!(
                manager.failure_token(&host_name("localhost"), server_port(&url)).as_deref(),
                Some(token.as_slice()),
                "a {what}'s {mode:?} request changed the token the failure is named by"
            );

            // Which check refuses it matters as much as that it is refused: a secure origin is stopped by
            // the mixed content rule this run exempts internal requests from, so that rule still reaches a
            // page. The other two origins are not trustworthy and are stopped further down, at the
            // request-mode branches.
            if what == "a secure origin" {
                assert!(
                    matches!(
                        response.get_network_error(),
                        Some(NetworkError::MixedContent)
                    ),
                    "a secure origin's {mode:?} request is no longer blocked as mixed content: {}",
                    outcome(&response)
                );
            }
        }
    }

    let _ = server.close();
}

/// Property 3: what the error document is given. The network layer hands its own page a token naming the
/// failure it recorded, not a certificate, and the record belongs to the host and port that failed.
#[test]
fn the_certificate_error_names_a_recorded_failure_and_not_a_certificate() {
    let (server, url, certificate) = tls_server();
    let mut context = new_fetch_context(None, None);
    let manager = context.state.override_manager.clone();

    let response = fetch_with_context(document_request(url.clone()), &mut context);
    let NetworkError::SslValidation(_reason, named) = response
        .get_network_error()
        .expect("the certificate should fail verification")
    else {
        panic!(
            "a failing certificate is reported as a certificate error: {}",
            outcome(&response)
        );
    };
    // `mint_failure_token` makes 16 random bytes as two hex characters each.
    assert_eq!(named.len(), 32, "the error carries a token of that shape");
    assert!(
        named.iter().all(|byte| byte.is_ascii_hexdigit()),
        "the token is hex text, so it survives a trip through the page unchanged"
    );
    assert_ne!(
        named.as_slice(),
        certificate.as_ref(),
        "the error does not carry the certificate that failed"
    );
    assert_eq!(
        manager
            .failure_token(&host_name("localhost"), server_port(&url))
            .as_deref(),
        Some(named.as_slice()),
        "the token names the failure recorded for this host and port"
    );
    assert_eq!(
        manager.failure_count(),
        1,
        "one failure is recorded, for the pair that failed"
    );
    assert_eq!(
        manager.exception_count(),
        0,
        "recording a failure is not accepting a certificate"
    );
    assert_eq!(
        manager.failure_token(&host_name("127.0.0.1"), server_port(&url)),
        None,
        "nothing is recorded for another host that did not fail"
    );

    // Failing again for the same host, port and certificate is the same failure: it keeps the record and
    // the token the page was given, so the error document can still name it after the second connect.
    let second = recorded_failure(&mut context, &url);
    assert_eq!(
        manager.failure_count(),
        1,
        "one host, port and certificate holds one failure, however often it fails"
    );
    assert_eq!(second, *named, "and it is named by the token it was given first");

    let _ = server.close();
}

/// Property 1 and 2: one token opens one connection. It is spent by use, and the exception it made
/// stays for the session.
#[test]
fn a_recorded_failure_is_used_once() {
    let (server, url, certificate) = tls_server();
    let name = host_name("localhost");
    let port = server_port(&url);
    let mut context = new_fetch_context(None, None);
    let manager = context.state.override_manager.clone();
    let token = recorded_failure(&mut context, &url);
    let body = String::from_utf8(token).expect("a token is hex text");

    let response = fetch_with_context(
        allowcert_request(
            &body,
            InternalRequest::Yes,
            RequestMode::NoCors,
            Destination::Document,
        ),
        &mut context,
    );
    assert!(
        !response.is_network_error(),
        "the first use of the token was refused: {}",
        outcome(&response)
    );
    assert!(
        manager.has_exception(&name, port, &certificate),
        "the token made an exception for the triple it was minted for"
    );
    assert_eq!(manager.failure_count(), 0, "the failure goes as it is used");

    let response = fetch_with_context(
        allowcert_request(
            &body,
            InternalRequest::Yes,
            RequestMode::NoCors,
            Destination::Document,
        ),
        &mut context,
    );
    assert!(
        response.is_network_error(),
        "the same token worked twice: {}",
        outcome(&response)
    );
    assert_eq!(
        manager.exception_count(),
        1,
        "the spent token added a second exception"
    );

    let response = fetch_with_context(document_request(url.clone()), &mut context);
    assert!(
        !response.is_network_error(),
        "the exception the token made lasts for the session: {}",
        outcome(&response)
    );

    let _ = server.close();
}

/// DX-R043 cause 2: one failed navigation can make two failed connects to one host and port, because the
/// error document loads and then the engine asks for the `/favicon.ico` of the URL that failed
/// (`dom/document/favicon.rs:252` in the script crate). The page holds the first token, so a second failure
/// of the same certificate is the same failure and keeps that token rather than replacing it. The second
/// connect here goes to another URL of the same host and port, which is what a favicon request is; the
/// request's kind is not what fails, the certificate is.
#[test]
fn one_failing_certificate_keeps_its_token_when_it_fails_again() {
    let (server, server_url, stats) = make_counting_tls_server(false /* h2 */, Duration::ZERO);
    let favicon = UrlWithBlobClaim::new(
        server_url
            .join("/favicon.ico")
            .expect("the test URL can carry a path"),
        None,
    );
    let url = UrlWithBlobClaim::new(server_url, None);
    let certificate = server_certificate(&server);
    let name = host_name("localhost");
    let port = server_port(&url);
    let mut context = new_fetch_context(None, None);
    let manager = context.state.override_manager.clone();

    let first = recorded_failure(&mut context, &url);
    let second = recorded_failure(&mut context, &favicon);
    assert_eq!(
        stats.connections(),
        2,
        "one host, port and certificate was connected to twice"
    );
    assert_eq!(
        second, *first,
        "the second failure of the same certificate kept the token the page was given"
    );
    assert_eq!(
        manager.failure_count(),
        1,
        "and it is still one record"
    );
    assert_eq!(
        manager.failure_token(&name, port).as_deref(),
        Some(first.as_slice()),
        "the record for this host and port is the one named by that token"
    );

    // The token the page holds is the one that has to work.
    let response = fetch_with_context(
        allowcert_request(
            &String::from_utf8(first).expect("a token is hex text"),
            InternalRequest::Yes,
            RequestMode::NoCors,
            Destination::Document,
        ),
        &mut context,
    );
    assert!(
        !response.is_network_error(),
        "the token the page was given was refused: {}",
        outcome(&response)
    );
    assert!(
        manager.has_exception(&name, port, &certificate),
        "and it made the exception for the certificate that failed"
    );

    let response = fetch_with_context(document_request(url.clone()), &mut context);
    assert!(
        !response.is_network_error(),
        "the reload of the page is refused although it is covered: {}",
        outcome(&response)
    );
    assert_eq!(
        stats.connections(),
        3,
        "which is a connection of its own, since neither failed connect left one behind"
    );
    assert_eq!(
        response
            .tls_security_info
            .as_ref()
            .expect("a TLS connection reports its security information")
            .state,
        TlsSecurityState::SecureWithCertificateException,
        "and it is reported as secure with a certificate exception"
    );

    let _ = server.close();
}

/// DX-R043 cause 2, the bound that stays: a different certificate on one host and port is a different
/// failure, with a token of its own, and accepting one says nothing about the other.
#[test]
fn a_second_certificate_on_the_same_host_and_port_is_a_different_failure() {
    let (server, server_url, presented, stats) = make_alternating_certificate_tls_server();
    let url = UrlWithBlobClaim::new(server_url, None);
    let name = host_name("localhost");
    let port = server_port(&url);
    let manager = CertificateErrorOverrideManager::new();
    let mut context = context_for(state_with(&manager, false), false);

    let first = recorded_failure(&mut context, &url);
    let second = recorded_failure(&mut context, &url);
    assert_eq!(
        stats.connections(),
        2,
        "the two connects were served by the two certificates in turn"
    );
    assert_ne!(
        first, second,
        "a different certificate is a different failure, named by a token of its own"
    );
    assert_eq!(
        manager.failure_count(),
        2,
        "and the second is added rather than replacing the first, whose token the page holds"
    );
    assert_eq!(
        manager.failure_token(&name, port).as_deref(),
        Some(second.as_slice()),
        "both records belong to this host and port"
    );

    // The first token still works, and opens only the first certificate.
    let response = fetch_with_context(
        allowcert_request(
            &String::from_utf8(first).expect("a token is hex text"),
            InternalRequest::Yes,
            RequestMode::NoCors,
            Destination::Document,
        ),
        &mut context,
    );
    assert!(
        !response.is_network_error(),
        "the first token was refused after the second failure: {}",
        outcome(&response)
    );
    assert_eq!(manager.exception_count(), 1, "one exception was added");
    assert!(
        manager.has_exception(&name, port, &presented[0]),
        "for the certificate the first failure named"
    );
    assert!(
        !manager.has_exception(&name, port, &presented[1]),
        "and not for the other certificate on the same host and port"
    );
    assert_eq!(
        manager.failure_count(),
        1,
        "the second failure is still waiting for a decision of its own"
    );

    // A state of its own per fetch, because the certificate is chosen per connection and a connection that
    // succeeded stays in the pool it was made for, which would carry the next request without a handshake.
    let mut accepted = context_for(state_with(&manager, false), false);
    let response = fetch_with_context(document_request(url.clone()), &mut accepted);
    assert!(
        !response.is_network_error(),
        "the certificate the exception covers is refused: {}",
        outcome(&response)
    );
    assert_eq!(
        response
            .tls_security_info
            .as_ref()
            .expect("a TLS connection reports its security information")
            .state,
        TlsSecurityState::SecureWithCertificateException,
        "and it says so"
    );

    let mut refused = context_for(state_with(&manager, false), false);
    let response = fetch_with_context(document_request(url.clone()), &mut refused);
    assert!(
        matches!(
            response.get_network_error(),
            Some(NetworkError::SslValidation(..))
        ),
        "the other certificate is covered by nothing and fails again: {}",
        outcome(&response)
    );
    assert_eq!(
        stats.connections(),
        4,
        "the two certificates made four connects between them"
    );
    assert_eq!(
        manager.failure_token(&name, port).as_deref(),
        Some(second.as_slice()),
        "and failing again left the second failure named by the token it already had"
    );

    let _ = server.close();
}

/// Property 1: the embedder can take one exception away, or all of them. The effect reaches the next
/// connection, and the connections that already stand on the exception are closed rather than left
/// running on a decision nobody can take back.
#[test]
fn an_exception_can_be_removed_one_or_all() {
    let (server, server_url, stats) = make_counting_tls_server(false /* h2 */, Duration::ZERO);
    let url = UrlWithBlobClaim::new(server_url, None);
    let certificate = server_certificate(&server);
    let name = host_name("localhost");
    let port = server_port(&url);
    let manager = CertificateErrorOverrideManager::new();
    let other = host_name("exception-other.invalid");

    manager.add_exception(name.clone(), port, &certificate);
    manager.add_exception(other.clone(), port, &certificate);
    assert_eq!(manager.exception_count(), 2);
    assert!(
        manager.remove_exception(&name, port, &certificate),
        "removing an exception that is there reports that it removed one"
    );
    assert!(
        manager.has_exception(&other, port, &certificate),
        "the exceptions that were not named stay"
    );
    assert!(
        !manager.remove_exception(&name, port, &certificate),
        "removing an exception that is not there says so"
    );

    let mut first = context_for(state_with(&manager, false), false);
    manager.add_exception(name.clone(), port, &certificate);
    let response = fetch_with_context(document_request(url.clone()), &mut first);
    assert!(
        !response.is_network_error(),
        "the exception is honoured: {}",
        outcome(&response)
    );

    let open = stats.closed();
    manager.remove_exception(&name, port, &certificate);
    // The connection an exception was made for is closed by the removal, so the next request has to make
    // its own handshake. `withdrawing_an_exception_closes_the_connection_that_stands_on_it` is the test
    // of that on its own; here it only has to have happened before the next request is made.
    wait_until("the removed exception to close its connection", || {
        stats.closed() > open
    });
    let response = fetch_with_context(document_request(url.clone()), &mut first);
    assert!(
        matches!(
            response.get_network_error(),
            Some(NetworkError::SslValidation(..))
        ),
        "a withdrawn exception leaves no connection standing behind it: {}",
        outcome(&response)
    );
    let mut second = context_for(state_with(&manager, false), false);
    let response = fetch_with_context(document_request(url.clone()), &mut second);
    assert!(
        matches!(
            response.get_network_error(),
            Some(NetworkError::SslValidation(..))
        ),
        "a new connection without the exception fails again: {}",
        outcome(&response)
    );

    // Clearing takes the recorded failures with it, so a page left open cannot make an exception after
    // the embedder has cleared site data.
    let mut third = context_for(state_with(&manager, false), false);
    let token = recorded_failure(&mut third, &url);
    manager.clear_exceptions();
    assert_eq!(manager.exception_count(), 0);
    assert_eq!(
        manager.failure_count(),
        0,
        "clearing the store drops what was recorded as well"
    );
    let response = fetch_with_context(
        allowcert_request(
            &String::from_utf8(token).expect("a token is hex text"),
            InternalRequest::Yes,
            RequestMode::NoCors,
            Destination::Document,
        ),
        &mut third,
    );
    assert!(
        response.is_network_error(),
        "a token from before the store was cleared still worked: {}",
        outcome(&response)
    );
    assert_eq!(manager.exception_count(), 0);

    let _ = server.close();
}

/// Property 1: a page that keeps failing handshakes cannot grow the store without limit.
#[test]
fn the_store_keeps_a_bounded_number_of_exceptions() {
    let (server, url, certificate) = tls_server();
    let port = server_port(&url);
    let manager = CertificateErrorOverrideManager::new();
    // The names are only store keys and `.invalid` is reserved for tests by RFC 6761 section 2; the port
    // is the one the test server listens on, so no connection is ever made to any of these pairs.
    for index in 0..(MAX_CERTIFICATE_EXCEPTIONS + 25) {
        manager.add_exception(
            host_name(&format!("exception-{index}.invalid")),
            port,
            &certificate,
        );
    }
    assert_eq!(
        manager.exception_count(),
        MAX_CERTIFICATE_EXCEPTIONS,
        "the store keeps at most the bound"
    );
    let newest = host_name(&format!(
        "exception-{}.invalid",
        MAX_CERTIFICATE_EXCEPTIONS + 24
    ));
    let oldest = host_name("exception-0.invalid");
    assert!(
        manager.has_exception(&newest, port, &certificate),
        "the exception asked for last is the one kept"
    );
    assert!(
        !manager.has_exception(&oldest, port, &certificate),
        "the oldest is the one dropped"
    );

    let _ = server.close();
}

/// Property 4: a connection an exception let through says so. The handshake records it, and the security
/// information the embedder is given has a state of its own.
#[test]
fn a_connection_through_an_exception_is_reported_as_such() {
    let (server, url, certificate) = tls_server();
    let name = host_name("localhost");
    let port = server_port(&url);

    // The handshake, on a client of its own.
    let manager = CertificateErrorOverrideManager::new();
    manager.add_exception(name.clone(), port, &certificate);
    let client = create_http_client(create_tls_config(
        CACertificates::Default,
        false, /* ignore_certificate_errors */
        manager.clone(),
    ));
    let request = http::Request::builder()
        .uri(url.as_str().to_owned())
        .body(Empty::new().map_err(|never| match never {}).boxed())
        .expect("a request of this shape is valid");
    let handshake = spawn_blocking_task(async move {
        let response = client
            .request(request)
            .await
            .expect("the connection goes through");
        let info = response
            .extensions()
            .get::<TlsHandshakeInfo>()
            .expect("a TLS connection reports its handshake")
            .clone();
        let _ = BodyExt::collect(response.into_body()).await;
        info
    });
    assert!(
        handshake.used_certificate_exception,
        "an exception is what let this handshake through"
    );

    // The security information, over the fetch path, and what the embedder-facing event stream carries.
    let (devtools_sender, devtools_receiver) = unbounded();
    let mut context = new_fetch_context(Some(devtools_sender), None);
    context
        .state
        .override_manager
        .add_exception(name.clone(), port, &certificate);
    let response = fetch_with_context(document_request(url.clone()), &mut context);
    assert!(
        !response.is_network_error(),
        "the exception let the navigation through: {}",
        outcome(&response)
    );
    let security = response
        .tls_security_info
        .as_ref()
        .expect("a TLS connection reports its security information");
    assert_eq!(
        security.state,
        TlsSecurityState::SecureWithCertificateException,
        "the connection is not reported as plainly secure"
    );
    assert_eq!(
        security.state.to_string(),
        "secure-with-exception",
        "the state has a name of its own"
    );

    let mut reported = None;
    while let Ok(message) = devtools_receiver.try_recv() {
        if let DevtoolsControlMsg::FromChrome(ChromeToDevtoolsControlMsg::NetworkEvent(
            _,
            NetworkEvent::SecurityInfo(update),
        )) = message
            && let Some(security) = update.security_info.as_ref()
        {
            reported = Some(security.state);
        }
    }
    assert_eq!(
        reported,
        Some(TlsSecurityState::SecureWithCertificateException),
        "the security information reaches the embedder-facing event stream"
    );

    let _ = server.close();
}

/// Property 4 and 5: a connection made by ignoring certificate errors is the embedder's own switch, not
/// an exception, and is not reported as one.
#[test]
fn ignoring_certificate_errors_is_not_a_certificate_exception() {
    let (server, url, _) = tls_server();
    let manager = CertificateErrorOverrideManager::new();
    let mut context = context_for(state_with(&manager, true), true);
    let response = fetch_with_context(document_request(url.clone()), &mut context);
    assert!(
        !response.is_network_error(),
        "the embedder's switch still lets the connection through: {}",
        outcome(&response)
    );
    assert_eq!(
        manager.exception_count(),
        0,
        "nothing was recorded as an exception"
    );
    assert_eq!(
        response
            .tls_security_info
            .as_ref()
            .expect("a TLS connection reports its security information")
            .state,
        TlsSecurityState::Secure,
        "the connection is reported as secure, not as a certificate exception"
    );

    let _ = server.close();
}

/// Follow-up 1, point 2 (a): a TLS handshake that resumes asks the verifier nothing at all
/// (`tls13.rs:580` of the rustls in `~/.cargo`: "We *don't* reverify the certificate chain here"), so a
/// connection an exception let through must leave no session behind. The control for the fixture is
/// `tests/connector.rs::a_second_connection_to_a_host_resumes_the_tls_session`: over one TLS config and
/// with no exception in the way, the second handshake there does resume.
#[test]
fn a_connection_through_an_exception_leaves_no_tls_session_to_resume() {
    let (server, server_url, stats) = make_counting_tls_server(false /* h2 */, Duration::ZERO);
    let url = UrlWithBlobClaim::new(server_url, None);
    let certificate = server_certificate(&server);
    let manager = CertificateErrorOverrideManager::new();
    manager.add_exception(host_name("localhost"), server_port(&url), &certificate);

    // One TLS config, two states: the session store belongs to the config and the connection pool to the
    // state, so a state with a pool of its own is what shows whether the first connection left a session.
    let tls = tls_for(&manager, false);
    let mut first = context_for(state_with_tls(&manager, &tls), false);
    let response = fetch_with_context(document_request(url.clone()), &mut first);
    assert!(
        !response.is_network_error(),
        "the exception let the first connection through: {}",
        outcome(&response)
    );

    // A ticket is sent after the handshake, so give it the same allowance the control test gives it.
    std::thread::sleep(Duration::from_millis(200));

    let mut second = context_for(state_with_tls(&manager, &tls), false);
    let response = fetch_with_context(document_request(url.clone()), &mut second);
    assert!(
        !response.is_network_error(),
        "the second connection is covered by the same exception: {}",
        outcome(&response)
    );
    assert_eq!(
        stats.connections(),
        2,
        "the second request made a connection of its own"
    );
    assert_eq!(
        stats.resumed(),
        0,
        "a connection an exception let through left no session to resume"
    );
    assert_eq!(
        response
            .tls_security_info
            .as_ref()
            .expect("a TLS connection reports its security information")
            .state,
        TlsSecurityState::SecureWithCertificateException,
        "and it is reported as a connection the verifier looked at, not as a resumed one"
    );

    let _ = server.close();
}

/// Follow-up 1, point 3: an idle connection that an exception made is closed when the exception goes, so
/// the next request has to make the handshake again. Without this, taking an exception away only reaches
/// connections made afterwards and the page that is already open keeps working.
#[test]
fn withdrawing_an_exception_closes_the_connection_that_stands_on_it() {
    let (server, server_url, stats) = make_counting_tls_server(false /* h2 */, Duration::ZERO);
    let url = UrlWithBlobClaim::new(server_url, None);
    let certificate = server_certificate(&server);
    let name = host_name("localhost");
    let port = server_port(&url);
    let manager = CertificateErrorOverrideManager::new();
    manager.add_exception(name.clone(), port, &certificate);
    let mut context = context_for(state_with(&manager, false), false);

    let response = fetch_with_context(document_request(url.clone()), &mut context);
    assert!(
        !response.is_network_error(),
        "the exception lets the request through: {}",
        outcome(&response)
    );
    assert_eq!(stats.connections(), 1, "one connection for one request");
    assert_eq!(
        stats.closed(),
        0,
        "and it is left open, idle in this state's connection pool"
    );

    let open = stats.closed();
    assert!(manager.remove_exception(&name, port, &certificate));
    wait_until(
        "the withdrawn exception to close the connection standing on it",
        || stats.closed() > open,
    );
    let response = fetch_with_context(document_request(url.clone()), &mut context);
    assert!(
        matches!(
            response.get_network_error(),
            Some(NetworkError::SslValidation(..))
        ),
        "the pool had to make a new handshake, which nothing covers now: {}",
        outcome(&response)
    );
    assert_eq!(
        stats.connections(),
        2,
        "and it made exactly one new connection"
    );
    assert_eq!(
        stats.resumed(),
        0,
        "the connection it replaced left no session to fall back on either"
    );

    // Clearing the store does the same to every connection that stands on an exception.
    manager.add_exception(name.clone(), port, &certificate);
    let response = fetch_with_context(document_request(url.clone()), &mut context);
    assert!(
        !response.is_network_error(),
        "the new exception is honoured: {}",
        outcome(&response)
    );
    let open = stats.closed();
    manager.clear_exceptions();
    wait_until(
        "the clear to close the connection standing on the exception",
        || stats.closed() > open,
    );
    let response = fetch_with_context(document_request(url.clone()), &mut context);
    assert!(
        matches!(
            response.get_network_error(),
            Some(NetworkError::SslValidation(..))
        ),
        "a cleared store leaves no connection running behind it: {}",
        outcome(&response)
    );

    let _ = server.close();
}

/// Follow-up 1, point 2 (c): rustls shows its client session store the server name and nothing else, and
/// keys its in-memory store by that name alone, so a session kept on one port of a host is offered on
/// another port of the same host. Two ports of one test server is what shows this happening; a host an
/// exception covers is handed no session, so there is nothing to offer.
#[test]
fn a_tls_session_of_one_port_is_not_carried_to_another_port_of_an_exception_host() {
    let (server, first_url, second_url, stats) = make_counting_tls_server_pair();
    let first = UrlWithBlobClaim::new(first_url, None);
    let second = UrlWithBlobClaim::new(second_url, None);
    let certificate = server_certificate(&server);
    let name = host_name("localhost");

    // First the same pair with no exception anywhere: the session the first port left behind is what
    // opens the second one. If this did not hold, the assertion below would pass for the wrong reason.
    let clean = CertificateErrorOverrideManager::new();
    let mut plain = context_for(state_with(&clean, true), true);
    for url in [&first, &second] {
        let response = fetch_with_context(document_request(url.clone()), &mut plain);
        assert!(
            !response.is_network_error(),
            "an ordinary host answers on both ports: {}",
            outcome(&response)
        );
        // A ticket is sent after the handshake; the allowance `tests/connector.rs` uses for one.
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(
        stats.resumed(),
        1,
        "the session kept on the first port was offered and taken on the second"
    );
    let carried = stats.resumed();

    // The same two ports, now covered by exceptions. Each port has its own exception, because that is
    // what an exception is, and neither is a session the other could use.
    let manager = CertificateErrorOverrideManager::new();
    let mut excepted = context_for(state_with(&manager, false), false);
    for url in [&first, &second] {
        manager.add_exception(name.clone(), server_port(url), &certificate);
        let response = fetch_with_context(document_request(url.clone()), &mut excepted);
        assert!(
            !response.is_network_error(),
            "the exception for this port lets it through: {}",
            outcome(&response)
        );
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(
        stats.resumed(),
        carried,
        "neither port resumed on the other's session, and neither kept one to offer"
    );

    let _ = server.close();
}

/// Follow-up 1, point 4: the token a certificate failure is named by belongs to the connect that
/// recorded it. A record left for a host and port must not turn some later error of that same host and
/// port into a certificate page.
#[test]
fn a_stale_failure_record_does_not_follow_a_later_error_of_the_same_port() {
    let (server, server_url, stats) = make_counting_tls_server(false /* h2 */, Duration::ZERO);
    let url = UrlWithBlobClaim::new(server_url, None);
    let mut context = new_fetch_context(None, None);
    let manager = context.state.override_manager.clone();

    // Fail on the certificate, and leave the record unspent: nobody is asked to accept anything.
    let token = recorded_failure(&mut context, &url);
    assert!(!token.is_empty(), "the failure was recorded under a token");
    assert_eq!(manager.failure_count(), 1, "and it is still recorded");

    // Now the same host and port fails for a different reason: nothing is listening any more.
    let _ = server.close();
    wait_until("the test server to stop listening", || stats.stopped() == 1);
    let response = fetch_with_context(document_request(url.clone()), &mut context);
    assert!(
        response.is_network_error(),
        "a connection to a port that stopped listening cannot be fetched: {}",
        outcome(&response)
    );
    assert!(
        !matches!(
            response.get_network_error(),
            Some(NetworkError::SslValidation(..))
        ),
        "an error that was not this connect's certificate failure is not dressed as one: {}",
        outcome(&response)
    );
    assert_eq!(
        manager.failure_count(),
        1,
        "and the failure recorded earlier is exactly as untouched as it was"
    );
}

/// Follow-up 2, kept: a withdrawn exception sends nothing on the connection it stood on, whether the
/// request is a head the pool hands over or a body hyper has to write. The window the write side closes
/// is a withdrawal that lands after the read step of the poll a request is written in: hyper's
/// `poll_loop` (1.12.0:173-175) reads, then writes, then flushes, so a read answered before the withdrawal
/// is seen cannot stop the write that follows it in the same poll. One thread cannot order that interval,
/// so a run of the body case that also passes on code without the write fuse is the race, not the fuse
/// proved; `requests()` is what such a run would move, the server counting a request only once it has the
/// whole head.
#[test]
fn a_withdrawn_exception_sends_nothing_on_the_connection_it_stood_on() {
    let (server, server_url, stats) = make_counting_tls_server(false /* h2 */, Duration::ZERO);
    let url = UrlWithBlobClaim::new(server_url, None);
    let certificate = server_certificate(&server);
    let name = host_name("localhost");
    let port = server_port(&url);
    let manager = CertificateErrorOverrideManager::new();
    let mut context = context_for(state_with(&manager, false), false);

    manager.add_exception(name.clone(), port, &certificate);
    let response = fetch_with_context(document_request(url.clone()), &mut context);
    assert!(
        !response.is_network_error(),
        "the exception lets the first request through: {}",
        outcome(&response)
    );
    assert_eq!(
        stats.requests(),
        1,
        "and the server answered exactly that request"
    );
    assert_eq!(
        stats.closed(),
        0,
        "whose connection is left idle in the pool, parked in its read"
    );

    // Withdrawal and request back to back on this thread, with nothing between them to give the
    // connection task a turn, so the request may well be handed to the connection of the exception that
    // is gone. No byte of it may go out on that connection.
    assert!(manager.remove_exception(&name, port, &certificate));
    let response = fetch_with_context(document_request(url.clone()), &mut context);
    assert!(
        response.is_network_error(),
        "a withdrawn exception answers nothing: {}",
        outcome(&response)
    );
    assert_eq!(
        stats.requests(),
        1,
        "and no request was served on the connection that stood on it"
    );
    wait_until(
        "the connection of the withdrawn exception to be gone",
        || stats.closed() > 0,
    );

    // The write side: a request with a body is one hyper has to write.
    let body_request = || {
        RequestBuilder::new(Some(TEST_WEBVIEW_ID), url.clone(), Referrer::NoReferrer)
            .method(Method::POST)
            .body(Some(create_request_body_with_content(
                "a body that has to reach the server to be answered".to_owned(),
            )))
            .destination(Destination::Document)
            .origin(mock_origin())
            .pipeline_id(Some(TEST_PIPELINE_ID))
            .policy_container(Default::default())
            .build()
    };
    manager.add_exception(name.clone(), port, &certificate);
    let response = fetch_with_context(body_request(), &mut context);
    assert!(
        !response.is_network_error(),
        "the exception granted again is honoured: {}",
        outcome(&response)
    );
    let served = stats.requests();
    assert!(manager.remove_exception(&name, port, &certificate));
    let response = fetch_with_context(body_request(), &mut context);
    assert!(
        response.is_network_error(),
        "the withdrawn exception hands back no answer: {}",
        outcome(&response)
    );
    assert_eq!(
        stats.requests(),
        served,
        "and none of that request was written on the connection it stood on"
    );

    let _ = server.close();
}

/// Follow-up 4 (a): the store reaches every connection that stands on an exception, not only the one it
/// saw last. Two ports of one test server carry two exceptions and leave two connections pooled; taking
/// the first exception away ends the connection of the first port, and the second is untouched — the next
/// request to it is served on the connection already in the pool, so the server sees no new handshake.
#[test]
fn removing_one_exception_ends_the_connection_of_its_own_host_and_port() {
    let (server, first_url, second_url, stats) = make_counting_tls_server_pair();
    let first = UrlWithBlobClaim::new(first_url, None);
    let second = UrlWithBlobClaim::new(second_url, None);
    let certificate = server_certificate(&server);
    let name = host_name("localhost");
    let first_port = server_port(&first);
    let second_port = server_port(&second);
    let manager = CertificateErrorOverrideManager::new();
    let mut context = context_for(state_with(&manager, false), false);

    manager.add_exception(name.clone(), first_port, &certificate);
    manager.add_exception(name.clone(), second_port, &certificate);
    for url in [&first, &second] {
        let response = fetch_with_context(document_request(url.clone()), &mut context);
        assert!(
            !response.is_network_error(),
            "an exception of its own covers this port: {}",
            outcome(&response)
        );
    }
    assert_eq!(stats.connections(), 2, "one connection per port");
    assert_eq!(stats.closed(), 0, "and both are left idle in the pool");

    // The second is the connection that stood on an exception last, which is all a store that keeps one
    // link can see. The exception withdrawn here is the first one's.
    assert!(manager.remove_exception(&name, first_port, &certificate));
    wait_until("the connection of the withdrawn port to close", || {
        stats.closed() > 0
    });
    assert_eq!(
        stats.closed(),
        1,
        "exactly the connection of the exception that was withdrawn"
    );
    assert!(
        !manager.has_exception(&name, first_port, &certificate),
        "the first exception is gone"
    );
    assert!(
        manager.has_exception(&name, second_port, &certificate),
        "and the second stands"
    );

    let response = fetch_with_context(document_request(second.clone()), &mut context);
    assert!(
        !response.is_network_error(),
        "the surviving exception still lets its port through: {}",
        outcome(&response)
    );
    assert_eq!(
        stats.connections(),
        2,
        "served on the connection already pooled, so no new handshake was made"
    );
    assert_eq!(
        stats.closed(),
        1,
        "and the withdrawn port's connection is the only one that ended"
    );

    let _ = server.close();
}

/// Follow-up 4 (b): the same two exceptions and two connections, and `clear_exceptions` ends both. A
/// store that reaches one connection ends one of them and leaves the other running behind a cleared store.
#[test]
fn clearing_the_store_ends_the_connection_of_every_exception() {
    let (server, first_url, second_url, stats) = make_counting_tls_server_pair();
    let first = UrlWithBlobClaim::new(first_url, None);
    let second = UrlWithBlobClaim::new(second_url, None);
    let certificate = server_certificate(&server);
    let name = host_name("localhost");
    let first_port = server_port(&first);
    let second_port = server_port(&second);
    let manager = CertificateErrorOverrideManager::new();
    let mut context = context_for(state_with(&manager, false), false);

    manager.add_exception(name.clone(), first_port, &certificate);
    manager.add_exception(name.clone(), second_port, &certificate);
    for url in [&first, &second] {
        let response = fetch_with_context(document_request(url.clone()), &mut context);
        assert!(
            !response.is_network_error(),
            "both exceptions are honoured: {}",
            outcome(&response)
        );
    }
    assert_eq!(stats.connections(), 2, "one connection for each port");
    assert_eq!(stats.closed(), 0, "both idle in the pool");

    manager.clear_exceptions();
    wait_until("both pooled connections to close", || stats.closed() >= 2);
    assert_eq!(
        stats.closed(),
        2,
        "a cleared store ends every connection, not the one it can still reach"
    );
    assert_eq!(
        stats.connections(),
        2,
        "and no connection was made to do it"
    );

    for url in [&first, &second] {
        let response = fetch_with_context(document_request(url.clone()), &mut context);
        assert!(
            matches!(
                response.get_network_error(),
                Some(NetworkError::SslValidation(..))
            ),
            "with nothing in the store, a request to that port is a plain failing certificate again: {}",
            outcome(&response)
        );
    }

    let _ = server.close();
}

/// Follow-up 4 (c): two connections standing on one exception both end when it is removed. Two network
/// states over one TLS config is the shape of this, because a connection pool belongs to a client and a
/// client to a state, and both states connect through the same exception. Each of the two parks a read of
/// its own, so each has to be woken on its own.
#[test]
fn two_connections_on_one_exception_both_end_when_it_is_removed() {
    let (server, server_url, stats) = make_counting_tls_server(false /* h2 */, Duration::ZERO);
    let url = UrlWithBlobClaim::new(server_url, None);
    let certificate = server_certificate(&server);
    let name = host_name("localhost");
    let port = server_port(&url);
    let manager = CertificateErrorOverrideManager::new();
    let tls = tls_for(&manager, false);
    let mut first = context_for(state_with_tls(&manager, &tls), false);
    let mut second = context_for(state_with_tls(&manager, &tls), false);

    manager.add_exception(name.clone(), port, &certificate);
    for context in [&mut first, &mut second] {
        let response = fetch_with_context(document_request(url.clone()), context);
        assert!(
            !response.is_network_error(),
            "the exception lets both states through: {}",
            outcome(&response)
        );
    }
    assert_eq!(
        stats.connections(),
        2,
        "host, port and certificate are one exception over two connections"
    );
    assert_eq!(
        stats.resumed(),
        0,
        "and neither connection came out of a session, which is what an exception host is handed"
    );
    assert_eq!(stats.closed(), 0, "both idle in their own pools");

    assert!(manager.remove_exception(&name, port, &certificate));
    wait_until(
        "both connections of the withdrawn exception to close",
        || stats.closed() >= 2,
    );
    assert_eq!(
        stats.closed(),
        2,
        "the withdrawal reached each connection through the link of its own"
    );

    let _ = server.close();
}

/// Follow-up 4 (d): an exception the store gave up to stay bounded ends the connection that stood on it,
/// even when a different exception's connection is the one that was used last.
#[test]
fn an_evicted_exception_ends_the_connection_that_stood_on_it() {
    let (server, first_url, second_url, stats) = make_counting_tls_server_pair();
    let first = UrlWithBlobClaim::new(first_url, None);
    let second = UrlWithBlobClaim::new(second_url, None);
    let certificate = server_certificate(&server);
    let name = host_name("localhost");
    let first_port = server_port(&first);
    let second_port = server_port(&second);
    let manager = CertificateErrorOverrideManager::new();
    let mut context = context_for(state_with(&manager, false), false);

    manager.add_exception(name.clone(), first_port, &certificate);
    let response = fetch_with_context(document_request(first.clone()), &mut context);
    assert!(
        !response.is_network_error(),
        "the first exception is honoured: {}",
        outcome(&response)
    );
    manager.add_exception(name.clone(), second_port, &certificate);
    let response = fetch_with_context(document_request(second.clone()), &mut context);
    assert!(
        !response.is_network_error(),
        "and the second, which is the connection used last: {}",
        outcome(&response)
    );
    assert_eq!(
        stats.connections(),
        2,
        "one pooled connection for each port"
    );
    assert_eq!(stats.closed(), 0, "and neither has ended");

    // The names are only store keys and `.invalid` is reserved for tests by RFC 6761 section 2, so no
    // connection is ever made to any of these pairs. One more exception than the bound, and the oldest
    // is the first port's.
    for index in 0..(MAX_CERTIFICATE_EXCEPTIONS - 1) {
        manager.add_exception(
            host_name(&format!("evict-{index}.invalid")),
            first_port,
            &certificate,
        );
    }
    assert_eq!(
        manager.exception_count(),
        MAX_CERTIFICATE_EXCEPTIONS,
        "the store is at its bound"
    );
    assert!(
        !manager.has_exception(&name, first_port, &certificate),
        "the oldest exception is the one evicted"
    );
    assert!(
        manager.has_exception(&name, second_port, &certificate),
        "and the connection used last stands on an exception that was kept"
    );
    wait_until("the connection of the evicted exception to close", || {
        stats.closed() > 0
    });
    assert_eq!(
        stats.closed(),
        1,
        "the evicted exception's connection, not the one used last"
    );

    let response = fetch_with_context(document_request(second.clone()), &mut context);
    assert!(
        !response.is_network_error(),
        "the kept exception still serves its port: {}",
        outcome(&response)
    );
    assert_eq!(
        stats.connections(),
        2,
        "on the connection it already had, so the eviction reached no further than the exception it gave up"
    );

    let _ = server.close();
}
