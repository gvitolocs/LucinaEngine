/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Opaque handles to the text nodes of a page text answer, and the checks that turn one back into
//! a live range (LucinaNet LN-C138, scroll to a find match).
//!
//! `TextRun::node` used to be the raw address of the node's Rust struct, which dangles once the
//! node is garbage collected. Now it is an id minted from a counter ([`IdMint`]) that means
//! nothing outside this thread: every page text request fills a per-pipeline table
//! ([`PageTextHandles`]) that REPLACES the pipeline's previous table, and the ids of the older
//! answer resolve to nothing. The table is dropped when the pipeline exits and when the script
//! thread does.
//!
//! The table is generic over the node handle so that the logic (generations, stale answers,
//! range validation, the acknowledgement mapping) is unit tested without a DOM. In the engine the
//! handle is `Dom<Node>`, which the garbage collector traces, so an entry never dangles; whether
//! the node is still in a document and still has the text the range was found in is checked on
//! every use ([`validate_range`]).
//!
//! Nothing in this file logs, and nothing here ever holds text.

use std::cell::Cell;
use std::hash::Hash;
use std::ops::Range;

use embedder_traits::FindScrollAck;
use rustc_hash::FxHashMap;
use servo_base::text::{AssumeUnder4GB, Utf32CodeUnits};

use crate::dom::bindings::trace::JSTraceable;

/// Mints ids from a monotonic counter. The first id is 1; an id is never handed out twice by one
/// mint, so an id of an older answer can never name a node of a newer one.
#[derive(Default)]
pub(crate) struct IdMint {
    last: Cell<u64>,
}

impl IdMint {
    pub(crate) fn mint(&self) -> u64 {
        let id = self.last.get() + 1;
        self.last.set(id);
        id
    }
}

/// The nodes of one page text answer, by id, and the answer they belong to.
pub(crate) struct HandleTable<N> {
    /// The id of the page text request that filled the table.
    generation: u64,
    nodes: FxHashMap<u64, N>,
}

impl<N> HandleTable<N> {
    pub(crate) fn len(&self) -> usize {
        self.nodes.len()
    }
}

/// The tables of all pipelines of one script thread, keyed by `K` (the pipeline id).
pub(crate) struct PageTextHandles<K, N> {
    tables: FxHashMap<K, HandleTable<N>>,
}

impl<K, N> Default for PageTextHandles<K, N> {
    fn default() -> Self {
        Self {
            tables: FxHashMap::default(),
        }
    }
}

impl<K: Eq + Hash, N> PageTextHandles<K, N> {
    /// Installs the table of the page text request `generation` for `key`, dropping the table
    /// that was there: the ids of the older answer resolve to nothing from now on.
    pub(crate) fn replace(&mut self, key: K, generation: u64, nodes: FxHashMap<u64, N>) {
        self.tables.insert(key, HandleTable { generation, nodes });
    }

    /// Drops the table of `key` (its pipeline exited).
    pub(crate) fn remove(&mut self, key: &K) {
        self.tables.remove(key);
    }

    /// Drops every table (the script thread exits).
    pub(crate) fn clear(&mut self) {
        self.tables.clear();
    }

    /// The number of nodes held for `key`.
    pub(crate) fn held(&self, key: &K) -> usize {
        self.tables.get(key).map_or(0, HandleTable::len)
    }

    /// The node `id` of the page text request `generation` of `key`.
    ///
    /// - `NoText`: no page text was requested for `key` (or its table was dropped).
    /// - `Stale`: the table belongs to another request than `generation`.
    /// - `NoSuchMatch`: this answer has no such id.
    pub(crate) fn resolve(&self, key: &K, generation: u64, id: u64) -> Result<&N, FindScrollAck> {
        let table = self.tables.get(key).ok_or(FindScrollAck::NoText)?;
        if table.generation != generation {
            return Err(FindScrollAck::Stale);
        }
        table.nodes.get(&id).ok_or(FindScrollAck::NoSuchMatch)
    }
}

#[expect(unsafe_code)]
unsafe impl<K, N: JSTraceable> JSTraceable for PageTextHandles<K, N> {
    unsafe fn trace(&self, trc: *mut js::jsapi::JSTracer) {
        for table in self.tables.values() {
            for node in table.nodes.values() {
                unsafe { node.trace(trc) };
            }
        }
    }
}

/// Checks that the byte range of a match still fits the text node it was found in and returns it
/// as a range of UTF-32 code units (characters), which is what layout counts.
///
/// `live_text` is the node's text now. `connected` is whether the node is still in a document.
///
/// - `Stale`: the node is no longer connected, or the live text is shorter than the range's
///   end, or a boundary is no longer on a character boundary.
/// - `NoSuchMatch`: an empty or inverted range.
pub(crate) fn validate_range(
    live_text: &str,
    connected: bool,
    start_byte: usize,
    end_byte: usize,
) -> Result<Range<Utf32CodeUnits>, FindScrollAck> {
    if !connected {
        return Err(FindScrollAck::Stale);
    }
    if start_byte >= end_byte {
        return Err(FindScrollAck::NoSuchMatch);
    }
    if end_byte > live_text.len()
        || !live_text.is_char_boundary(start_byte)
        || !live_text.is_char_boundary(end_byte)
    {
        return Err(FindScrollAck::Stale);
    }
    let start = Utf32CodeUnits::length_of(AssumeUnder4GB, &live_text[..start_byte]);
    let end = start + Utf32CodeUnits::length_of(AssumeUnder4GB, &live_text[start_byte..end_byte]);
    Ok(start..end)
}

/// The acknowledgement for a located match: `NoSuchMatch` when it has no rectangle (nothing is
/// rendered for it), otherwise `Scrolled` or `AlreadyVisible`.
pub(crate) fn scroll_ack(has_rect: bool, scrolled: bool) -> FindScrollAck {
    if !has_rect {
        FindScrollAck::NoSuchMatch
    } else if scrolled {
        FindScrollAck::Scrolled
    } else {
        FindScrollAck::AlreadyVisible
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nodes(ids: &[(u64, &'static str)]) -> FxHashMap<u64, &'static str> {
        ids.iter().copied().collect()
    }

    #[test]
    fn minted_ids_count_up_from_one_and_never_repeat() {
        let mint = IdMint::default();
        let ids: Vec<u64> = (0..5).map(|_| mint.mint()).collect();
        assert_eq!(ids, vec![1, 2, 3, 4, 5]);
    }

    #[test]
    fn ids_are_not_addresses() {
        // Mint an id for each of some live objects: none of them is the object's address, and
        // none can be turned back into a pointer by arithmetic on the address.
        let mint = IdMint::default();
        let mut seen = std::collections::HashSet::new();
        let objects: Vec<Box<u64>> = (0..16).map(Box::new).collect();
        for object in &objects {
            let address = &**object as *const u64 as usize as u64;
            let id = mint.mint();
            assert!(seen.insert(id), "ids are distinct");
            assert_ne!(id, address);
            assert!(
                id < 1 << 20,
                "an id is a small counter value, not a pointer"
            );
        }
    }

    #[test]
    fn a_resolved_id_gives_its_node() {
        let mut handles: PageTextHandles<u8, &str> = PageTextHandles::default();
        handles.replace(1, 7, nodes(&[(1, "a"), (2, "b")]));
        assert_eq!(handles.resolve(&1, 7, 2), Ok(&"b"));
        assert_eq!(handles.resolve(&1, 7, 1), Ok(&"a"));
        assert_eq!(handles.held(&1), 2);
    }

    #[test]
    fn an_id_of_an_older_generation_is_stale() {
        let mut handles: PageTextHandles<u8, &str> = PageTextHandles::default();
        handles.replace(1, 7, nodes(&[(1, "a")]));
        // The same page asked for its text again: the table is replaced.
        handles.replace(1, 8, nodes(&[(2, "a")]));
        // The embedder still holds the answer of request 7 and asks with it.
        assert_eq!(handles.resolve(&1, 7, 1), Err(FindScrollAck::Stale));
        // Even an id that happens to be present in the new table does not resolve for the old
        // generation.
        assert_eq!(handles.resolve(&1, 7, 2), Err(FindScrollAck::Stale));
        // The new answer resolves.
        assert_eq!(handles.resolve(&1, 8, 2), Ok(&"a"));
        // The replaced table's nodes are not held any more.
        assert_eq!(handles.held(&1), 1);
        assert_eq!(handles.resolve(&1, 8, 1), Err(FindScrollAck::NoSuchMatch));
    }

    #[test]
    fn a_generation_from_the_future_is_stale_too() {
        let mut handles: PageTextHandles<u8, &str> = PageTextHandles::default();
        handles.replace(1, 7, nodes(&[(1, "a")]));
        assert_eq!(handles.resolve(&1, 9, 1), Err(FindScrollAck::Stale));
    }

    #[test]
    fn an_unknown_id_in_the_current_generation_is_no_such_match() {
        let mut handles: PageTextHandles<u8, &str> = PageTextHandles::default();
        handles.replace(1, 7, nodes(&[(1, "a")]));
        assert_eq!(handles.resolve(&1, 7, 99), Err(FindScrollAck::NoSuchMatch));
    }

    #[test]
    fn a_pipeline_that_never_asked_for_page_text_has_no_text() {
        let mut handles: PageTextHandles<u8, &str> = PageTextHandles::default();
        handles.replace(1, 7, nodes(&[(1, "a")]));
        assert_eq!(handles.resolve(&2, 7, 1), Err(FindScrollAck::NoText));
    }

    #[test]
    fn pipeline_exit_drops_its_table_and_only_its_table() {
        let mut handles: PageTextHandles<u8, &str> = PageTextHandles::default();
        handles.replace(1, 7, nodes(&[(1, "a")]));
        handles.replace(2, 8, nodes(&[(2, "b")]));
        handles.remove(&1);
        assert_eq!(handles.held(&1), 0);
        assert_eq!(handles.resolve(&1, 7, 1), Err(FindScrollAck::NoText));
        assert_eq!(handles.resolve(&2, 8, 2), Ok(&"b"));
        // Removing a pipeline that has no table is harmless.
        handles.remove(&1);
        handles.remove(&9);
    }

    #[test]
    fn script_thread_exit_drops_every_table() {
        let mut handles: PageTextHandles<u8, &str> = PageTextHandles::default();
        handles.replace(1, 7, nodes(&[(1, "a")]));
        handles.replace(2, 8, nodes(&[(2, "b")]));
        handles.clear();
        assert_eq!(handles.held(&1), 0);
        assert_eq!(handles.held(&2), 0);
        assert_eq!(handles.resolve(&2, 8, 2), Err(FindScrollAck::NoText));
    }

    #[test]
    fn dropping_a_table_drops_its_handles() {
        use std::rc::Rc;
        let probe = Rc::new(());
        let mut handles: PageTextHandles<u8, Rc<()>> = PageTextHandles::default();
        let mut first = FxHashMap::default();
        first.insert(1, probe.clone());
        handles.replace(1, 7, first);
        assert_eq!(Rc::strong_count(&probe), 2);
        // A replacement releases the old handles.
        handles.replace(1, 8, FxHashMap::default());
        assert_eq!(Rc::strong_count(&probe), 1);
        let mut second = FxHashMap::default();
        second.insert(1, probe.clone());
        handles.replace(1, 9, second);
        handles.remove(&1);
        assert_eq!(Rc::strong_count(&probe), 1);
        let mut third = FxHashMap::default();
        third.insert(1, probe.clone());
        handles.replace(2, 9, third);
        handles.clear();
        assert_eq!(Rc::strong_count(&probe), 1);
    }

    // The range validation.

    fn utf32(start: u32, end: u32) -> Range<Utf32CodeUnits> {
        Utf32CodeUnits(start)..Utf32CodeUnits(end)
    }

    #[test]
    fn a_range_inside_the_live_text_is_converted_to_characters() {
        assert_eq!(validate_range("hello world", true, 6, 11), Ok(utf32(6, 11)));
        // Bytes are not characters: "é" is two bytes, one character.
        assert_eq!(validate_range("é world", true, 3, 8), Ok(utf32(2, 7)));
        // Four-byte characters count once.
        assert_eq!(validate_range("a\u{1F600}b", true, 5, 6), Ok(utf32(2, 3)));
    }

    #[test]
    fn a_range_beyond_the_live_length_is_stale() {
        assert_eq!(
            validate_range("hello", true, 3, 9),
            Err(FindScrollAck::Stale)
        );
        assert_eq!(
            validate_range("hello", true, 6, 8),
            Err(FindScrollAck::Stale)
        );
        assert_eq!(validate_range("", true, 0, 1), Err(FindScrollAck::Stale));
    }

    #[test]
    fn a_range_that_ends_exactly_at_the_live_length_is_fine() {
        assert_eq!(validate_range("hello", true, 0, 5), Ok(utf32(0, 5)));
    }

    #[test]
    fn a_disconnected_node_is_stale() {
        assert_eq!(
            validate_range("hello world", false, 0, 5),
            Err(FindScrollAck::Stale)
        );
    }

    #[test]
    fn a_boundary_inside_a_character_is_stale() {
        // The text was edited so that byte 1 is in the middle of "é".
        assert_eq!(validate_range("é!", true, 1, 3), Err(FindScrollAck::Stale));
        assert_eq!(validate_range("é!", true, 0, 1), Err(FindScrollAck::Stale));
    }

    #[test]
    fn an_empty_or_inverted_range_is_no_such_match() {
        assert_eq!(
            validate_range("hello", true, 2, 2),
            Err(FindScrollAck::NoSuchMatch)
        );
        assert_eq!(
            validate_range("hello", true, 4, 2),
            Err(FindScrollAck::NoSuchMatch)
        );
    }

    // The acknowledgement mapping.

    #[test]
    fn no_rectangle_means_no_such_match() {
        assert_eq!(scroll_ack(false, false), FindScrollAck::NoSuchMatch);
        assert_eq!(scroll_ack(false, true), FindScrollAck::NoSuchMatch);
    }

    #[test]
    fn a_scroll_is_scrolled_and_no_scroll_is_already_visible() {
        assert_eq!(scroll_ack(true, true), FindScrollAck::Scrolled);
        assert_eq!(scroll_ack(true, false), FindScrollAck::AlreadyVisible);
    }

    // The logging rule.

    #[test]
    fn the_messages_debug_print_numbers_only() {
        use embedder_traits::TextRunRange;
        let run = TextRunRange {
            node: 3,
            start_byte: 1,
            end_byte: 4,
        };
        assert_eq!(
            format!("{run:?}"),
            "TextRunRange { node: 3, start_byte: 1, end_byte: 4 }"
        );
        assert_eq!(format!("{:?}", FindScrollAck::Stale), "Stale");
    }

    #[test]
    fn the_non_test_source_has_no_logging_and_no_text_printing() {
        let source = include_str!("findtarget.rs");
        let non_test = source
            .split("#[cfg(test)]")
            .next()
            .expect("the file has a non-test part");
        let forbidden = [
            "log::",
            "debug!",
            "trace!",
            "info!",
            "warn!",
            "error!",
            "println!",
            "eprintln!",
            "dbg!",
            "{:?}",
            "{live_text",
        ];
        for needle in forbidden {
            // The doc comments say "logs"; only code is checked, by the macro and format forms.
            assert!(
                !non_test.contains(needle),
                "findtarget.rs must not contain {needle}"
            );
        }
    }
}
