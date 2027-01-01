/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The bookkeeping of requests the embedder sends to one pipeline's script thread and the script
//! thread answers later (page text, scroll to a find match; LucinaNet find bar), as pure
//! decisions with no I/O, so that they are unit tested.
//!
//! The rule they implement: the embedder gets exactly one answer for every request. The answer
//! of a pipeline that is no longer the shown one is replaced by an empty answer, a pipeline that
//! exits first has all its waiting requests answered at once, and an answer for an id that is
//! not (or no longer) pending is ignored. Ids are never logged with any text; there is none here.

use std::hash::Hash;

use rustc_hash::FxHashMap;

/// The requests sent to a pipeline's script thread and not answered yet, with the pipeline asked.
pub struct PendingRequests<Id, Pipeline> {
    map: FxHashMap<Id, Pipeline>,
}

impl<Id, Pipeline> Default for PendingRequests<Id, Pipeline> {
    fn default() -> Self {
        Self {
            map: FxHashMap::default(),
        }
    }
}

impl<Id: Copy + Eq + Hash, Pipeline: Copy + Eq> PendingRequests<Id, Pipeline> {
    /// Records that `id` was sent to `pipeline`.
    pub fn request(&mut self, id: Id, pipeline: Pipeline) {
        self.map.insert(id, pipeline);
    }

    /// Takes the request `id` out. `None` if it is not pending (already answered, or never
    /// sent): the caller must then send nothing.
    pub fn take(&mut self, id: Id) -> Option<Pipeline> {
        self.map.remove(&id)
    }

    /// Whether the answer of `source` to a request that was `asked` of a pipeline may be passed
    /// on: the request went to `source` and `source` is still the pipeline shown.
    pub fn is_shown_answer(asked: Pipeline, source: Pipeline, shown: Option<Pipeline>) -> bool {
        asked == source && shown == Some(source)
    }

    /// Takes out every request waiting on `pipeline` (it exited): they are all to be answered
    /// now, empty. Requests of other pipelines stay pending.
    pub fn take_waiting_for(&mut self, pipeline: Pipeline) -> Vec<Id> {
        let waiting: Vec<Id> = self
            .map
            .iter()
            .filter(|(_, asked)| **asked == pipeline)
            .map(|(id, _)| *id)
            .collect();
        for id in &waiting {
            self.map.remove(id);
        }
        waiting
    }

    /// The number of requests waiting.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

/// The embedder side of the same rule: a callback per request id, called once with the answer.
/// The callback is removed from the map before it can run, and nothing else holds the answer.
pub struct PendingCallbacks<Id, Reply> {
    next: usize,
    make_id: fn(usize) -> Id,
    pending: FxHashMap<Id, Box<dyn FnOnce(Reply)>>,
}

impl<Id: Copy + Eq + Hash, Reply> PendingCallbacks<Id, Reply> {
    /// An empty map; `make_id` turns the counter (0, 1, 2, ...) into an id.
    pub fn new(make_id: fn(usize) -> Id) -> Self {
        Self {
            next: 0,
            make_id,
            pending: FxHashMap::default(),
        }
    }

    /// Registers `callback` and returns the id to send with the request.
    pub fn register(&mut self, callback: Box<dyn FnOnce(Reply)>) -> Id {
        let id = (self.make_id)(self.next);
        self.next += 1;
        self.pending.insert(id, callback);
        id
    }

    /// The callback for `id`, removed from the map so that it can be called after the borrow of
    /// this struct is released. `None` for an id that was already answered or never registered.
    pub fn take(&mut self, id: Id) -> Option<Box<dyn FnOnce(Reply)>> {
        self.pending.remove(&id)
    }

    /// The number of callbacks waiting.
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    #[cfg(test)]
    fn counter(&self) -> usize {
        self.next
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    type Pending = PendingRequests<u32, u8>;

    #[test]
    fn an_answer_from_a_pipeline_that_is_not_the_shown_one_is_not_passed_on() {
        // Asked pipeline 1, it answers while pipeline 2 is shown (it was navigated away).
        assert!(!Pending::is_shown_answer(1, 1, Some(2)));
        // Nothing is shown any more.
        assert!(!Pending::is_shown_answer(1, 1, None));
        // The answer comes from a pipeline other than the one asked.
        assert!(!Pending::is_shown_answer(1, 2, Some(2)));
        assert!(!Pending::is_shown_answer(1, 2, Some(1)));
        // The asked pipeline answers and it is the shown one: passed on.
        assert!(Pending::is_shown_answer(1, 1, Some(1)));
    }

    #[test]
    fn pipeline_exit_answers_all_waiting_ids_and_only_those_of_that_pipeline() {
        let mut pending = Pending::default();
        pending.request(10, 1);
        pending.request(11, 2);
        pending.request(12, 1);
        pending.request(13, 3);
        let mut waiting = pending.take_waiting_for(1);
        waiting.sort_unstable();
        assert_eq!(waiting, vec![10, 12]);
        // The others are still pending, and the exited pipeline's are gone.
        assert_eq!(pending.len(), 2);
        assert_eq!(pending.take(11), Some(2));
        assert_eq!(pending.take(13), Some(3));
        assert_eq!(pending.take(10), None);
        assert_eq!(pending.take(12), None);
        // Nothing waits on a pipeline that has nothing pending.
        assert!(pending.take_waiting_for(9).is_empty());
    }

    #[test]
    fn an_answer_for_an_unknown_id_is_ignored() {
        let mut pending = Pending::default();
        pending.request(1, 1);
        assert_eq!(pending.take(99), None);
        // The unknown answer changed nothing.
        assert_eq!(pending.len(), 1);
        assert_eq!(pending.take(1), Some(1));
    }

    #[test]
    fn ids_are_removed_after_answering() {
        let mut pending = Pending::default();
        pending.request(5, 1);
        assert_eq!(pending.take(5), Some(1));
        assert!(pending.is_empty());
        // A second answer for the same id (the pipeline exit raced it) sends nothing.
        assert_eq!(pending.take(5), None);
        // And the exit of the pipeline finds nothing left to answer.
        assert!(pending.take_waiting_for(1).is_empty());
    }

    #[test]
    fn a_reused_id_follows_the_latest_request() {
        let mut pending = Pending::default();
        pending.request(7, 1);
        pending.request(7, 2);
        assert_eq!(pending.len(), 1);
        assert_eq!(pending.take(7), Some(2));
    }

    /// The helper has no logging and no text: it is ids and counts. By inspection of its own
    /// non-test source; the forbidden names are written with `concat!` so this test does not
    /// match itself.
    #[test]
    fn the_non_test_source_logs_nothing() {
        let source = include_str!("pending_requests.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        let code: String = production
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        for name in [
            concat!("log", "::"),
            concat!("debug", "!("),
            concat!("trace", "!("),
            concat!("warn", "!("),
            concat!("info", "!("),
            concat!("error", "!("),
            concat!("println", "!("),
            concat!("dbg", "!("),
        ] {
            assert!(!code.contains(name), "pending_requests.rs mentions {name}");
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    struct Id(usize);

    #[test]
    fn callbacks_get_increasing_ids_starting_at_zero() {
        let mut callbacks: PendingCallbacks<Id, u8> = PendingCallbacks::new(Id);
        let a = callbacks.register(Box::new(|_| {}));
        let b = callbacks.register(Box::new(|_| {}));
        let c = callbacks.register(Box::new(|_| {}));
        assert_eq!((a, b, c), (Id(0), Id(1), Id(2)));
        assert_eq!(callbacks.counter(), 3);
        assert_eq!(callbacks.len(), 3);
    }

    #[test]
    fn a_callback_is_taken_out_once_and_called_with_the_answer() {
        let mut callbacks: PendingCallbacks<Id, String> = PendingCallbacks::new(Id);
        let seen = Rc::new(RefCell::new(Vec::new()));
        let seen_by_callback = seen.clone();
        let id = callbacks.register(Box::new(move |answer| {
            seen_by_callback.borrow_mut().push(answer);
        }));
        let other = callbacks.register(Box::new(|_| panic!("must not be called")));
        let callback = callbacks.take(id).expect("the callback is pending");
        // It left the map before it runs.
        assert_eq!(callbacks.len(), 1);
        callback("answer".to_owned());
        assert_eq!(*seen.borrow(), vec!["answer".to_owned()]);
        // A second answer for the same id finds no callback; an unknown id neither.
        assert!(callbacks.take(id).is_none());
        assert!(callbacks.take(Id(99)).is_none());
        assert!(callbacks.take(other).is_some());
        assert!(callbacks.is_empty());
    }
}
