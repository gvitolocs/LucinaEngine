/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Pasting into a `contenteditable` element.
//!
//! CO-R079 found that `EditingContext::Document` - the context every node that is not an
//! `<input>`/`<textarea>` falls back to - had paste hardcoded off, so a `contenteditable`
//! composer silently did nothing on Cmd+V, on the context menu and on an `EditingAction`.
//! These tests are the red test 2 of that report: they pin the whole chain for an editing
//! host, and they pin that a node which is *not* in an editing host still refuses to paste.

mod common;

use std::cell::RefCell;
use std::rc::Rc;

use servo::{
    ClipboardAction, ClipboardDelegate, ContextMenu, ContextMenuAction,
    ContextMenuElementInformationFlags, ContextMenuItem, EmbedderControl, InputEvent, JSValue,
    MouseButton, StringRequest, WebView, WebViewBuilder,
};
use url::Url;
use webrender_api::units::DevicePoint;

use crate::common::{
    ServoTest, WebViewDelegateImpl, click_at_point, evaluate_javascript,
    show_webview_and_wait_for_rendering_to_be_ready,
};

#[derive(Default)]
struct PasteClipboardDelegate {
    data: RefCell<String>,
}

impl PasteClipboardDelegate {
    fn set_text(&self, text: &str) {
        *self.data.borrow_mut() = text.to_owned();
    }
}

impl ClipboardDelegate for PasteClipboardDelegate {
    fn clear(&self, _webview: WebView) {
        self.data.borrow_mut().clear();
    }

    fn get_text(&self, _webview: WebView, request: StringRequest) {
        request.success(self.data.borrow().clone());
    }

    fn set_text(&self, _webview: WebView, new_contents: String) {
        *self.data.borrow_mut() = new_contents;
    }
}

/// A page with one `contenteditable` element (or, for the control cases, one plain element)
/// filling the top left of the viewport, so that (25.0, 25.0) is inside it.
struct EditingPasteTest {
    servo_test: ServoTest,
    webview: WebView,
    delegate: Rc<WebViewDelegateImpl>,
    clipboard_delegate: Rc<PasteClipboardDelegate>,
}

impl EditingPasteTest {
    fn new(body: &str) -> Self {
        let servo_test = ServoTest::new();
        let delegate = Rc::new(WebViewDelegateImpl::default());
        let clipboard_delegate = Rc::new(PasteClipboardDelegate::default());
        let webview = WebViewBuilder::new(servo_test.servo(), servo_test.rendering_context.clone())
            .delegate(delegate.clone())
            .url(Url::parse(format!("data:text/html,{body}").as_str()).unwrap())
            .clipboard_delegate(clipboard_delegate.clone())
            .build();
        show_webview_and_wait_for_rendering_to_be_ready(&servo_test, &webview, &delegate);
        Self {
            servo_test,
            webview,
            delegate,
            clipboard_delegate,
        }
    }

    /// Put the caret into the element at `point`, as typing into it would require.
    fn click_into(&self, point: DevicePoint) {
        self.delegate.new_frame_ready.set(false);
        click_at_point(&self.webview, point, MouseButton::Primary);
        self.servo_test.spin(|| !self.delegate.new_frame_ready.get());
    }

    fn right_click(&self, point: DevicePoint) {
        click_at_point(&self.webview, point, MouseButton::Secondary);
    }

    fn open_context_menu(&self, point: DevicePoint) -> ContextMenu {
        assert!(self.delegate.controls_shown.borrow().is_empty());

        self.right_click(point);

        let captured_delegate = self.delegate.clone();
        self.servo_test.spin(move || {
            let controls = captured_delegate.controls_shown.borrow();
            !controls
                .iter()
                .any(|control| matches!(control, EmbedderControl::ContextMenu(_)))
        });
        assert!(self.delegate.number_of_controls_shown.get() > 0);

        let mut controls = self.delegate.controls_shown.borrow_mut();
        let Some(index) = controls
            .iter()
            .position(|control| matches!(control, EmbedderControl::ContextMenu(_)))
        else {
            unreachable!("Expected to find context menu in controls");
        };
        let EmbedderControl::ContextMenu(context_menu) = controls.remove(index) else {
            unreachable!("Expected embedder control to be a ContextMenu");
        };
        self.delegate.reset();
        context_menu
    }

    fn paste_text(&self) -> Result<JSValue, servo::JavaScriptEvaluationError> {
        evaluate_javascript(
            &self.servo_test,
            self.webview.clone(),
            "document.getElementById('target').textContent",
        )
    }
}

const CONTENTEDITABLE_BODY: &str = "<!DOCTYPE html>\
    <div id=\"target\" contenteditable style=\"width: 200px; height: 100px;\"><br></div>";

const PLAIN_BODY: &str = "<!DOCTYPE html>\
    <div id=\"target\" style=\"width: 200px; height: 100px;\">unchanged</div>";

fn assert_paste_enabled(context_menu: &ContextMenu, enabled: bool) {
    let found = context_menu
        .items()
        .iter()
        .filter_map(|item| match item {
            ContextMenuItem::Item {
                action: ContextMenuAction::Paste,
                enabled,
                ..
            } => Some(*enabled),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(found, vec![enabled], "the Paste item should be present once");
}

/// The context menu offers Paste over a `contenteditable` element, and the paste lands the
/// clipboard text at the caret.
#[test]
fn test_context_menu_paste_into_contenteditable() {
    let test = EditingPasteTest::new(CONTENTEDITABLE_BODY);
    test.click_into(DevicePoint::new(25.0, 25.0));
    test.clipboard_delegate.set_text("pasted");

    let context_menu = test.open_context_menu(DevicePoint::new(25.0, 25.0));
    assert_paste_enabled(&context_menu, true);
    assert_eq!(
        context_menu.element_info().flags,
        ContextMenuElementInformationFlags::EditableText,
        "a `contenteditable` target is editable text"
    );
    context_menu.select(ContextMenuAction::Paste);

    assert_eq!(test.paste_text(), Ok(JSValue::String("pasted".into())));
}

/// The platform-independent route an embedder (and the macOS Edit menu) uses: an
/// `EditingAction::Clipboard(Paste)` for the focused editing context.
#[test]
fn test_editing_action_paste_into_contenteditable() {
    let test = EditingPasteTest::new(CONTENTEDITABLE_BODY);
    test.click_into(DevicePoint::new(25.0, 25.0));
    test.clipboard_delegate.set_text("pasted");

    test.webview
        .notify_input_event(InputEvent::EditingAction(ClipboardAction::Paste));

    assert_eq!(test.paste_text(), Ok(JSValue::String("pasted".into())));
}

/// A node that is not in an editing host must still refuse to paste, so that the menu item
/// stays greyed out on ordinary page content.
#[test]
fn test_paste_is_still_disabled_outside_an_editing_host() {
    let test = EditingPasteTest::new(PLAIN_BODY);
    test.click_into(DevicePoint::new(25.0, 25.0));
    test.clipboard_delegate.set_text("pasted");

    let context_menu = test.open_context_menu(DevicePoint::new(25.0, 25.0));
    assert_paste_enabled(&context_menu, false);
    assert_eq!(
        context_menu.element_info().flags,
        ContextMenuElementInformationFlags::empty(),
        "plain page content is not editable text"
    );

    test.webview
        .notify_input_event(InputEvent::EditingAction(ClipboardAction::Paste));
    assert_eq!(test.paste_text(), Ok(JSValue::String("unchanged".into())));
}
