/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Servo API unit tests.
//!
//! Since all Servo tests must run serially on the same thread, it is important
//! that tests never panic. In order to ensure this, use `anyhow::ensure!` instead
//! of `assert!` for test assertions. `ensure!` will produce a `Result::Err` in
//! place of panicking.

#[expect(dead_code)]
mod common;

use std::cell::RefCell;
use std::rc::Rc;

use servo::{MemoryPressureLevel, WebView, WebViewBuilder, WebViewDelegate};
use url::Url;

use common::ServoTest;

#[test]
fn test_simple_start_and_stop_servo() {
    // The drop implementation of `Servo` will trigger the shutdown processs and also spin the
    // event loop until shutdown is complete.
    ServoTest::new();
}

/// A delegate that keeps the session history the embedder was last told about, so that a test can
/// see whether memory pressure took entries away from it.
struct HistoryRecordingDelegate {
    entries: Rc<RefCell<Vec<Url>>>,
}

impl WebViewDelegate for HistoryRecordingDelegate {
    fn notify_history_changed(&self, _webview: WebView, entries: Vec<Url>, _current: usize) {
        *self.entries.borrow_mut() = entries;
    }
}

/// A `WebView` that has loaded `count` pages, and the session history the embedder knows about.
struct LoadedWebview {
    webview: WebView,
    entries: Rc<RefCell<Vec<Url>>>,
}

fn page_url(page: usize) -> Url {
    Url::parse(&format!("data:text/html,<title>Page{page}</title>")).expect("valid data url")
}

/// Load `count` pages into a new `WebView`, waiting for each one to be shown.
fn load_pages(servo_test: &ServoTest, count: usize) -> LoadedWebview {
    let entries = Rc::new(RefCell::new(Vec::new()));
    let delegate = Rc::new(HistoryRecordingDelegate {
        entries: entries.clone(),
    });
    let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate)
        .url(page_url(1))
        .build();
    wait_for_title(servo_test, &webview, "Page1");

    for page in 2..=count {
        let title = format!("Page{page}");
        webview.load(page_url(page));
        let webview = webview.clone();
        servo_test.spin(move || webview.page_title() != Some(title.clone()));
    }

    LoadedWebview { webview, entries }
}

/// Wait for `webview` to be showing `title`, which is how a test knows a navigation has finished.
fn wait_for_title(servo_test: &ServoTest, webview: &WebView, title: &str) {
    let expected = title.to_owned();
    let webview = webview.clone();
    servo_test.spin(move || webview.page_title() != Some(expected.clone()));
}

/// Each entry of a `WebView`'s session history can keep a whole document alive, so it is what
/// memory pressure has the most to take back. Servo's counterpart of Chromium's
/// `MemoryPressureListener` takes those documents back without waiting for a navigation, but keeps
/// the entries: the user's back and forward list survives, and traversing to a discarded entry
/// reloads it.
#[test]
fn test_notify_memory_pressure_discards_documents_and_keeps_the_history() {
    let servo_test = ServoTest::new();
    let servo = servo_test.servo();
    let loaded = load_pages(&servo_test, 3);
    let webview = &loaded.webview;

    assert_eq!(loaded.entries.borrow().len(), 3);
    assert!(webview.can_go_back());

    // A moderate pressure keeps a single live document on each side of the shown one. The entries
    // stay, so going back still works and lands on Page 2.
    servo.notify_memory_pressure(MemoryPressureLevel::Moderate);
    webview.go_back(1);
    wait_for_title(&servo_test, webview, "Page2");
    assert_eq!(loaded.entries.borrow().len(), 3);

    // A critical pressure keeps none of them, and again only the documents go: the document being
    // shown is never touched, and forward and back still navigate by reloading.
    servo.notify_memory_pressure(MemoryPressureLevel::Critical);
    assert_eq!(webview.page_title().as_deref(), Some("Page2"));
    assert!(webview.can_go_forward());
    webview.go_forward(1);
    wait_for_title(&servo_test, webview, "Page3");
    assert_eq!(loaded.entries.borrow().len(), 3);

    webview.go_back(1);
    wait_for_title(&servo_test, webview, "Page2");
    assert_eq!(webview.page_title().as_deref(), Some("Page2"));
}

/// Memory pressure is a process-wide event, but a document belongs to one `WebView` alone: one
/// `WebView` discarding its history must not close the document another one is showing.
#[test]
fn test_notify_memory_pressure_leaves_other_webviews_alone() {
    let servo_test = ServoTest::new();
    let servo = servo_test.servo();
    let first = load_pages(&servo_test, 3);
    let second = load_pages(&servo_test, 3);

    servo.notify_memory_pressure(MemoryPressureLevel::Moderate);
    servo.notify_memory_pressure(MemoryPressureLevel::Critical);

    // A traversal is queued behind the pressure messages, so once it has completed the pressure has
    // been applied to both WebViews.
    first.webview.go_back(1);
    wait_for_title(&servo_test, &first.webview, "Page2");
    assert_eq!(first.entries.borrow().len(), 3);

    // The other WebView was not touched by it: it is still showing the document it was showing,
    // with all of its entries, and it navigates like before.
    assert_eq!(second.webview.page_title().as_deref(), Some("Page3"));
    assert_eq!(second.entries.borrow().len(), 3);
    second.webview.go_back(1);
    wait_for_title(&servo_test, &second.webview, "Page2");
    assert_eq!(second.entries.borrow().len(), 3);
}