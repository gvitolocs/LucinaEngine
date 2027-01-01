/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use servo_base::generic_channel::GenericCallback;

use crate::WebView;

pub struct StringRequest {
    pub(crate) result_sender: GenericCallback<Result<String, String>>,
    response_sent: bool,
}

impl StringRequest {
    pub fn success(mut self, string: String) {
        let _ = self.result_sender.send(Ok(string));
        self.response_sent = true;
    }

    pub fn failure(mut self, message: String) {
        let _ = self.result_sender.send(Err(message));
        self.response_sent = true;
    }
}

impl From<GenericCallback<Result<String, String>>> for StringRequest {
    fn from(result_sender: GenericCallback<Result<String, String>>) -> Self {
        Self {
            result_sender,
            response_sent: false,
        }
    }
}

impl Drop for StringRequest {
    fn drop(&mut self) {
        if !self.response_sent {
            let _ = self
                .result_sender
                .send(Err("No response sent to request.".into()));
        }
    }
}

/// A delegate that is responsible for accessing the system clipboard. On Mac, Windows, and
/// Linux if the `clipboard` feature is enabled, a default delegate is automatically used
/// that implements clipboard support. An embedding application can override this delegate
/// by using this trait.
pub trait ClipboardDelegate {
    /// A request to clear all contents of the system clipboard.
    fn clear(&self, _webview: WebView) {}

    /// A request to get the text contents of the system clipboard. Once the contents are
    /// retrieved the embedder should call [`StringRequest::success`] with the text or
    /// [`StringRequest::failure`] with a failure message.
    fn get_text(&self, _webview: WebView, _request: StringRequest) {}

    /// A request to set the text contents of the system clipboard to `new_contents`.
    fn set_text(&self, _webview: WebView, _new_contents: String) {}
}

pub(crate) struct DefaultClipboardDelegate;

impl ClipboardDelegate for DefaultClipboardDelegate {
    fn clear(&self, _webview: WebView) {
        clipboard::clear();
    }

    fn get_text(&self, _webview: WebView, request: StringRequest) {
        clipboard::get_text(request);
    }

    fn set_text(&self, _webview: WebView, new_contents: String) {
        clipboard::set_text(new_contents);
    }
}

mod fallback_clipboard {
    use std::sync::{LockResult, Mutex, OnceLock};

    use crate::clipboard_delegate::StringRequest;

    /// If the clipboard cannot be accessed, we fall back to a simple `String` to store
    /// text for the clipboard. This obviously does not work across processes.
    static SHARED_FALLBACK_CLIPBOARD: OnceLock<Mutex<String>> = OnceLock::new();

    fn with_shared_clipboard(callback: impl FnOnce(&mut String)) {
        let clipboard_mutex =
            SHARED_FALLBACK_CLIPBOARD.get_or_init(|| Mutex::new(Default::default()));
        if let LockResult::Ok(mut string) = clipboard_mutex.lock() {
            callback(&mut string)
        }
    }

    pub(super) fn clear() {
        with_shared_clipboard(|clipboard_string| {
            clipboard_string.clear();
        });
    }

    /// Read the in-process clipboard. Only the `clipboard` implementations that have no system
    /// clipboard behind them use this: the `arboard` one reports a failure instead, so that an
    /// unavailable system clipboard is never mistaken for an empty one.
    #[allow(dead_code)]
    pub(super) fn get_text(request: StringRequest) {
        with_shared_clipboard(move |clipboard_string| request.success(clipboard_string.clone()));
    }

    pub(super) fn set_text(new_contents: String) {
        with_shared_clipboard(move |clipboard_string| {
            *clipboard_string = new_contents;
        });
    }
}

#[cfg(all(
    feature = "clipboard",
    not(any(target_os = "android", target_env = "ohos"))
))]
mod clipboard {
    use std::sync::LazyLock;

    use arboard::Clipboard;
    use parking_lot::Mutex;

    use super::StringRequest;
    use crate::clipboard_delegate::fallback_clipboard;

    /// A shared clipboard for use by the
    /// [`DefaultClipboardDelegate`](super::DefaultClipboardDelegate). This is protected by a mutex
    /// so that it can only be used by one thread at a time. The `arboard` documentation suggests
    /// that more than one thread shouldn't try to access the Windows clipboard at a time. See
    /// <https://docs.rs/arboard/latest/arboard/struct.Clipboard.html>.
    ///
    /// A handle that fails to open is not stored, so the next use opens the system clipboard
    /// again. Caching the failure would pin the process to [`fallback_clipboard`] - an
    /// in-process string that cannot see anything another application copied - forever.
    struct SharedClipboard<Client> {
        client: Mutex<Option<Client>>,
    }

    impl<Client> SharedClipboard<Client> {
        fn new() -> Self {
            Self {
                client: Mutex::new(None),
            }
        }

        /// Run `callback` on an open system clipboard, opening it first if there is no handle.
        /// Every `arboard` error is logged, whether it comes from opening or from the operation.
        fn with<ResultType>(
            &self,
            operation: &str,
            open: impl FnOnce() -> Result<Client, arboard::Error>,
            callback: impl FnOnce(&mut Client) -> Result<ResultType, arboard::Error>,
        ) -> Result<ResultType, arboard::Error> {
            let mut client = self.client.lock();
            if client.is_none() {
                match open() {
                    Ok(new_client) => *client = Some(new_client),
                    Err(error) => {
                        log::warn!(
                            "Could not open the system clipboard ({error}); will try again on next use"
                        );
                        return Err(error);
                    },
                }
            }
            callback(client.as_mut().expect("Clipboard just opened above")).inspect_err(|error| {
                log::warn!("System clipboard {operation} failed ({error})");
            })
        }
    }

    static SHARED_CLIPBOARD: LazyLock<SharedClipboard<Clipboard>> =
        LazyLock::new(SharedClipboard::new);

    /// Answer a string request from the result of a system clipboard access. Only a genuinely
    /// empty system clipboard is reported as success with no text; an unavailable one is a
    /// failure, so that the script thread and the log can tell the two apart.
    fn respond(result: Result<String, arboard::Error>, request: StringRequest) {
        match result {
            Ok(text) => request.success(text),
            Err(error) => request.failure(format!("System clipboard unavailable ({error})")),
        }
    }

    pub(super) fn clear() {
        if SHARED_CLIPBOARD
            .with("clear", Clipboard::new, |clipboard| clipboard.clear())
            .is_err()
        {
            fallback_clipboard::clear();
        }
    }

    pub(super) fn get_text(request: StringRequest) {
        respond(
            SHARED_CLIPBOARD.with("get_text", Clipboard::new, |clipboard| clipboard.get_text()),
            request,
        );
    }

    pub(super) fn set_text(new_contents: String) {
        if SHARED_CLIPBOARD
            .with("set_text", Clipboard::new, |clipboard| {
                clipboard.set_text(&new_contents)
            })
            .is_err()
        {
            fallback_clipboard::set_text(new_contents);
        }
    }

    #[cfg(test)]
    mod tests {
        use std::cell::Cell;

        use servo_base::generic_channel::GenericCallback;

        use super::{SharedClipboard, respond};
        use crate::clipboard_delegate::StringRequest;

        struct Fake {
            text: String,
        }

        /// A failed `Clipboard::new()` must not be cached: the next use has to try again,
        /// otherwise one transient failure pins the process to the in-memory fallback
        /// clipboard forever.
        #[test]
        fn a_failed_open_is_retried_on_the_next_use() {
            let open_attempts = Cell::new(0_u32);
            let shared = SharedClipboard::<Fake>::new();

            let open = || {
                open_attempts.set(open_attempts.get() + 1);
                if open_attempts.get() == 1 {
                    Err(arboard::Error::ClipboardNotSupported)
                } else {
                    Ok(Fake {
                        text: "pasted".to_owned(),
                    })
                }
            };
            let read = |fake: &mut Fake| Ok(fake.text.clone());

            assert!(
                shared.with("get_text", &open, &read).is_err(),
                "the first read should fail while the clipboard cannot be opened"
            );
            assert_eq!(
                shared.with("get_text", &open, &read).as_deref().ok(),
                Some("pasted"),
                "the next use should open the clipboard again and succeed"
            );
            assert_eq!(open_attempts.get(), 2);

            // A handle that opened successfully is cached, so it is not reopened every time.
            assert_eq!(
                shared.with("get_text", &open, &read).as_deref().ok(),
                Some("pasted")
            );
            assert_eq!(open_attempts.get(), 2);
        }

        /// An unavailable system clipboard has to be reported as a failure. Reporting it as
        /// success with no text is indistinguishable from a genuinely empty clipboard, which
        /// makes the paste silently do nothing.
        #[test]
        fn an_unavailable_system_clipboard_reports_failure() {
            let (callback, receiver) = GenericCallback::new_blocking()
                .expect("Could not create the clipboard text callback");
            respond(
                Err(arboard::Error::ClipboardNotSupported),
                StringRequest::from(callback),
            );

            let reply = receiver
                .recv()
                .expect("Could not receive the clipboard text reply");
            assert!(
                reply.is_err(),
                "an unavailable clipboard must not look like an empty one"
            );
        }

        /// Only a truly empty system clipboard may be reported as success with no text.
        #[test]
        fn an_empty_system_clipboard_reports_success() {
            let (callback, receiver) = GenericCallback::new_blocking()
                .expect("Could not create the clipboard text callback");
            respond(Ok(String::new()), StringRequest::from(callback));

            let reply = receiver
                .recv()
                .expect("Could not receive the clipboard text reply");
            assert_eq!(reply, Ok(String::new()));
        }
    }
}

#[cfg(all(feature = "clipboard", target_env = "ohos"))]
mod clipboard {
    use super::StringRequest;
    use crate::clipboard_delegate::fallback_clipboard;

    pub(super) fn clear() {
        if let Err(error) = ohos_pasteboard::clear() {
            log::warn!(
                "OHOS pasteboard clear failed ({error}); using in-memory fallback_clipboard"
            );
            fallback_clipboard::clear();
        }
    }

    pub(super) fn get_text(request: StringRequest) {
        match ohos_pasteboard::get_text() {
            Ok(text) => request.success(text),
            Err(ohos_pasteboard::Error::NoText) => request.success(String::new()),
            Err(error) => {
                log::warn!(
                    "OHOS pasteboard get_text failed ({error}); using in-memory fallback_clipboard"
                );
                fallback_clipboard::get_text(request);
            },
        }
    }

    pub(super) fn set_text(new_contents: String) {
        if let Err(error) = ohos_pasteboard::set_text(&new_contents) {
            log::warn!(
                "OHOS pasteboard set_text failed ({error}); using in-memory fallback_clipboard"
            );
            fallback_clipboard::set_text(new_contents);
        }
    }
}

#[cfg(any(
    not(feature = "clipboard"),
    all(feature = "clipboard", target_os = "android")
))]
mod clipboard {
    use super::StringRequest;
    use crate::clipboard_delegate::fallback_clipboard;

    pub(super) fn clear() {
        fallback_clipboard::clear();
    }

    pub(super) fn get_text(request: StringRequest) {
        fallback_clipboard::get_text(request);
    }

    pub(super) fn set_text(new_contents: String) {
        fallback_clipboard::set_text(new_contents);
    }
}
