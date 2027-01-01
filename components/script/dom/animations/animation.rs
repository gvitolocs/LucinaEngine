/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::DocumentBinding::DocumentMethods;
use script_bindings::domstring::TracedDOMString;
use script_bindings::inheritance::Castable;
use script_bindings::num::Finite;
use script_bindings::reflector::reflect_dom_object_with_proto;
use script_bindings::root::DomRoot;
use stylo_atoms::Atom;

use crate::dom::animationeffect::AnimationEffect;
use crate::dom::bindings::codegen::Bindings::AnimationBinding::{
    AnimationMethods, AnimationPlayState,
};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::MutNullableDom;
use crate::dom::bindings::str::DOMString;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::types::AnimationTimeline;
use crate::dom::window::Window;

/// <https://drafts.csswg.org/web-animations-1/#animation>
#[dom_struct]
pub(crate) struct Animation {
    event_target: EventTarget,

    /// <https://drafts.csswg.org/web-animations-1/#timeline>
    timeline: MutNullableDom<AnimationTimeline>,

    /// <https://drafts.csswg.org/web-animations-1/#animation-associated-effect>
    associated_effect: MutNullableDom<AnimationEffect>,

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-id>
    id: DomRefCell<TracedDOMString>,

    /// <https://drafts.csswg.org/web-animations-1/#play-state>
    play_state: Cell<AnimationPlayState>,

    /// <https://drafts.csswg.org/web-animations-1/#current-playback-rate>
    playback_rate: Cell<f64>,

    /// The times below are expressed in milliseconds since the timeline's time origin. `None` is
    /// the "unresolved" value of the specification.
    ///
    /// <https://drafts.csswg.org/web-animations-1/#current-time>
    current_time: Cell<Option<f64>>,

    /// <https://drafts.csswg.org/web-animations-1/#start-time>
    start_time: Cell<Option<f64>>,

    /// <https://drafts.csswg.org/web-animations-1/#hold-time>
    hold_time: Cell<Option<f64>>,

    /// Whether the animation is waiting for its timeline to be ready before it starts playing.
    /// The task itself is only scheduled once animations are ticked against their timeline.
    ///
    /// <https://drafts.csswg.org/web-animations-1/#pending-play-task>
    pending_play_task: Cell<bool>,
}

impl Animation {
    pub(crate) fn new_inherited() -> Self {
        Self {
            event_target: EventTarget::new_inherited(),
            timeline: Default::default(),
            associated_effect: Default::default(),
            id: Default::default(),
            play_state: Cell::new(AnimationPlayState::Idle),
            playback_rate: Cell::new(1.0),
            current_time: Cell::new(None),
            start_time: Cell::new(None),
            hold_time: Cell::new(None),
            pending_play_task: Cell::new(false),
        }
    }

    fn new_with_proto(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
    ) -> DomRoot<Self> {
        reflect_dom_object_with_proto(cx, Box::new(Self::new_inherited()), global, proto)
    }

    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<Self> {
        Self::new_with_proto(cx, global, None)
    }

    /// <https://drafts.csswg.org/web-animations-1/#animation-set-the-timeline-of-an-animation>
    fn set_the_timeline(&self, timeline: Option<&AnimationTimeline>) {
        // FIXME: Implement this fully
        self.timeline.set(timeline);
    }

    /// <https://drafts.csswg.org/web-animations-1/#animation-set-the-associated-effect-of-an-animation>
    fn set_the_associated_effect(&self, effect: Option<&AnimationEffect>) {
        // FIXME: Implement this fully
        self.associated_effect.set(effect);
    }

    /// The procedure to play an animation with the auto rewind flag set, which is how `play()` and
    /// `reverse()` both call it.
    ///
    /// <https://drafts.csswg.org/web-animations-1/#play-an-animation>
    ///
    /// Note: The pending play task is not scheduled and the start time is not resolved against
    /// the timeline, because that needs the effect timing model and the `ready` promise.
    fn run_the_procedure_to_play(&self) {
        let play_state = self.play_state.get();
        if play_state == AnimationPlayState::Running {
            // Steps 4-5 and 10. A running animation has no pending pause to undo and no boundary to
            // rewind to, so the procedure aborts before it reaches the pending play task.
            return;
        }

        // Steps 4-5 and 7-8. An animation that has finished, or that has never played, is rewound
        // to the start of its effect. A paused one resumes from the moment it parked on, which its
        // hold time already holds, and that hold time is what keeps the animation in place until
        // the pending play task resolves the start time against the timeline.
        if play_state != AnimationPlayState::Paused {
            self.current_time.set(Some(0.0));
            self.hold_time.set(Some(0.0));
        }
        self.start_time.set(None);

        // Steps 9-12.
        self.pending_play_task.set(true);
        self.play_state.set(AnimationPlayState::Running);
    }
}

impl AnimationMethods<crate::DomTypeHolder> for Animation {
    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-animation>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        _object: Option<HandleObject>,
        effect: Option<&AnimationEffect>,
        timeline: Option<Option<&AnimationTimeline>>,
    ) -> DomRoot<Self> {
        // Step 1. Let animation be a new Animation object.
        let animation = Animation::new(cx, window.upcast());

        // Step 2. Run the procedure to set the timeline of an animation on animation passing timeline
        // as the new timeline; or, if the timeline argument is missing, passing the default document
        // timeline of the Document associated with the Window that is the current global object.
        if let Some(timeline) = timeline.flatten() {
            animation.set_the_timeline(Some(timeline));
        } else {
            let document = window.document_unrooted(cx.no_gc());
            let timeline = document.Timeline();
            animation.set_the_timeline(Some(timeline.upcast()));
        }

        // Step 3. Run the procedure to set the associated effect of an animation on animation passing
        // source as the new effect.
        animation.set_the_associated_effect(effect);

        animation
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-effect>
    fn GetEffect(&self) -> Option<DomRoot<AnimationEffect>> {
        self.associated_effect.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-effect>
    fn SetEffect(&self, effect: Option<&AnimationEffect>) {
        // > Setting this attribute updates the object’s associated effect using
        // > the procedure to set the associated effect of an animation.
        self.set_the_associated_effect(effect);
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-animation-effect-timeline-timeline>
    fn GetTimeline(&self) -> Option<DomRoot<AnimationTimeline>> {
        self.timeline.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-animation-effect-timeline-timeline>
    fn SetTimeline(&self, timeline: Option<&AnimationTimeline>) {
        // > Setting this attribute updates the object’s timeline using the procedure
        // > to set the timeline of an animation.
        self.set_the_timeline(timeline);
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-id>
    fn Id(&self) -> DOMString {
        self.id.borrow().clone().root()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-id>
    fn SetId(&self, id: DOMString) {
        *self.id.borrow_mut() = id.traced();
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-playbackrate>
    fn PlaybackRate(&self) -> Finite<f64> {
        // The rate is only ever set from a `Finite` value or its negation, so it stays finite.
        Finite::new(self.playback_rate.get()).unwrap_or_default()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-playbackrate>
    fn SetPlaybackRate(&self, playback_rate: Finite<f64>) {
        // Steps 1-4. The rate the caller passes is the rate the animation ends up with, whatever
        // its play state: only `play()` and `reverse()` have a reason to change the direction.
        self.playback_rate.set(*playback_rate);

        // Note: Steps 5-6. Holding the current time across the change and updating the finished
        // state both need the timeline's current time.
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-playstate>
    fn PlayState(&self) -> AnimationPlayState {
        self.play_state.get()
    }

    event_handler!(finish, GetOnfinish, SetOnfinish);
    event_handler!(cancel, GetOncancel, SetOncancel);
    event_handler!(remove, GetOnremove, SetOnremove);

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-cancel>
    fn Cancel(&self) {
        // Steps 1-3. The pending play task is cancelled and both times become unresolved, which is
        // what leaves the animation without any effect. The play state is set here rather than left
        // to the queued event, so that a handler which reads it sees the canceled animation.
        self.current_time.set(None);
        self.pending_play_task.set(false);
        self.start_time.set(None);
        // The hold time only keeps a paused animation in place, so it goes with the play state.
        self.hold_time.set(None);
        self.play_state.set(AnimationPlayState::Idle);

        // Step 1.10. Queue an event to fire a `cancel` event. The spec skips it for an animation
        // that is already idle, which an animation from `Element::animate()` always is until that
        // method learns to play it, so the check is left out here.
        if self.timeline.get().is_some() {
            self.global()
                .task_manager()
                .dom_manipulation_task_source()
                .queue_simple_event(self.upcast::<EventTarget>(), atom!("cancel"));
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-finish>
    fn Finish(&self) {
        // Steps 1-4. An animation without an effect, or with an infinite duration, throws
        // InvalidStateError, and the current time becomes the end of the effect. Both need the
        // effect timing model.
        // Steps 5-7. The pending tasks are cancelled and their start time resolved against the
        // timeline, which needs the timeline to be ticked.
        self.pending_play_task.set(false);
        self.start_time.set(None);
        self.play_state.set(AnimationPlayState::Finished);

        // Step 8. Queue an event to fire a `finish` event.
        if self.timeline.get().is_some() {
            self.global()
                .task_manager()
                .dom_manipulation_task_source()
                .queue_simple_event(self.upcast::<EventTarget>(), Atom::from("finish"));
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-play>
    fn Play(&self) {
        // Playing an animation that already reached the end of its effect starts it over, and keeps
        // the playback rate, so it never ends up running backwards.
        self.run_the_procedure_to_play();
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-pause>
    fn Pause(&self) {
        let play_state = self.play_state.get();

        // Steps 1-2. Only an animation that is already paused, or that has a pending pause task,
        // stays as it is. A paused animation is not held in place by its pending play task, so
        // pausing one that is still waiting to start takes it to the start of its effect.
        if play_state == AnimationPlayState::Paused {
            return;
        }

        // Steps 3-6 and 10.2. The animation parks on its current time, or at the start of its
        // effect if it has not played yet. A finished animation is already parked, so it keeps the
        // hold time that got it there.
        self.hold_time.set(match play_state {
            AnimationPlayState::Running => self.current_time.get(),
            AnimationPlayState::Idle => Some(0.0),
            _ => self.hold_time.get(),
        });

        // Steps 8 and 10.4. Cancelling the pending play task is what makes the play state paused.
        self.start_time.set(None);
        self.pending_play_task.set(false);
        self.play_state.set(AnimationPlayState::Paused);

        // Note: Steps 9-10. The hold time is resolved from the timeline's current time, which also
        // rejects the `ready` promise of an animation that missed it.
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-updateplaybackrate>
    fn UpdatePlaybackRate(&self, playback_rate: Finite<f64>) {
        // Steps 1-2. The pending playback rate is applied straight away, because the animation does
        // not run on another thread for it to wait for.
        self.playback_rate.set(*playback_rate);

        // Note: Steps 3-4. A finished animation rebases its start time on the timeline, and a
        // running one resumes through the procedure to play an animation.
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-reverse>
    fn Reverse(&self) {
        // Step 1. An animation without an active timeline throws InvalidStateError, which needs the
        // timeline to be ticked.

        // Steps 2-3. The rate becomes the additive inverse of itself, so a rate of zero, which
        // leaves the animation where it is, stays zero.
        self.playback_rate.set(-self.playback_rate.get());

        // Step 4. Reversing rewinds an animation that already played past its new end.
        self.run_the_procedure_to_play();
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-persist>
    fn Persist(&self) {
        // Setting the is-persisted flag only decides whether the animation is automatically
        // replaced, which the unexposed `replaceState` reports.
    }
}
