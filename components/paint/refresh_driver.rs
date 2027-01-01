/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, LazyCell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{RecvTimeoutError, Sender};
use embedder_traits::{EventLoopWaker, RefreshDriver};
use log::warn;
use servo_constellation_traits::EmbedderToConstellationMessage;
use timers::{BoxedTimerCallback, TimerEventRequest, TimerScheduler};

use servo_base::id::WebViewId;

use crate::painter::Painter;
use crate::webview_renderer::WebViewRenderer;

/// LucinaEngine's refresh driver: the one place a frame starts, as Chromium's `cc::Scheduler` on a
/// `viz::BeginFrameSource` and Firefox's `nsRefreshDriver` on its `VsyncSource` are.
///
/// Observers (animation and rAF ticks, script's rendering-update requests, a fling) are what keep
/// frames coming: while there is at least one, the next frame start is requested from the
/// [`RefreshDriver`] - the embedder's vsync source, or the monitor-rate timer below when it has none
/// - and every frame start ticks every observer **whether or not the last frame painted anything**.
/// A requestAnimationFrame callback that changed nothing visible still gets the next vsync, the way
/// Chromium keeps sending `BeginMainFrame` while `needs_begin_main_frame` is set with no damage
/// (`cc/scheduler/scheduler_state_machine.cc`), and Firefox ticks its refresh observers on every
/// vsync while any are registered (`layout/base/nsRefreshDriver.cpp`). When the last observer goes,
/// no more frames are requested and the vsync source can stop.
///
/// Paints are folded into frames: while observers are registered, one paint may happen per frame
/// start (the first one asked for after it); a later one waits for the next frame start.
pub(crate) struct BaseRefreshDriver {
    /// A frame start was asked of the [`RefreshDriver`] and has not come yet.
    frame_requested: Arc<AtomicBool>,
    /// A frame start came and its observers have not been ticked yet ([`Self::begin_frame`]).
    frame_started: Arc<AtomicBool>,
    /// Whether this frame may still paint: given at each frame start, taken by a paint.
    may_paint_this_frame: Cell<bool>,
    /// An [`EventLoopWaker`] which alerts the main UI event loop when a frame start occurs.
    event_loop_waker: Box<dyn EventLoopWaker>,
    /// A list of internal observers that watch for frame starts.
    observers: RefCell<Vec<Rc<dyn RefreshDriverObserver>>>,
    /// The implementation of the [`RefreshDriver`]: the embedder's (vsync) one, or the timer.
    refresh_driver: Rc<dyn RefreshDriver>,
}

impl BaseRefreshDriver {
    pub(crate) fn new(
        event_loop_waker: Box<dyn EventLoopWaker>,
        refresh_driver: Option<Rc<dyn RefreshDriver>>,
        timer_refresh_driver: &LazyCell<Rc<TimerRefreshDriver>>,
    ) -> Self {
        let refresh_driver = refresh_driver.unwrap_or_else(|| (**timer_refresh_driver).clone());
        Self {
            frame_requested: Arc::new(AtomicBool::new(false)),
            frame_started: Arc::new(AtomicBool::new(false)),
            may_paint_this_frame: Cell::new(true),
            event_loop_waker,
            observers: Default::default(),
            refresh_driver,
        }
    }

    pub(crate) fn should_tick_animations(&self) -> bool {
        self.refresh_driver.should_tick_animations()
    }

    /// Adds `observer` (once) and makes sure a frame start is coming for it.
    pub(crate) fn add_observer(&self, observer: Rc<dyn RefreshDriverObserver>) {
        {
            let mut observers = self.observers.borrow_mut();
            let new = Rc::as_ptr(&observer) as *const ();
            if !observers
                .iter()
                .any(|existing| Rc::as_ptr(existing) as *const () == new)
            {
                observers.push(observer);
            }
        }
        self.observe_next_frame();
    }

    /// Runs a frame start that has come: ticks every observer, keeps those that want the next frame,
    /// and asks for the next frame start while any remain. Called every turn of the engine loop; does
    /// nothing until the [`RefreshDriver`] has signalled. Returns whether a frame started.
    pub(crate) fn begin_frame(&self, painter: &mut Painter) -> bool {
        if !self.frame_started.swap(false, Ordering::AcqRel) {
            return false;
        }
        // Taken out so that an observer may add another while it is being ticked.
        let observers = std::mem::take(&mut *self.observers.borrow_mut());
        let mut kept: Vec<Rc<dyn RefreshDriverObserver>> = observers
            .into_iter()
            .filter(|observer| observer.frame_started(painter))
            .collect();
        {
            let mut observers = self.observers.borrow_mut();
            kept.append(&mut observers);
            *observers = kept;
        }
        self.may_paint_this_frame.set(true);
        if !self.observers.borrow().is_empty() {
            self.observe_next_frame();
        }
        true
    }

    fn observe_next_frame(&self) {
        if self.frame_requested.swap(true, Ordering::AcqRel) {
            return;
        }
        let frame_requested = self.frame_requested.clone();
        let frame_started = self.frame_started.clone();
        let event_loop_waker = self.event_loop_waker.clone_box();
        self.refresh_driver.observe_next_frame(Box::new(move || {
            frame_requested.store(false, Ordering::Release);
            frame_started.store(true, Ordering::Release);
            event_loop_waker.wake();
        }));
    }

    /// Whether a paint must wait for the next frame start: frames are running (there are observers)
    /// and this frame has painted already.
    pub(crate) fn wait_to_paint(&self) -> bool {
        !self.observers.borrow().is_empty() && !self.may_paint_this_frame.get()
    }

    /// A paint happened: the next one waits for the next frame start while frames are running.
    pub(crate) fn did_paint(&self) {
        self.may_paint_this_frame.set(false);
    }
}

/// A [`RefreshDriverObserver`] is an internal subscriber to frame start signals from the
/// [`RefreshDriver`]. Examples of these kind of observers would be one that triggers new
/// animation frames right after vsync signals or one that handles touch interactions once
/// per frame.
pub(crate) trait RefreshDriverObserver {
    /// Informs the observer that a new frame has started. The observer should return
    /// `true` to keep observing or `false` if wants to stop observing and should be
    /// removed by the [`BaseRefreshDriver`].
    fn frame_started(&self, painter: &mut Painter) -> bool;
}

/// The [`AnimationRefreshDriverObserver`] is the default implementation of a
/// [`RefreshDriver`] on systems without vsync hardware integration. It has a very basic
/// way of triggering frames using a timer. It prevents new animation frames until the
/// timer has fired.
pub(crate) struct AnimationRefreshDriverObserver {
    /// The channel on which messages can be sent to the Constellation.
    pub(crate) constellation_sender: Sender<EmbedderToConstellationMessage>,

    /// Whether or not we are currently animating via a timer.
    pub(crate) animating: Cell<bool>,
}

impl AnimationRefreshDriverObserver {
    pub(crate) fn new(constellation_sender: Sender<EmbedderToConstellationMessage>) -> Self {
        Self {
            constellation_sender,
            animating: Default::default(),
        }
    }

    pub(crate) fn notify_animation_state_changed(
        &self,
        webview_renderer: &WebViewRenderer,
    ) -> bool {
        if !webview_renderer.animating() {
            // If no other WebView is animating we will officially stop animating once the
            // next frame has been painted.
            return false;
        }

        // LucinaNet: while animating, ticks come only from the refresh driver. Ticking on every report as
        // well ran script and WebRender at their own pace, faster than a software renderer can draw, and
        // `Renderer::update` then has to draw each queued frame.
        if self.animating.get() {
            return false;
        }

        if let Err(error) =
            self.constellation_sender
                .send(EmbedderToConstellationMessage::TickAnimation(vec![
                    webview_renderer.id,
                ]))
        {
            warn!("Sending tick to constellation failed ({error:?}).");
        }

        self.animating.set(true);
        true
    }
}

impl RefreshDriverObserver for AnimationRefreshDriverObserver {
    fn frame_started(&self, painter: &mut Painter) -> bool {
        // If any WebViews are animating ask them to paint again for another animation tick.
        let animating_webviews = painter.animating_webviews();

        // If nothing is animating any longer, update our state and exit early without requesting
        // any new frames.
        if animating_webviews.is_empty() {
            self.animating.set(false);
            return false;
        }

        if !painter.should_tick_animations() {
            self.animating.set(true);
            return true;
        }

        // Request new animation frames from all animating WebViews.
        if let Err(error) =
            self.constellation_sender
                .send(EmbedderToConstellationMessage::TickAnimation(
                    animating_webviews,
                ))
        {
            warn!("Sending tick to constellation failed ({error:?}).");
            return false;
        }

        self.animating.set(true);
        true
    }
}

/// Script's requests for one rendering update ("update the rendering") of a webview whose document
/// changed while nothing animates: Chromium's `SetNeedsBeginMainFrame`
/// (`cc/trees/layer_tree_host.cc`), Firefox's `nsRefreshDriver::ScheduleViewManagerFlush`. The next
/// frame start sends each requested webview one tick and this observer is done until the next
/// request - a single vsync-aligned frame instead of a fixed script-side timer.
pub(crate) struct RenderingUpdateRequestObserver {
    constellation_sender: Sender<EmbedderToConstellationMessage>,
    requested: RefCell<Vec<WebViewId>>,
}

impl RenderingUpdateRequestObserver {
    pub(crate) fn new(constellation_sender: Sender<EmbedderToConstellationMessage>) -> Self {
        Self {
            constellation_sender,
            requested: Default::default(),
        }
    }

    /// Notes a request. Returns true when it is the first since the last frame start, that is when
    /// the observer has to be (re)added to the refresh driver.
    pub(crate) fn request(&self, webview_id: WebViewId) -> bool {
        let mut requested = self.requested.borrow_mut();
        let first = requested.is_empty();
        if !requested.contains(&webview_id) {
            requested.push(webview_id);
        }
        first
    }
}

impl RefreshDriverObserver for RenderingUpdateRequestObserver {
    fn frame_started(&self, painter: &mut Painter) -> bool {
        let mut requested = std::mem::take(&mut *self.requested.borrow_mut());
        // An animating webview is ticked this frame by the animation observer anyway.
        let animating = painter.animating_webviews();
        requested.retain(|webview_id| !animating.contains(webview_id));
        if !requested.is_empty() {
            if let Err(error) = self
                .constellation_sender
                .send(EmbedderToConstellationMessage::TickAnimation(requested))
            {
                warn!("Sending a rendering-update tick to constellation failed ({error:?}).");
            }
        }
        false
    }
}

enum TimerThreadMessage {
    Request(TimerEventRequest),
    Quit,
}

/// A thread that manages a [`TimerScheduler`] running in the background of the
/// [`RefreshDriver`]. This is necessary because we need a reliable way of waking up the
/// embedder's main thread, which may just be sleeping until the `EventLoopWaker` asks it
/// to wake up.
///
/// It would be nice to integrate this somehow into the embedder thread, but it would
/// require both some communication with the embedder and for all embedders to be well
/// behave respecting wakeup timeouts -- a bit too much to ask at the moment.
pub(crate) struct TimerRefreshDriver {
    sender: Sender<TimerThreadMessage>,
    join_handle: Option<JoinHandle<()>>,
}

impl Default for TimerRefreshDriver {
    fn default() -> Self {
        let (sender, receiver) = crossbeam_channel::unbounded::<TimerThreadMessage>();
        let join_handle = thread::Builder::new()
            .name(String::from("PaintTimerThread"))
            .spawn(move || {
                let mut scheduler = TimerScheduler::default();

                loop {
                    let recv_result = match scheduler.next_deadline() {
                        Some(deadline) => receiver.recv_deadline(deadline),
                        None => receiver.recv().map_err(|_| RecvTimeoutError::Disconnected),
                    };
                    match recv_result {
                        Ok(TimerThreadMessage::Request(request)) => {
                            scheduler.schedule_timer(request);
                        },
                        Err(RecvTimeoutError::Timeout) => scheduler.dispatch_completed_timers(),
                        Ok(TimerThreadMessage::Quit) | Err(RecvTimeoutError::Disconnected) => {
                            return;
                        },
                    }
                }
            })
            .expect("Could not create RefreshDriver timer thread.");

        Self {
            sender,
            join_handle: Some(join_handle),
        }
    }
}

impl TimerRefreshDriver {
    pub(crate) fn queue_timer(&self, duration: Duration, callback: BoxedTimerCallback) {
        let _ = self
            .sender
            .send(TimerThreadMessage::Request(TimerEventRequest {
                callback,
                duration,
            }));
    }
}

impl RefreshDriver for TimerRefreshDriver {
    fn observe_next_frame(&self, new_start_frame_callback: Box<dyn Fn() + Send + 'static>) {
        // LucinaEngine: only used when the embedder has no vsync source of its own; one frame per
        // refresh of a 60 Hz monitor, the rate Chromium's `DelayBasedBeginFrameSource` defaults to.
        const FRAME_DURATION: Duration = Duration::from_micros(16_667);
        self.queue_timer(FRAME_DURATION, new_start_frame_callback);
    }
}

impl Drop for TimerRefreshDriver {
    fn drop(&mut self) {
        let _ = self.sender.send(TimerThreadMessage::Quit);
        if let Some(join_handle) = self.join_handle.take() {
            let _ = join_handle.join();
        }
    }
}
