/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use embedder_traits::{FindScrollAck, FindScrollId, PageTextId, TextRunRange};
use servo_base::id::WebViewId;
use servo_constellation::pending_requests::PendingCallbacks;
use servo_constellation_traits::EmbedderToConstellationMessage;

use crate::proxies::ConstellationProxy;

/// Tracks the scroll-to-find-match requests that are out in the engine and calls each callback
/// once, with the answer. The map is `PendingCallbacks`, which the constellation crate unit tests.
pub(crate) struct FindScrollRequests {
    constellation_proxy: ConstellationProxy,
    pending: PendingCallbacks<FindScrollId, FindScrollAck>,
}

impl FindScrollRequests {
    pub(crate) fn new(constellation_proxy: ConstellationProxy) -> Self {
        Self {
            constellation_proxy,
            pending: PendingCallbacks::new(FindScrollId),
        }
    }

    pub(crate) fn request(
        &mut self,
        webview_id: WebViewId,
        page_text: PageTextId,
        run: TextRunRange,
        callback: Box<dyn FnOnce(FindScrollAck)>,
    ) {
        let id = self.pending.register(callback);
        self.constellation_proxy
            .send(EmbedderToConstellationMessage::ScrollToFindMatch(
                webview_id, id, page_text, run,
            ));
    }

    /// The callback for `id`, removed from the map so that it can be called after the borrow of
    /// this struct is released. `None` for an id that was already answered.
    pub(crate) fn take_callback(
        &mut self,
        id: FindScrollId,
    ) -> Option<Box<dyn FnOnce(FindScrollAck)>> {
        self.pending.take(id)
    }
}
