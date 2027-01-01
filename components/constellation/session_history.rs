/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cmp::PartialEq;
use std::fmt;

use embedder_traits::ViewportDetails;
use log::debug;
use servo_base::id::{BrowsingContextId, HistoryStateId, PipelineId, WebViewId};
use servo_constellation_traits::LoadData;
use servo_url::ServoUrl;

use crate::browsingcontext::NewBrowsingContextInfo;

/// Represents the joint session history
/// <https://html.spec.whatwg.org/multipage/#joint-session-history>
#[derive(Debug)]
pub struct JointSessionHistory {
    /// Diffs used to traverse to past entries. They are ordered by how far they are from the
    /// current entry: the oldest one, the furthest back, is at the front, and the one nearest the
    /// current entry is at the back. [`push_diff`](Self::push_diff) appends the newest, and a
    /// traversal back drains from the back.
    pub past: Vec<SessionHistoryDiff>,

    /// Diffs used to traverse to future entries. Also ordered by how far they are from the current
    /// entry: the one furthest forward is at the front, and the one nearest the current entry is at
    /// the back. A traversal back leaves the nearest one last, and a traversal forward drains from
    /// the back.
    pub future: Vec<SessionHistoryDiff>,
}

impl JointSessionHistory {
    pub fn new() -> JointSessionHistory {
        JointSessionHistory {
            past: Vec::new(),
            future: Vec::new(),
        }
    }

    pub fn history_length(&self) -> usize {
        self.past.len() + 1 + self.future.len()
    }

    pub fn push_diff(&mut self, diff: SessionHistoryDiff) -> Vec<SessionHistoryDiff> {
        debug!("pushing a past entry; removing future");
        self.past.push(diff);
        std::mem::take(&mut self.future)
    }

    pub fn replace_reloader(&mut self, old_reloader: NeedsToReload, new_reloader: NeedsToReload) {
        for diff in self.past.iter_mut().chain(self.future.iter_mut()) {
            diff.replace_reloader(&old_reloader, &new_reloader);
        }
    }

    pub fn replace_history_state(
        &mut self,
        pipeline_id: PipelineId,
        history_state_id: HistoryStateId,
        url: ServoUrl,
    ) {
        if let Some(SessionHistoryDiff::Pipeline {
            new_history_state_id,
            new_url,
            ..
        }) = self.past.iter_mut().find(|diff| match diff {
            SessionHistoryDiff::Pipeline {
                pipeline_reloader: NeedsToReload::No(id),
                ..
            } => pipeline_id == *id,
            _ => false,
        }) {
            *new_history_state_id = history_state_id;
            *new_url = url.clone();
        }

        if let Some(SessionHistoryDiff::Pipeline {
            old_history_state_id,
            old_url,
            ..
        }) = self.future.iter_mut().find(|diff| match diff {
            SessionHistoryDiff::Pipeline {
                pipeline_reloader: NeedsToReload::No(id),
                ..
            } => pipeline_id == *id,
            _ => false,
        }) {
            *old_history_state_id = Some(history_state_id);
            *old_url = url;
        }
    }

    pub fn remove_entries_for_browsing_context(&mut self, context_id: BrowsingContextId) {
        debug!("{}: Removing entries for browsing context", context_id);
        self.past.retain(|diff| match diff {
            SessionHistoryDiff::BrowsingContext {
                browsing_context_id,
                ..
            } => *browsing_context_id != context_id,
            _ => true,
        });
        self.future.retain(|diff| match diff {
            SessionHistoryDiff::BrowsingContext {
                browsing_context_id,
                ..
            } => *browsing_context_id != context_id,
            _ => true,
        });
    }

    /// The diffs of this history that are furthest from the current entry: everything beyond the
    /// `max_live_per_side` nearest on each side. A memory pressure discards the documents of these,
    /// because they are the ones a traversal reaches last.
    pub fn diffs_beyond(
        &self,
        max_live_per_side: usize,
    ) -> impl Iterator<Item = &SessionHistoryDiff> + '_ {
        self.past
            .iter()
            .take(self.past.len().saturating_sub(max_live_per_side))
            .chain(
                self.future
                    .iter()
                    .take(self.future.len().saturating_sub(max_live_per_side)),
            )
    }

    /// The diffs of this history that are nearest the current entry: the `max_live_per_side` on each
    /// side that a memory pressure keeps alive. They are the ones a traversal reaches first.
    pub fn diffs_within(
        &self,
        max_live_per_side: usize,
    ) -> impl Iterator<Item = &SessionHistoryDiff> + '_ {
        self.past
            .iter()
            .skip(self.past.len().saturating_sub(max_live_per_side))
            .chain(
                self.future
                    .iter()
                    .skip(self.future.len().saturating_sub(max_live_per_side)),
            )
    }
}

/// The pipelines a diff names that are still alive.
pub(crate) fn alive_pipelines_of_diff(
    diff: &SessionHistoryDiff,
) -> impl Iterator<Item = PipelineId> {
    [diff.alive_old_pipeline(), diff.alive_new_pipeline()]
        .into_iter()
        .flatten()
}

/// Represents a pending change in a session history, that will be applied
/// once the new pipeline has loaded and completed initial layout / paint.
#[derive(Debug)]
pub struct SessionHistoryChange {
    /// The browsing context to change.
    pub browsing_context_id: BrowsingContextId,

    /// The top-level browsing context ancestor.
    pub webview_id: WebViewId,

    /// The pipeline for the document being loaded.
    pub new_pipeline_id: PipelineId,

    /// The old pipeline that the new pipeline should replace.
    pub replace: Option<NeedsToReload>,

    /// Holds data for not-yet constructed browsing contexts that are not
    /// easily available when they need to be constructed.
    pub new_browsing_context_info: Option<NewBrowsingContextInfo>,

    /// The size and hidpi scale factor of the viewport for the browsing context.
    pub viewport_details: ViewportDetails,
}

/// Represents a pipeline or discarded pipeline in a history entry.
// FIXME: https://github.com/servo/servo/issues/34591
#[expect(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub enum NeedsToReload {
    /// Represents a pipeline that has not been discarded
    No(PipelineId),
    /// Represents a pipeline that has been discarded and must be reloaded with the given `LoadData`
    /// if ever traversed to.
    Yes(PipelineId, LoadData),
}

impl fmt::Display for NeedsToReload {
    fn fmt(&self, fmt: &mut fmt::Formatter) -> fmt::Result {
        match *self {
            NeedsToReload::No(pipeline_id) => write!(fmt, "Alive({})", pipeline_id),
            NeedsToReload::Yes(pipeline_id, ..) => write!(fmt, "Dead({})", pipeline_id),
        }
    }
}

impl NeedsToReload {
    pub fn alive_pipeline_id(&self) -> Option<PipelineId> {
        match *self {
            NeedsToReload::No(pipeline_id) => Some(pipeline_id),
            NeedsToReload::Yes(..) => None,
        }
    }
}

// Custom `PartialEq` that only compares the `PipelineId`s of the same variants while ignoring `LoadData`
impl PartialEq for NeedsToReload {
    fn eq(&self, other: &NeedsToReload) -> bool {
        match *self {
            NeedsToReload::No(pipeline_id) => match *other {
                NeedsToReload::No(other_pipeline_id) => pipeline_id == other_pipeline_id,
                _ => false,
            },
            NeedsToReload::Yes(pipeline_id, _) => match *other {
                NeedsToReload::Yes(other_pipeline_id, _) => pipeline_id == other_pipeline_id,
                _ => false,
            },
        }
    }
}

/// Represents a the difference between two adjacent session history entries.
// FIXME: https://github.com/servo/servo/issues/34591
#[expect(clippy::large_enum_variant)]
#[derive(Debug)]
pub enum SessionHistoryDiff {
    /// Represents a diff where the active pipeline of an entry changed.
    BrowsingContext {
        /// The browsing context whose pipeline changed
        browsing_context_id: BrowsingContextId,
        /// The previous pipeline (used when traversing into the past)
        old_reloader: NeedsToReload,
        /// The next pipeline (used when traversing into the future)
        new_reloader: NeedsToReload,
    },
    /// Represents a diff where the active state of a pipeline changed.
    Pipeline {
        /// The pipeline whose history state changed.
        pipeline_reloader: NeedsToReload,
        /// The old history state id.
        old_history_state_id: Option<HistoryStateId>,
        /// The old url
        old_url: ServoUrl,
        /// The new history state id.
        new_history_state_id: HistoryStateId,
        /// The new url
        new_url: ServoUrl,
    },
    Hash {
        pipeline_reloader: NeedsToReload,
        old_url: ServoUrl,
        new_url: ServoUrl,
    },
}

impl SessionHistoryDiff {
    /// Returns the old pipeline id if that pipeline is still alive, otherwise returns `None`
    pub fn alive_old_pipeline(&self) -> Option<PipelineId> {
        match *self {
            SessionHistoryDiff::BrowsingContext {
                ref old_reloader, ..
            } => match *old_reloader {
                NeedsToReload::No(pipeline_id) => Some(pipeline_id),
                NeedsToReload::Yes(..) => None,
            },
            _ => None,
        }
    }

    /// Returns the new pipeline id if that pipeline is still alive, otherwise returns `None`
    pub fn alive_new_pipeline(&self) -> Option<PipelineId> {
        match *self {
            SessionHistoryDiff::BrowsingContext {
                ref new_reloader, ..
            } => match *new_reloader {
                NeedsToReload::No(pipeline_id) => Some(pipeline_id),
                NeedsToReload::Yes(..) => None,
            },
            _ => None,
        }
    }

    /// Replaces all occurances of the replaced pipeline with a new pipeline
    pub fn replace_reloader(
        &mut self,
        replaced_reloader: &NeedsToReload,
        reloader: &NeedsToReload,
    ) {
        match *self {
            SessionHistoryDiff::BrowsingContext {
                ref mut old_reloader,
                ref mut new_reloader,
                ..
            } => {
                if *old_reloader == *replaced_reloader {
                    *old_reloader = reloader.clone();
                }
                if *new_reloader == *replaced_reloader {
                    *new_reloader = reloader.clone();
                }
            },
            SessionHistoryDiff::Pipeline {
                ref mut pipeline_reloader,
                ..
            } => {
                if *pipeline_reloader == *replaced_reloader {
                    *pipeline_reloader = reloader.clone();
                }
            },
            SessionHistoryDiff::Hash {
                ref mut pipeline_reloader,
                ..
            } => {
                if *pipeline_reloader == *replaced_reloader {
                    *pipeline_reloader = reloader.clone();
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use servo_base::id::{CONSTELLATION_PIPELINE_NAMESPACE_ID, Index};
    use servo_constellation_traits::MemoryPressureLevel;

    use super::*;

    /// A stable id for a test pipeline: `PipelineId::new` needs a namespace set on the calling
    /// thread, which only the `Constellation` ever does.
    fn pipeline(index: u32) -> PipelineId {
        PipelineId {
            namespace_id: CONSTELLATION_PIPELINE_NAMESPACE_ID,
            index: Index::new(index).expect("test indexes are nonzero"),
        }
    }

    fn browsing_context(index: u32) -> BrowsingContextId {
        BrowsingContextId {
            namespace_id: CONSTELLATION_PIPELINE_NAMESPACE_ID,
            index: Index::new(index).expect("test indexes are nonzero"),
        }
    }

    fn load_data(index: u32) -> LoadData {
        let url = ServoUrl::parse(&format!("https://example.com/{index}")).expect("valid test url");
        LoadData::new_for_new_unrelated_webview(url)
    }

    /// A navigation from the document of `from` to the document of `to`. No two navigations in a
    /// test share a pipeline, so a diff is recognized by the pair of pipelines it names.
    fn navigation(from: u32, to: u32) -> SessionHistoryDiff {
        SessionHistoryDiff::BrowsingContext {
            browsing_context_id: browsing_context(to),
            old_reloader: NeedsToReload::No(pipeline(from)),
            new_reloader: NeedsToReload::No(pipeline(to)),
        }
    }

    /// The pipelines a diff holds alive, as numbers, so that diffs can be compared.
    fn live(diff: &SessionHistoryDiff) -> Vec<u32> {
        alive_pipelines_of_diff(diff)
            .map(|id| id.index.0.get())
            .collect()
    }

    /// The pipelines a set of diffs holds alive, as numbers, so that sets can be compared.
    fn live_pipelines<'a>(diffs: impl Iterator<Item = &'a SessionHistoryDiff>) -> Vec<u32> {
        diffs
            .flat_map(alive_pipelines_of_diff)
            .map(|id| id.index.0.get())
            .collect()
    }

    /// A history three entries behind the current one and three ahead of it, each side numbered
    /// from the furthest entry to the nearest one.
    fn six_deep_history() -> JointSessionHistory {
        JointSessionHistory {
            past: vec![navigation(1, 2), navigation(2, 3), navigation(3, 4)],
            future: vec![navigation(9, 8), navigation(8, 7), navigation(7, 6)],
        }
    }

    #[test]
    fn moderate_pressure_keeps_one_live_entry_on_each_side() {
        let history = six_deep_history();
        let cap = MemoryPressureLevel::Moderate.session_history_entries_per_side();

        // The furthest entries are the ones handed back for their documents to be closed, and the
        // nearest ones are the ones a traversal reaches first, so they are the ones that stay live.
        assert_eq!(
            live_pipelines(history.diffs_beyond(cap)),
            vec![1, 2, 2, 3, 9, 8, 8, 7]
        );
        assert_eq!(live_pipelines(history.diffs_within(cap)), vec![3, 4, 7, 6]);
    }

    #[test]
    fn critical_pressure_keeps_no_live_entry_at_all() {
        let history = six_deep_history();
        let cap = MemoryPressureLevel::Critical.session_history_entries_per_side();

        // Every entry the history holds is handed back, and none is left live.
        assert_eq!(live_pipelines(history.diffs_beyond(cap)).len(), 12);
        assert!(live_pipelines(history.diffs_within(cap)).is_empty());
    }

    #[test]
    fn a_discarded_entry_stays_in_the_history_and_reloads() {
        let mut history = JointSessionHistory {
            past: vec![navigation(1, 2), navigation(3, 4)],
            future: Vec::new(),
        };
        let cap = MemoryPressureLevel::Moderate.session_history_entries_per_side();
        assert_eq!(history.diffs_beyond(cap).count(), 1);
        assert_eq!(history.diffs_within(cap).count(), 1);

        // The caller closes the documents the furthest entry names; the entry itself stays, so the
        // user's back list survives and traversing to it reloads the document.
        history.replace_reloader(
            NeedsToReload::No(pipeline(1)),
            NeedsToReload::Yes(pipeline(1), load_data(1)),
        );
        history.replace_reloader(
            NeedsToReload::No(pipeline(2)),
            NeedsToReload::Yes(pipeline(2), load_data(2)),
        );

        assert_eq!(history.history_length(), 3);
        assert_eq!(history.past.len(), 2);
        assert!(matches!(
            &history.past[0],
            SessionHistoryDiff::BrowsingContext {
                old_reloader: NeedsToReload::Yes(..),
                new_reloader: NeedsToReload::Yes(..),
                ..
            }
        ));
        // The entry that stays is untouched, and still holds its documents alive.
        assert_eq!(live_pipelines(history.diffs_within(cap)), vec![3, 4]);
    }

    #[test]
    fn a_history_that_is_already_short_enough_is_not_touched() {
        let history = JointSessionHistory {
            past: vec![navigation(1, 2)],
            future: Vec::new(),
        };
        for cap in [1, 2, 50] {
            assert_eq!(history.diffs_beyond(cap).count(), 0);
            assert_eq!(history.diffs_within(cap).count(), 1);
        }

        // An empty history gives up nothing at any cap.
        let empty = JointSessionHistory::new();
        for cap in [0, 1, 50] {
            assert_eq!(empty.diffs_beyond(cap).count(), 0);
            assert_eq!(empty.diffs_within(cap).count(), 0);
        }
    }

    #[test]
    fn only_a_live_entry_holds_a_document_alive() {
        let discarded = SessionHistoryDiff::BrowsingContext {
            browsing_context_id: browsing_context(5),
            old_reloader: NeedsToReload::Yes(pipeline(1), load_data(1)),
            new_reloader: NeedsToReload::Yes(pipeline(2), load_data(2)),
        };
        assert_eq!(live(&discarded), Vec::<u32>::new());

        // A live entry does name pipelines, which is what the caller closes when it discards it.
        let mut history = JointSessionHistory {
            past: vec![discarded, navigation(3, 4)],
            future: Vec::new(),
        };
        let cap = MemoryPressureLevel::Critical.session_history_entries_per_side();
        assert_eq!(live_pipelines(history.diffs_beyond(cap)), vec![3, 4]);
    }

    #[test]
    fn pressure_levels_keep_one_live_entry_and_nothing_at_all() {
        assert_eq!(
            MemoryPressureLevel::Moderate.session_history_entries_per_side(),
            1
        );
        assert_eq!(
            MemoryPressureLevel::Critical.session_history_entries_per_side(),
            0
        );
    }
}
