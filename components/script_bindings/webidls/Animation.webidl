/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

// https://drafts.csswg.org/web-animations-1/#animation

// https://drafts.csswg.org/web-animations-1/#play-states
enum AnimationPlayState { "idle", "running", "paused", "finished" };

[Exposed=Window, Pref="dom_web_animations_enabled"]
interface Animation : EventTarget {
  constructor(optional AnimationEffect? effect = null,
              optional AnimationTimeline? timeline);
  attribute DOMString                     id;
  attribute AnimationEffect?              effect;
  attribute AnimationTimeline?            timeline;
  attribute double                        playbackRate;
  readonly attribute AnimationPlayState   playState;
  attribute EventHandler                  onfinish;
  attribute EventHandler                  oncancel;
  attribute EventHandler                  onremove;
  undefined cancel();
  undefined finish();
  undefined play();
  undefined pause();
  undefined updatePlaybackRate(double playbackRate);
  undefined reverse();
  undefined persist();

  // The members below are deliberately left out. `startTime`, `currentTime`, `pending`,
  // `replaceState` and `commitStyles` need the effect timing model, and `ready` and `finished`
  // need a JSContext in their generated signature, which requires an `Animation` entry in
  // `components/script_bindings/codegen/Bindings.conf`.
  //          attribute double?                startTime;
  //          attribute double?                currentTime;
  // readonly attribute AnimationReplaceState  replaceState;
  // readonly attribute boolean                pending;
  // readonly attribute Promise<Animation>     ready;
  // readonly attribute Promise<Animation>     finished;
  // [CEReactions]
  // undefined commitStyles();
};
