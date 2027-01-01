/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Tests for the webdriver-active flag, which `navigator.webdriver` reports.
mod common;

use std::rc::Rc;

use servo::{JSValue, WebDriverCommandMsg, WebView, WebViewBuilder};

use crate::common::{ServoTest, WebViewDelegateImpl, evaluate_javascript};

fn webdriver_of(servo_test: &ServoTest, webview: WebView) -> JSValue {
    evaluate_javascript(servo_test, webview, "navigator.webdriver")
        .expect("`navigator.webdriver` should always be readable")
}

#[test]
fn navigator_webdriver_follows_the_state_of_remote_control() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .build();

    // Nothing controls this browser, so the flag must report false.
    assert_eq!(
        webdriver_of(&servo_test, webview.clone()),
        JSValue::Boolean(false)
    );

    // The getter reads the flag on every access, so a page that asks again after the state
    // changes gets the new answer.
    servo_test.servo().set_webdriver_active(true);
    assert_eq!(
        webdriver_of(&servo_test, webview.clone()),
        JSValue::Boolean(true)
    );

    // A window that opens while the browser is remote controlled starts with the flag set too.
    let second = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate)
        .build();
    assert_eq!(
        webdriver_of(&servo_test, second.clone()),
        JSValue::Boolean(true)
    );

    servo_test.servo().set_webdriver_active(false);
    assert_eq!(webdriver_of(&servo_test, webview), JSValue::Boolean(false));
    assert_eq!(webdriver_of(&servo_test, second), JSValue::Boolean(false));
}

/// A WebDriver session and an embedder are two separate claims on the same flag, so neither
/// of them giving up may hide the other from a page. `execute_webdriver_command` is the door
/// this engine's own WebDriver server uses, from session creation to session teardown.
#[test]
fn navigator_webdriver_survives_one_controller_leaving_early() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate)
        .build();

    servo_test
        .servo()
        .execute_webdriver_command(WebDriverCommandMsg::SetWebDriverActive(true));
    assert_eq!(
        webdriver_of(&servo_test, webview.clone()),
        JSValue::Boolean(true)
    );

    servo_test.servo().set_webdriver_active(true);

    // The session ends while the embedder is still in control.
    servo_test
        .servo()
        .execute_webdriver_command(WebDriverCommandMsg::SetWebDriverActive(false));
    assert_eq!(
        webdriver_of(&servo_test, webview.clone()),
        JSValue::Boolean(true)
    );

    // The embedder lets go while a session is still open.
    servo_test
        .servo()
        .execute_webdriver_command(WebDriverCommandMsg::SetWebDriverActive(true));
    servo_test.servo().set_webdriver_active(false);
    assert_eq!(
        webdriver_of(&servo_test, webview.clone()),
        JSValue::Boolean(true)
    );

    // Only the last controller going away reaches a page as false.
    servo_test
        .servo()
        .execute_webdriver_command(WebDriverCommandMsg::SetWebDriverActive(false));
    assert_eq!(webdriver_of(&servo_test, webview), JSValue::Boolean(false));
}
