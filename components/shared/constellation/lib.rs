/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The interface to the `Constellation`, which prevents other crates from depending directly on
//! the `constellation` crate itself. In addition to all messages to the `Constellation`, this
//! crate is responsible for defining types that cross the process boundary from the
//! embedding/rendering layer all the way to script, thus it should have very minimal dependencies
//! on other parts of Servo.

mod from_script_message;
mod structured_data;

use std::collections::VecDeque;
use std::fmt;

use accesskit::ActionRequest;
use embedder_traits::user_contents::{
    UserContentManagerId, UserScript, UserScriptId, UserStyleSheet, UserStyleSheetId,
};
use embedder_traits::{
    EmbedderControlId, EmbedderControlResponse, FindScrollId, InputEventAndId,
    JavaScriptEvaluationId, MediaSessionActionType, NewWebViewDetails, PageTextId,
    PaintHitTestResult, TextRunRange, Theme, TraversalId, UrlRequest, ViewportDetails,
    WebDriverCommandMsg,
};
pub use from_script_message::*;
use malloc_size_of_derive::MallocSizeOf;
use paint_api::PinchZoomInfos;
use paint_api::display_list::PaintTimingInfo;
use profile_traits::mem::MemoryReportResult;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use servo_base::cross_process_instant::CrossProcessInstant;
use servo_base::generic_channel::GenericCallback;
use servo_base::id::{
    ContainerTimingID, LCPCandidateID, MessagePortId, PipelineId, ScriptEventLoopId, WebViewId,
};
use servo_canvas_traits::webgl::GenericSender;
use servo_config::prefs::PrefValue;
use servo_url::{ImmutableOrigin, ServoUrl};
pub use structured_data::*;
use strum::IntoStaticStr;
use webrender_api::units::LayoutVector2D;
use webrender_api::{ExternalScrollId, ImageKey};

/// Messages to the Constellation from the embedding layer, whether from `ServoRenderer` or
/// from `libservo` itself.
#[derive(IntoStaticStr)]
pub enum EmbedderToConstellationMessage {
    /// Exit the constellation.
    Exit,
    /// Whether to allow script to navigate.
    AllowNavigationResponse(PipelineId, bool),
    /// Request to load a page, with optionally additional data in [`URLRequest`].
    LoadUrl(WebViewId, UrlRequest),
    /// Request to traverse the joint session history of the provided browsing context.
    TraverseHistory(SessionHistoryTraversalRequest),
    /// Inform the Constellation that a `WebView`'s [`ViewportDetails`] have changed.
    ChangeViewportDetails(WebViewId, ViewportDetails, WindowSizeType),
    /// Inform the constellation of a theme change.
    ThemeChange(WebViewId, Theme),
    /// Requests that the constellation instruct script/layout to try to layout again and tick
    /// animations.
    TickAnimation(Vec<WebViewId>),
    /// Notify the `ScriptThread` that the Servo renderer is no longer waiting on
    /// asynchronous image uploads for the given `Pipeline`. These are mainly used
    /// by canvas to perform uploads while the display list is being built.
    NoLongerWaitingOnAsynchronousImageUpdates(Vec<PipelineId>),
    /// Dispatch a webdriver command
    WebDriverCommand(WebDriverCommandMsg),
    /// Reload a top-level browsing context.
    Reload(WebViewId),
    /// A log entry, with the top-level browsing context id and thread name
    LogEntry(Option<ScriptEventLoopId>, Option<String>, LogEntry),
    /// Create a new top level browsing context.
    NewWebView(ServoUrl, NewWebViewDetails),
    /// Close a top level browsing context.
    CloseWebView(WebViewId),
    /// Set whether a WebView has system focus. This corresponds to the [HTML
    /// specification's] concept of "system focus" and is distinct from the browsing
    /// context or element that has focus within the WebView.
    SetWebViewHasSystemFocus(WebViewId, bool),
    /// Forward an input event to an appropriate ScriptTask.
    ForwardInputEvent(WebViewId, InputEventAndId, Option<PaintHitTestResult>),
    /// Request that the given pipeline refresh the cursor by doing a hit test at the most
    /// recently hovered cursor position and resetting the cursor. This happens after a
    /// display list update is rendered.
    RefreshCursor(PipelineId),
    /// Request to exit from fullscreen mode
    ExitFullScreen(WebViewId),
    /// Media session action.
    MediaSessionAction(MediaSessionActionType),
    /// Notify the Constellation that a WebView has been hidden. Hidden `WebView`s are throttled,
    /// which means they use less resources, by stopping animations and running timers at a
    /// heavily limited rate.
    SetWebViewHidden(WebViewId, bool),
    /// The Servo renderer scrolled and is updating the scroll states of the nodes in the
    /// given pipeline via the constellation.
    SetScrollStates(PipelineId, ScrollStateUpdate),
    /// Notify the constellation that a particular paint metric event has happened for the given pipeline.
    PaintMetric(PipelineId, PaintMetricEvent),
    /// Evaluate a JavaScript string in the context of a `WebView`. When execution is complete or an
    /// error is encountered, a correpsonding message will be sent to the embedding layer.
    EvaluateJavaScript(WebViewId, JavaScriptEvaluationId, String),
    /// Ask for the text of the document shown in a `WebView`, as blocks, at most the given
    /// number of bytes of text (LucinaNet find bar). The answer is a `FinishPageText` to the
    /// embedder; the page text is never logged.
    RequestPageText(WebViewId, PageTextId, usize),
    /// Scroll the document shown in a `WebView` so that a find match is visible (LucinaNet find
    /// bar): the match is a byte range of one run of the page text the given `PageTextId`
    /// answered. The answer is a `FinishFindScroll` to the embedder. Ids and offsets only; no
    /// text is carried or logged.
    ScrollToFindMatch(WebViewId, FindScrollId, PageTextId, TextRunRange),
    /// Create a memory report and return it via the [`GenericCallback`]
    CreateMemoryReport(GenericCallback<MemoryReportResult>),
    /// Sends the generated image key to the image cache associated with this pipeline.
    SendImageKeysForPipeline(PipelineId, Vec<ImageKey>),
    /// A set of preferences were updated with the given new values.
    PreferencesUpdated(Vec<(&'static str, PrefValue)>),
    /// Request preparation for a screenshot of the given WebView. The Constellation will
    /// send a message to the Embedder when the screenshot is ready to be taken.
    RequestScreenshotReadiness(WebViewId),
    /// A response to a request to show an embedder user interface control.
    EmbedderControlResponse(EmbedderControlId, EmbedderControlResponse),
    /// An action to perform on the given `UserContentManagerId`.
    UserContentManagerAction(UserContentManagerId, UserContentManagerAction),
    /// Update pinch zoom details stored in the top level window
    UpdatePinchZoomInfos(PipelineId, PinchZoomInfos),
    /// Activate or deactivate accessibility features for the given `WebView`.
    SetAccessibilityActive(WebViewId, bool),
    /// Forward an incoming [`accesskit::ActionRequest`] to the correct pipeline.
    ForwardAccessibilityAction(ActionRequest),
    /// Clears the session history for the `WebView` with the given `WebViewId`, leaving
    /// the `WebView` with only the current URL in its session history.
    ClearSessionHistory(WebViewId),
    /// Inform the `Constellation` that the embedder has changed the network
    /// online state.
    SetNetworkOnlineState(bool),
    /// Inform the `Constellation` that the browser entered or left remote control, which is
    /// the state `navigator.webdriver` reports.
    SetWebDriverActive(bool),
    /// Stores the http cache to disk and sends a message back when it is done.
    StoreCacheToDisk(GenericSender<()>),
    /// The embedder is short on memory and wants it back now, instead of at the next navigation
    /// or by killing the process. The Constellation reclaims across every live `WebView` and
    /// `ScriptThread`, according to how severe the pressure is.
    NotifyMemoryPressure(MemoryPressureLevel),
}

/// How short on memory the embedder says the process is, mirroring Chromium's
/// `base::MemoryPressureListener::MemoryPressureLevel`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum MemoryPressureLevel {
    /// Reclaim what is expensive to hold on to, but keep enough history that navigating back or
    /// forward stays cheap.
    Moderate,
    /// Reclaim everything the engine can afford to lose: the user may lose their place in a page,
    /// but the process survives.
    Critical,
}

impl MemoryPressureLevel {
    /// The greatest number of entries to keep *live* on each side of the current entry of a
    /// `WebView`'s session history under this pressure. The entries further out stay in the
    /// history, but their documents are discarded and reload when they are traversed to.
    pub fn session_history_entries_per_side(self) -> usize {
        match self {
            MemoryPressureLevel::Moderate => 1,
            MemoryPressureLevel::Critical => 0,
        }
    }
}

pub enum UserContentManagerAction {
    AddUserScript(UserScript),
    DestroyUserContentManager,
    RemoveUserScript(UserScriptId),
    AddUserStyleSheet(UserStyleSheet),
    RemoveUserStyleSheet(UserStyleSheetId),
}

/// A description of a paint metric that is sent from the Servo renderer to the
/// constellation and then forwarded to the script thread.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum PaintMetricEvent {
    FirstPaint(PaintTimingInfo, bool /* first_reflow */),
    FirstContentfulPaint(PaintTimingInfo, bool /* first_reflow */),
    LargestContentfulPaint(PaintTimingInfo, LCPCandidateID),
    /// The Container Timing updates presented in a single composited frame. Script holds
    /// the records these IDs refer to; all paint contributes is the frame's paint time.
    /// <https://wicg.github.io/container-timing/>
    ContainerTiming(CrossProcessInstant, Vec<ContainerTimingID>),
}

impl fmt::Debug for EmbedderToConstellationMessage {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        let variant_string: &'static str = self.into();
        write!(formatter, "ConstellationMsg::{variant_string}")
    }
}

/// A log entry reported to the constellation
/// We don't report all log entries, just serious ones.
/// We need a separate type for this because `LogLevel` isn't serializable.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum LogEntry {
    /// Panic, with a reason and backtrace
    Panic(String, String),
    /// Error, with a reason
    Error(String),
    /// warning, with a reason
    Warn(String),
}

/// The type of window size change.
#[derive(Clone, Copy, Debug, Deserialize, Eq, MallocSizeOf, PartialEq, Serialize)]
pub enum WindowSizeType {
    /// Initial load.
    Initial,
    /// Window resize.
    Resize,
}

/// The direction of a history traversal
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub enum TraversalDirection {
    /// Travel forward the given number of documents.
    Forward(usize),
    /// Travel backward the given number of documents.
    Back(usize),
}

/// The source of a [`HistoryTraversalRequest`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum HistoryTraversalSource {
    /// The traversal was triggered from the embedder, which means it is expecting
    /// a notification when the request has completed.
    Embedder,
    /// The traversal was triggered from the script event loop.
    Script,
}

/// A history traversal request.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SessionHistoryTraversalRequest {
    /// An identifier that uniquely identifies this [`HistoryTraversalRequest`].
    pub id: TraversalId,
    /// The `WebView` that should be traversed.
    pub webview_id: WebViewId,
    /// The direction and number of steps that should be traversed.
    pub direction: TraversalDirection,
    /// The [`HistoryTraversalSource`] of this [`HistoryTraversalRequest`].
    pub source: HistoryTraversalSource,
}

impl SessionHistoryTraversalRequest {
    /// Create a new [`HistoryTraversalRequest`] either due to an embedder API call
    /// or a script-initiated history traversal.
    pub fn new(
        webview_id: WebViewId,
        direction: TraversalDirection,
        source: HistoryTraversalSource,
    ) -> Self {
        Self {
            id: TraversalId::new(),
            webview_id,
            direction,
            source,
        }
    }
}

/// A task on the <https://html.spec.whatwg.org/multipage/#port-message-queue>
#[derive(Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct PortMessageTask {
    /// The origin of this task.
    pub origin: ImmutableOrigin,
    /// A data-holder for serialized data and transferred objects.
    pub data: StructuredSerializedData,
}

/// The information needed by a global to process the transfer of a port.
#[derive(Debug, Deserialize, MallocSizeOf, Serialize)]
pub struct PortTransferInfo {
    /// <https://html.spec.whatwg.org/multipage/#port-message-queue>
    pub port_message_queue: VecDeque<PortMessageTask>,
    /// A boolean indicating whether the port has been disentangled while in transfer,
    /// if so, the disentanglement should be completed along with the transfer.
    /// <https://html.spec.whatwg.org/multipage/#disentangle>
    pub disentangled: bool,
}

/// Messages for communication between the constellation and a global managing ports.
#[derive(Debug, Deserialize, Serialize)]
#[expect(clippy::large_enum_variant)]
pub enum MessagePortMsg {
    /// Complete the transfer for a batch of ports.
    CompleteTransfer(FxHashMap<MessagePortId, PortTransferInfo>),
    /// Complete the transfer of a single port,
    /// whose transfer was pending because it had been requested
    /// while a previous failed transfer was being rolled-back.
    CompletePendingTransfer(MessagePortId, PortTransferInfo),
    /// <https://html.spec.whatwg.org/multipage/#disentangle>
    CompleteDisentanglement(MessagePortId),
    /// Handle a new port-message-task.
    NewTask(MessagePortId, PortMessageTask),
}

/// A data structure which contains information for the pipeline after a scroll happens in the
/// embedder-side `WebView`.
#[derive(Debug, Deserialize, Serialize)]
pub struct ScrollStateUpdate {
    /// The [`ExternalScrollId`] of the node that that was scrolled.
    pub scrolled_node: ExternalScrollId,
    /// A map containing the scroll offsets of the entire scroll tree. This is necessary,
    /// because scroll events can cause other nodes to scroll due to sticky positioning.
    pub offsets: FxHashMap<ExternalScrollId, LayoutVector2D>,
}
