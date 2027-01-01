/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Javascript Evaluator API unit tests.
mod common;

use std::rc::Rc;
use std::time::{Duration, Instant};

use http::{HeaderName, HeaderValue};
use http_body_util::combinators::BoxBody;
use hyper::body::{Bytes, Incoming};
use hyper::{Request as HyperRequest, Response as HyperResponse};
use net::test_util::{make_body, make_server};
use servo::{JSValue, JavaScriptEvaluationError, WebViewBuilder};

use crate::common::{ServoTest, WebViewDelegateImpl, evaluate_javascript};

#[test]
fn test_evaluate_javascript_basic() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .build();

    let result = evaluate_javascript(&servo_test, webview.clone(), "undefined");
    assert_eq!(result, Ok(JSValue::Undefined));

    let result = evaluate_javascript(&servo_test, webview.clone(), "null");
    assert_eq!(result, Ok(JSValue::Null));

    let result = evaluate_javascript(&servo_test, webview.clone(), "42");
    assert_eq!(result, Ok(JSValue::Number(42.0)));

    let result = evaluate_javascript(&servo_test, webview.clone(), "3 + 4");
    assert_eq!(result, Ok(JSValue::Number(7.0)));

    let result = evaluate_javascript(&servo_test, webview.clone(), "'abc' + 'def'");
    assert_eq!(result, Ok(JSValue::String("abcdef".into())));

    let result = evaluate_javascript(&servo_test, webview.clone(), "let foo = {blah: 123}; foo");
    assert!(matches!(result, Ok(JSValue::Object(_))));
    if let Ok(JSValue::Object(values)) = result {
        assert_eq!(values.len(), 1);
        assert_eq!(values.get("blah"), Some(&JSValue::Number(123.0)));
    }

    let result = evaluate_javascript(&servo_test, webview.clone(), "[1, 2, 3, 4]");
    let expected = JSValue::Array(vec![
        JSValue::Number(1.0),
        JSValue::Number(2.0),
        JSValue::Number(3.0),
        JSValue::Number(4.0),
    ]);
    assert_eq!(result, Ok(expected));

    let result = evaluate_javascript(&servo_test, webview.clone(), "window");
    assert!(matches!(result, Ok(JSValue::Window(..))));

    let result = evaluate_javascript(&servo_test, webview.clone(), "document.body");
    assert!(matches!(result, Ok(JSValue::Element(..))));

    let result = evaluate_javascript(
        &servo_test,
        webview.clone(),
        "document.body.attachShadow({mode: 'open'})",
    );
    assert!(matches!(result, Ok(JSValue::ShadowRoot(..))));

    let result = evaluate_javascript(&servo_test, webview.clone(), "document.body.shadowRoot");
    assert!(matches!(result, Ok(JSValue::ShadowRoot(..))));

    let result = evaluate_javascript(
        &servo_test,
        webview.clone(),
        "document.body.innerHTML += '<iframe>'; frames[0]",
    );
    assert!(matches!(result, Ok(JSValue::Frame(..))));

    let result = evaluate_javascript(&servo_test, webview.clone(), "lettt badsyntax = 123");
    assert_eq!(result, Err(JavaScriptEvaluationError::CompilationFailure));

    let result = evaluate_javascript(&servo_test, webview.clone(), "throw new Error()");
    assert!(matches!(
        result,
        Err(JavaScriptEvaluationError::EvaluationFailure(_))
    ));
}

#[test]
fn test_evaluate_javascript_panic() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .build();

    let input = "location";
    let result = evaluate_javascript(&servo_test, webview.clone(), input);
    assert!(matches!(result, Ok(JSValue::Object(..))));
}

#[test]
fn navigator_service_worker_accepts_a_message_handler() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .build();

    // Without `dom_serviceworker_enabled` the attribute is not exposed at all, so this throws
    // `TypeError: Cannot set properties of undefined (setting 'onmessage')`.
    let result = evaluate_javascript(
        &servo_test,
        webview.clone(),
        "navigator.serviceWorker.onmessage = () => {}; typeof navigator.serviceWorker.onmessage",
    );
    assert_eq!(result, Ok(JSValue::String("function".into())));

    let result = evaluate_javascript(
        &servo_test,
        webview.clone(),
        "typeof navigator.serviceWorker.addEventListener",
    );
    assert_eq!(result, Ok(JSValue::String("function".into())));
}

/// A page that awaits `navigator.serviceWorker.getRegistrations()` must get past the await and
/// keep running. pokoin's `/market/card-url-boot.js` did `await getRegistrations()` at line 2,
/// the call threw a `TypeError` because the member was missing from the IDL, and the throw
/// aborted the whole script, so its card-URL routing never ran.
#[test]
fn navigator_service_worker_get_registrations_resolves_and_the_page_continues() {
    static PAGE: &'static [u8] = b"<!DOCTYPE html><p id=\"para\">Some text here</p>";
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            *response.body_mut() = make_body(PAGE.to_vec());
        };
    let (server, url) = make_server(handler);

    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(url.url().into_url())
        .build();
    servo_test.spin(|| webview.url() != Some(url.url().into_url()));
    server.close();

    // `http://localhost` is a secure context, so the container must hand back a list, never a
    // rejection, whatever the service worker backend holds for this origin.
    let result = evaluate_javascript(
        &servo_test,
        webview.clone(),
        "typeof navigator.serviceWorker.getRegistrations",
    );
    assert_eq!(result, Ok(JSValue::String("function".into())));

    let start = Instant::now();
    let _ = evaluate_javascript(
        &servo_test,
        webview.clone(),
        "window.__boot = 'pending'; \
         (async () => { \
           const registrations = await navigator.serviceWorker.getRegistrations(); \
           window.__boot = Array.isArray(registrations) && registrations.length === 0 ? \
             'resumed-empty' : 'resumed-unexpected'; \
         })().catch((error) => { window.__boot = 'rejected: ' + error; });",
    );

    let outcome = loop {
        let value = evaluate_javascript(&servo_test, webview.clone(), "window.__boot");
        match &value {
            Ok(JSValue::String(state)) if state != "pending" => break state.clone(),
            _ if start.elapsed() >= Duration::from_secs(30) => {
                panic!("getRegistrations() never settled, last evaluation was {value:?}");
            },
            _ => {},
        }
        servo_test.servo().spin_event_loop();
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(outcome, "resumed-empty");
}

#[test]
fn runs_in_csp_restricted() {
    let servo_test = ServoTest::new();

    static MESSAGE: &'static [u8] = b"<!DOCTYPE html><p id=\"para\">Some text here</p>";
    let handler =
        move |_: HyperRequest<Incoming>,
              response: &mut HyperResponse<BoxBody<Bytes, hyper::Error>>| {
            println!("Request");
            response.headers_mut().insert(
                HeaderName::from_static("content-security-policy"),
                HeaderValue::from_static("sandbox"),
            );
            *response.body_mut() = make_body(MESSAGE.to_vec());
        };
    let (server, url) = make_server(handler);

    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .url(url.url().into_url())
        .build();
    servo_test.spin(|| webview.url() != Some(url.url().into_url()));
    server.close();

    let result = evaluate_javascript(&servo_test, webview.clone(), "document.readyState");
    assert_eq!(result, Ok(JSValue::String("complete".into())));
}
