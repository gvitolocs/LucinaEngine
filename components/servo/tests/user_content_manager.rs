/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! [`UserContentManager`] API unit tests.
extern crate lucina_engine as servo;

mod common;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use http::header::CONTENT_TYPE;
use http::{HeaderValue, StatusCode};
use net::test_util::{make_body, make_server};
use servo::{
    CreateNewWebViewRequest, JSValue, LoadStatus, RenderingContext, Servo, UserContentManager,
    UserScript, UserStyleSheet, WebView, WebViewBuilder, WebViewDelegate,
};
use url::Url;

use crate::common::{ServoTest, evaluate_javascript};

/// Spin the Servo event loop until `callback` returns `false`, giving up after `max_spins`
/// iterations so that a test which never reaches its condition reports instead of hanging.
fn spin_bounded(servo_test: &ServoTest, max_spins: usize, mut callback: impl FnMut() -> bool) {
    for _ in 0..max_spins {
        if !callback() {
            return;
        }
        servo_test.servo().spin_event_loop();
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn test_user_content_manager_empty() {
    let servo_test = ServoTest::new();
    let user_content_manager = UserContentManager::new(servo_test.servo());
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .user_content_manager(Rc::new(user_content_manager))
        .url(Url::parse("data:text/html,Hello World").unwrap())
        .build();

    let result = evaluate_javascript(&servo_test, webview.clone(), "window.fromUserContentScript");
    assert_eq!(result, Ok(JSValue::Undefined));
}

#[test]
fn test_user_content_manager_user_script() {
    let servo_test = ServoTest::new();

    // Use a http server instead of a data url to allow the `webview.reload()` call below to reuse
    // the exisitng script thread. This is necessary to test that mutations on a `UserContentManager`
    // take effect on script threads created before the mutation.
    let (_, url) = make_server(move |_, response| {
        *response.body_mut() = make_body(b"<!DOCTYPE html>\nHello".to_vec());
    });

    let user_content_manager = Rc::new(UserContentManager::new(servo_test.servo()));
    user_content_manager.add_script(Rc::new("window.fromUserContentScript = 42;".into()));

    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .user_content_manager(user_content_manager.clone())
        .url(url.as_url().clone())
        .build();

    let result = evaluate_javascript(&servo_test, webview.clone(), "window.fromUserContentScript");
    assert_eq!(result, Ok(JSValue::Number(42.0)));

    // Add a second user script to the `UserContentManager`.
    let second_user_script = Rc::new(UserScript::from("window.fromSecondUserContentScript = 32;"));
    user_content_manager.add_script(second_user_script.clone());

    // The second user script must immediately take effect in any new WebViews.
    let new_webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .user_content_manager(user_content_manager.clone())
        .url(Url::parse("data:text/html,<!DOCTYPE html>").unwrap())
        .build();

    let result = evaluate_javascript(
        &servo_test,
        new_webview,
        "window.fromSecondUserContentScript",
    );
    assert_eq!(result, Ok(JSValue::Number(32.0)));

    // The existing page in the first webview must not be affected since we haven't reloaded yet.
    let result = evaluate_javascript(
        &servo_test,
        webview.clone(),
        "window.fromSecondUserContentScript",
    );
    assert_eq!(result, Ok(JSValue::Undefined));

    // Now trigger a reload and ensure the second user script has effect on the page.
    webview.reload();

    let result = evaluate_javascript(
        &servo_test,
        webview.clone(),
        "window.fromSecondUserContentScript",
    );

    assert_eq!(result, Ok(JSValue::Number(32.0)));

    // Test that removing the user script works. Trigger a reload and ensure the second user script
    // no longer has effect on the page.
    user_content_manager.remove_script(second_user_script);
    webview.reload();

    let result = evaluate_javascript(&servo_test, webview, "window.fromSecondUserContentScript");

    assert_eq!(result, Ok(JSValue::Undefined));
}

/// User scripts must already be installed when the first page script runs, even for a document
/// that arrives in a single chunk (like a `data:` URL), where the parser executes the `<script>`
/// elements of the document as soon as it reaches them.
///
/// They are installed from `HTMLHeadElement::post_connection_steps`, which `Node::insert` runs as
/// soon as the script and layout blockers of the `<head>` insertion are removed. That is the
/// earliest point where content JS and layout are both permitted, and it is still before the
/// parser reaches the first `<script>` element of the document.
#[test]
fn test_user_content_manager_runs_before_page_scripts() {
    let servo_test = ServoTest::new();

    let user_content_manager = Rc::new(UserContentManager::new(servo_test.servo()));
    user_content_manager.add_script(Rc::new(
        "window.fromUserContentScript = 42; \
         window.userScriptRunCount = (window.userScriptRunCount || 0) + 1; \
         window.userScriptHeadWidth = document.head.offsetWidth; \
         document.documentElement.setAttribute('data-user-script', 'ran');"
            .into(),
    ));

    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .user_content_manager(user_content_manager)
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html>\
                <head><script>\
                    window.seenInHead = typeof window.fromUserContentScript === 'number' ? \
                        window.fromUserContentScript : 'missing';\
                </script></head>\
                <body><script>\
                    window.seenInBody = typeof window.fromUserContentScript === 'number' ? \
                        window.fromUserContentScript : 'missing';\
                </script></body>",
            )
            .unwrap(),
        )
        .build();

    let result = evaluate_javascript(&servo_test, webview.clone(), "window.seenInHead");
    assert_eq!(result, Ok(JSValue::Number(42.0)));

    let result = evaluate_javascript(&servo_test, webview.clone(), "window.seenInBody");
    assert_eq!(result, Ok(JSValue::Number(42.0)));

    // Layout has to be queryable from the user script. `<head>` is `display: none`, so the value
    // is expected to be zero; the point is that reading it does not trip the script/layout
    // blocker assertions.
    let result = evaluate_javascript(
        &servo_test,
        webview.clone(),
        "window.userScriptHeadWidth",
    );
    assert_eq!(result, Ok(JSValue::Number(0.0)));

    // The user script mutated the DOM before the page's own scripts ran.
    let result = evaluate_javascript(
        &servo_test,
        webview.clone(),
        "document.documentElement.getAttribute('data-user-script')",
    );
    assert_eq!(result, Ok(JSValue::String("ran".into())));

    // Inserting another `<head>` must not run the user scripts a second time.
    let _ = evaluate_javascript(
        &servo_test,
        webview.clone(),
        "document.documentElement.prepend(document.createElement('head'))",
    );

    let result = evaluate_javascript(&servo_test, webview, "window.userScriptRunCount");
    assert_eq!(result, Ok(JSValue::Number(1.0)));
}

/// The `<head>` post-connection hook also runs for a document that the parser fills in from a
/// `srcdoc` attribute, so that path has to keep working.
///
/// Note that iframes do not currently receive an embedder `UserContentManager`
/// (`HTMLIFrameElement` builds its `NewPipelineInfo` with `user_content_manager_id: None`), so
/// this asserts that the srcdoc document's own first inline script still runs and that the parent
/// document's user scripts are not executed a second time.
#[test]
fn test_user_content_manager_runs_before_first_script_in_srcdoc() {
    let servo_test = ServoTest::new();

    let user_content_manager = Rc::new(UserContentManager::new(servo_test.servo()));
    user_content_manager.add_script(Rc::new(
        "window.userScriptRunCount = (window.userScriptRunCount || 0) + 1;".into(),
    ));

    // The srcdoc frame inherits the opaque origin of the `data:` parent, so it reports back
    // through `postMessage` instead of the parent reaching into its window.
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .user_content_manager(user_content_manager)
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html>\
                <body>\
                <script>\
                    window.srcdocResults = {};\
                    addEventListener('message', (event) => {\
                        window.srcdocResults[event.data[0]] = event.data[1];\
                    });\
                </script>\
                <iframe srcdoc='<!DOCTYPE html>\
                    <head><script>\
                        window.srcdocHeadWidth = document.head.offsetWidth;\
                        parent.postMessage(['head', window.srcdocHeadWidth], '*');\
                    </script></head>\
                    <body><script>parent.postMessage(['body', 1], '*');</script></body>'>\
                </iframe>\
                </body>",
            )
            .unwrap(),
        )
        .build();

    spin_bounded(&servo_test, 10_000, || {
        !matches!(
            evaluate_javascript(
                &servo_test,
                webview.clone(),
                "Object.keys(window.srcdocResults || {}).length",
            ),
            Ok(JSValue::Number(count)) if count >= 2.0,
        )
    });

    let result = evaluate_javascript(&servo_test, webview.clone(), "window.srcdocResults.head");
    assert_eq!(result, Ok(JSValue::Number(0.0)));

    let result = evaluate_javascript(&servo_test, webview.clone(), "window.srcdocResults.body");
    assert_eq!(result, Ok(JSValue::Number(1.0)));

    // The srcdoc document is a separate document; the parent's user scripts ran once for it.
    let result = evaluate_javascript(&servo_test, webview, "window.userScriptRunCount");
    assert_eq!(result, Ok(JSValue::Number(1.0)));
}

#[test]
fn test_user_content_manager_for_auxiliary_webviews() {
    let servo_test = ServoTest::new();
    struct WebViewAuxiliaryTestDelegate {
        servo: Servo,
        rendering_context: Rc<dyn RenderingContext>,
        auxiliary_webview: RefCell<Option<WebView>>,
    }

    impl WebViewDelegate for WebViewAuxiliaryTestDelegate {
        fn request_create_new(&self, _parent_webview: WebView, request: CreateNewWebViewRequest) {
            let user_content_manager_for_auxiliary_webview = UserContentManager::new(&self.servo);
            // Add a different user script to the `UserContentManager` of auxiliary webview.
            user_content_manager_for_auxiliary_webview.add_script(Rc::new(
                "window.fromAuxiliaryUserContentScript = 32;".into(),
            ));
            let auxiliary_webview = request
                .builder(self.rendering_context.clone())
                .user_content_manager(Rc::new(user_content_manager_for_auxiliary_webview))
                .build();
            self.auxiliary_webview
                .borrow_mut()
                .replace(auxiliary_webview.clone());
        }
    }

    let delegate = Rc::new(WebViewAuxiliaryTestDelegate {
        servo: servo_test.servo.clone(),
        rendering_context: servo_test.rendering_context.clone(),
        auxiliary_webview: RefCell::new(None),
    });

    let user_content_manager = UserContentManager::new(servo_test.servo());
    user_content_manager.add_script(Rc::new("window.fromUserContentScript = 42;".into()));

    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate.clone())
        .user_content_manager(Rc::new(user_content_manager))
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html>\
                <script>\
                    onload = () => window.open('data:text/html,<title>Auxiliary WebView</title>')\
                </script>",
            )
            .unwrap(),
        )
        .build();

    let load_webview = webview.clone();
    let delegate_clone = delegate.clone();
    let _ = servo_test.spin(move || {
        load_webview.load_status() != LoadStatus::Complete
            || delegate_clone
                .auxiliary_webview
                .borrow()
                .as_ref()
                .is_none_or(|auxiliary_webview| {
                    auxiliary_webview.page_title() != Some("Auxiliary WebView".into())
                })
    });

    let result = evaluate_javascript(
        &servo_test,
        webview.clone(),
        "[ window.fromUserContentScript, window.fromAuxiliaryUserContentScript ]",
    );
    assert_eq!(
        result,
        Ok(JSValue::Array(vec![
            JSValue::Number(42.0),
            JSValue::Undefined
        ]))
    );

    let auxiliary_webview = delegate
        .auxiliary_webview
        .borrow_mut()
        .take()
        .expect("Gauranteed by spin");

    let result = evaluate_javascript(
        &servo_test,
        auxiliary_webview.clone(),
        "[ window.fromUserContentScript, window.fromAuxiliaryUserContentScript ]",
    );

    assert_eq!(
        result,
        Ok(JSValue::Array(vec![
            JSValue::Undefined,
            JSValue::Number(32.0),
        ]))
    );
}

#[test]
fn test_user_content_manager_for_user_stylesheets() {
    let servo_test = ServoTest::new();

    let user_content_manager = Rc::new(UserContentManager::new(servo_test.servo()));

    #[cfg(not(target_os = "windows"))]
    let url = Url::from_file_path("/test/test.css").unwrap();
    #[cfg(target_os = "windows")]
    let url = Url::from_file_path("C:\\test\\test.css").unwrap();

    let user_stylesheet = Rc::new(UserStyleSheet::new(
        "div { width: 100px; height: 50px }\
        p { width: 200px; height: 200px }"
            .into(),
        url,
    ));
    user_content_manager.add_stylesheet(user_stylesheet.clone());

    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .user_content_manager(user_content_manager.clone())
        .url(
            Url::parse(
                "data:text/html,<!DOCTYPE html>\
                        <style>p { width: 300px; height: 300px }</style>\
                        <div id='div1'></div><p id='p1'>test paragraph</p>",
            )
            .unwrap(),
        )
        .build();

    let result = evaluate_javascript(
        &servo_test,
        webview.clone(),
        "[ div1.offsetWidth, div1.offsetHeight, p1.offsetWidth, p1.offsetHeight ]",
    );
    assert_eq!(
        result,
        Ok(JSValue::Array(vec![
            // `div` elements uses the rules from the user stylesheet since the author stylesheet doesn't
            // have any rules that match `div`s.
            JSValue::Number(100.0),
            JSValue::Number(50.0),
            // `p` element uses the rules from author stylesheet as they have precendece over user
            // rules from user stylesheets.
            JSValue::Number(300.0),
            JSValue::Number(300.0),
        ]))
    );

    // Test that removing the stylesheet works.
    user_content_manager.remove_stylesheet(user_stylesheet);
    webview.reload();

    let result = evaluate_javascript(&servo_test, webview.clone(), "div1.offsetHeight");

    assert_eq!(result, Ok(JSValue::Number(0.0)));
}

/// A linked stylesheet is applied for any successful HTTP status, not only for `200 OK`: a `203`
/// response carrying `text/css` has to reach the styling processing model. A failing status and a
/// non-`text/css` content type still have to be rejected.
///
/// The check runs inside iframes on a second loopback origin, so the parent document and the
/// stylesheet live on different origins. The children report their computed width back through
/// `postMessage`, because the parent cannot read a cross-origin frame's style.
#[test]
fn test_linked_stylesheet_accepts_203_and_rejects_404_and_wrong_mime() {
    let servo_test = ServoTest::new();

    static CHILD_PAGE: &str = "\
<!DOCTYPE html>\
<html><head>\
<link rel=\"stylesheet\" href=\"{stylesheet}\">\
</head><body>\
<div id=\"target\" style=\"display:inline-block\"></div>\
<script>\
addEventListener('load', () => {\
    var width = parseInt(getComputedStyle(document.getElementById('target')).width, 10);\
    parent.postMessage([location.pathname, width], '*');\
});\
</script>\
</body></html>";

    static PARENT_PAGE: &str = "\
<!DOCTYPE html>\
<html><body>\
<script>\
window.cssWidths = {};\
addEventListener('message', (event) => {\
    window.cssWidths[event.data[0]] = event.data[1];\
});\
</script>\
<iframe src=\"{child}/ok-200.html\"></iframe>\
<iframe src=\"{child}/ok-203.html\"></iframe>\
<iframe src=\"{child}/not-found.html\"></iframe>\
<iframe src=\"{child}/wrong-mime.html\"></iframe>\
</body></html>";

    // The second loopback origin, so that the iframes are cross-origin relative to the parent.
    let (_child_server, child_url) = make_server(move |request, response| {
        let path = request.uri().path();
        let stylesheet = match path {
            "/ok-200.html" => "/style-200.css",
            "/ok-203.html" => "/style-203.css",
            "/not-found.html" => "/style-404.css",
            "/wrong-mime.html" => "/style-plain.css",
            _ => "",
        };

        match path {
            "/style-200.css" => {
                *response.status_mut() = StatusCode::OK;
                response
                    .headers_mut()
                    .insert(CONTENT_TYPE, HeaderValue::from_static("text/css"));
                *response.body_mut() = make_body(b"#target { width: 111px }".to_vec());
            },
            "/style-203.css" => {
                *response.status_mut() = StatusCode::from_u16(203).unwrap();
                response
                    .headers_mut()
                    .insert(CONTENT_TYPE, HeaderValue::from_static("text/css"));
                *response.body_mut() = make_body(b"#target { width: 123px }".to_vec());
            },
            "/style-404.css" => {
                *response.status_mut() = StatusCode::NOT_FOUND;
                response
                    .headers_mut()
                    .insert(CONTENT_TYPE, HeaderValue::from_static("text/css"));
                *response.body_mut() = make_body(b"#target { width: 789px }".to_vec());
            },
            "/style-plain.css" => {
                *response.status_mut() = StatusCode::OK;
                response
                    .headers_mut()
                    .insert(CONTENT_TYPE, HeaderValue::from_static("text/plain"));
                *response.body_mut() = make_body(b"not a stylesheet".to_vec());
            },
            path if path.ends_with(".html") => {
                response
                    .headers_mut()
                    .insert(CONTENT_TYPE, HeaderValue::from_static("text/html"));
                *response.body_mut() = make_body(
                    CHILD_PAGE
                        .replace("{stylesheet}", stylesheet)
                        .into_bytes(),
                );
            },
            _ => {
                *response.status_mut() = StatusCode::NOT_FOUND;
            },
        }
    });

    let child_origin = child_url.as_url().clone();
    let (_parent_server, parent_url) = make_server(move |_, response| {
        response
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("text/html"));
        *response.body_mut() = make_body(
            PARENT_PAGE
                .replace("{child}", child_origin.as_str())
                .into_bytes(),
        );
    });

    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .url(parent_url.as_url().clone())
        .build();

    spin_bounded(&servo_test, 20_000, || {
        !matches!(
            evaluate_javascript(
                &servo_test,
                webview.clone(),
                "Object.keys(window.cssWidths || {}).length",
            ),
            Ok(JSValue::Number(count)) if count >= 4.0,
        )
    });

    assert_eq!(
        evaluate_javascript(
            &servo_test,
            webview.clone(),
            "window.cssWidths['/ok-200.html']"
        ),
        Ok(JSValue::Number(111.0))
    );
    assert_eq!(
        evaluate_javascript(
            &servo_test,
            webview.clone(),
            "window.cssWidths['/ok-203.html']"
        ),
        Ok(JSValue::Number(123.0))
    );
    assert_eq!(
        evaluate_javascript(
            &servo_test,
            webview.clone(),
            "window.cssWidths['/not-found.html']"
        ),
        Ok(JSValue::Number(0.0))
    );
    assert_eq!(
        evaluate_javascript(
            &servo_test,
            webview.clone(),
            "window.cssWidths['/wrong-mime.html']"
        ),
        Ok(JSValue::Number(0.0))
    );
}
