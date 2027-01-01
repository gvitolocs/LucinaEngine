/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! An inline `<svg>` icon has to paint the drawing it contains. The engine rasterises it from a
//! serialised copy of itself which carries the computed style of the page, so a `display: none`
//! that the engine's own user-agent sheet puts on the children of an `<svg>` reaches the copy, and
//! `resvg` drops an element carrying one together with everything below it
//! (`usvg-0.49.0/src/parser/converter.rs:356-358`, `:637-639`). The icon keeps its box and paints
//! nothing.
//!
//! That same rule is also what hides those children from accessibility, because they generate no
//! box of their own: the `<svg>` is laid out as a replaced element
//! (`components/layout/replaced.rs:203`) and its subtree is never traversed. Losing the rule may
//! not lose the hiding, so the second test pins it.

mod common;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use accesskit::{Node as AccesskitNode, NodeId, Role};
use image::RgbaImage;
use servo::{LoadStatus, Preferences, WebView, WebViewBuilder};
use url::Url;

use crate::common::{
    ServoTest, WebViewDelegateImpl, show_webview_and_wait_for_rendering_to_be_ready,
};

/// A 20×20 square filled with the text colour, the shape an inline icon ships.
const ICON: &str = "<svg viewBox='0 0 20 20' width='100%' height='100%'>\
                    <path fill-rule='evenodd' d='M2 2h16v16H2z'/></svg>";

/// The same drawing as a file, for the `<img>` baseline: `<svg>` needs its namespace declaration
/// when parsed on its own, and there is no page to take a text colour from, so the fill is explicit.
const ICON_FILE_DATA_URL: &str = concat!(
    "data:image/svg+xml;base64,",
    "PHN2ZyB4bWxucz0naHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmcnIHZpZXdCb3g9JzAgMCAyMCAyMCcgd2lkdGg9",
    "JzIwJyBoZWlnaHQ9JzIwJz48cGF0aCBmaWxsPSdyZ2IoMjU1LDAsMCknIGQ9J00yIDJoMTZ2MTZIMnonLz48L3N2Zz4="
);

/// Both boxes are absolutely positioned, so the sampled pixels do not depend on flow order.
fn page() -> String {
    format!(
        "<!DOCTYPE html><style>html,body{{margin:0;height:100%}}\
         .icon{{position:absolute;width:20px;height:20px;color:rgb(255,0,0);fill:currentColor}}\
         </style>\
         <div class='icon' style='left:0;top:0'>{ICON}</div>\
         <img class='icon' style='left:200px;top:0' src='{ICON_FILE_DATA_URL}'>"
    )
}

fn build(servo_test: &ServoTest, delegate: Rc<WebViewDelegateImpl>) -> WebView {
    WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
        .delegate(delegate)
        .url(Url::parse(&format!("data:text/html,{}", page())).unwrap())
        .build()
}

/// `show_webview_and_wait_for_rendering_to_be_ready` leaves the page body green, so a red pixel
/// can only have come from an icon.
fn red_at(image: &RgbaImage, x: u32, y: u32) -> bool {
    let pixel = image.get_pixel(x, y).0;
    pixel[0] > 200 && pixel[1] < 60 && pixel[2] < 60
}

fn screenshot(servo_test: &ServoTest, webview: &WebView) -> RgbaImage {
    let captured = Rc::new(RefCell::new(None));
    let slot = captured.clone();
    webview.take_screenshot(None, move |result| {
        let image = result.expect("The WebView should be screenshot-able");
        *slot.borrow_mut() = Some(image);
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    servo_test.spin(|| captured.borrow().is_none() && Instant::now() < deadline);
    captured
        .borrow_mut()
        .take()
        .expect("A screenshot is delivered within 10 seconds")
}

/// Screenshot once per frame until `ready` holds, because an inline `<svg>` needs a round trip each
/// to serialise, load, rasterise and repaint, and the first frame of one paints nothing. The budget is
/// a deadline and not a number of frames: waiting on a frame that never arrives would fail the test
/// even when the icon does paint.
fn screenshot_until(
    servo_test: &ServoTest,
    webview: &WebView,
    delegate: &Rc<WebViewDelegateImpl>,
    mut ready: impl FnMut(&RgbaImage) -> bool,
) -> RgbaImage {
    const PAINT_BUDGET: Duration = Duration::from_secs(10);
    let deadline = Instant::now() + PAINT_BUDGET;
    let mut image = screenshot(servo_test, webview);
    while !ready(&image) && Instant::now() < deadline {
        let frame = Instant::now() + Duration::from_millis(200);
        delegate.new_frame_ready.set(false);
        servo_test.spin(|| !delegate.new_frame_ready.get() && Instant::now() < frame);
        image = screenshot(servo_test, webview);
    }
    image
}

#[test]
fn test_inline_svg_paints_like_the_same_svg_in_an_img() {
    let servo_test = ServoTest::new();
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = build(&servo_test, delegate.clone());
    show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);

    let image = screenshot_until(&servo_test, &webview, &delegate, |image| {
        red_at(image, 210, 10) && red_at(image, 10, 10)
    });

    assert!(
        red_at(&image, 210, 10),
        "an `<img>` of the very same file has to paint: it is the baseline that separates a broken \
         vector pipeline from a poisoned inline serialisation"
    );
    assert!(
        red_at(&image, 10, 10),
        "the inline `<svg>` has to paint the same square, and the green page body at (10, 10) \
         means the copy sent to resvg carried a display that hides the drawing"
    );
}

#[test]
fn test_children_of_an_inline_svg_stay_hidden_from_accessibility() {
    let servo_test = ServoTest::new_with_builder(|builder| {
        let mut preferences = Preferences::default();
        preferences.accessibility_enabled = true;
        builder.preferences(preferences)
    });
    let delegate = Rc::new(WebViewDelegateImpl::default());
    let webview = build(&servo_test, delegate.clone());
    webview.set_accessibility_active(true);
    servo_test.spin(|| webview.load_status() != LoadStatus::Complete);

    let mut nodes: HashMap<NodeId, AccesskitNode> = HashMap::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        for update in delegate.last_accesskit_tree_updates.borrow_mut().drain(..) {
            for (id, node) in update.nodes {
                nodes.insert(id, node);
            }
        }
        if nodes
            .values()
            .any(|node| node.role() == Role::GraphicsDocument)
            || Instant::now() >= deadline
        {
            break;
        }
        servo_test.spin(|| delegate.last_accesskit_tree_updates.borrow().is_empty());
    }

    let document = nodes
        .iter()
        .find(|(_, node)| node.role() == Role::GraphicsDocument)
        .expect("the inline `<svg>` is exposed as a graphics document");
    assert!(
        !document.1.is_hidden(),
        "the `<svg>` element itself has a box and paints, so it is not hidden"
    );

    let mut pending = Vec::from(document.1.children());
    while let Some(id) = pending.pop() {
        let Some(node) = nodes.get(&id) else {
            continue;
        };
        assert!(
            node.is_hidden(),
            "a child of an inline `<svg>` generates no box of its own; it has to stay hidden from \
             accessibility whatever its computed `display` is, or assistive technology announces a \
             shape that has no geometry"
        );
        pending.extend(node.children().iter().copied());
    }
}
