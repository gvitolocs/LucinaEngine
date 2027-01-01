/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The horizontal extent of a range of characters inside one text fragment, from the advances of
//! its glyphs (LucinaNet LN-C138).
//!
//! This is the glyph-advance slicing that layout's text selection painter used inline. It is
//! factored out over [`AdvanceStore`] so that the painter and the range rectangle layout query
//! (`Layout::query_range_rects`) share one implementation, and so that it can be unit tested
//! without shaping any font.
//!
//! Limit: horizontal left-to-right text only, as the selection painter before it; vertical and
//! right-to-left text are not handled.

use std::ops::Range;
use std::sync::Arc;

use app_units::Au;
use euclid::num::Zero;
use servo_base::text::Utf32CodeUnits;

use crate::ShapedTextSlice;

/// One glyph, as far as the extent computation cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GlyphAdvance {
    /// How many characters the glyph stands for (a ligature: more than one; a mark that
    /// continues the previous glyph's character: none).
    pub character_count: Utf32CodeUnits,
    pub advance: Au,
    /// Whether the glyph's character is a word separator (it then also gets the justification
    /// adjustment).
    pub is_word_separator: bool,
}

/// A run of shaped glyphs the extent is computed over: [`ShapedTextSlice`] in the engine.
pub trait AdvanceStore {
    fn character_count(&self) -> Utf32CodeUnits;
    fn total_advance(&self) -> Au;
    fn total_word_separators(&self) -> usize;
    fn glyph_advances(&self) -> impl Iterator<Item = GlyphAdvance> + '_;
}

impl AdvanceStore for ShapedTextSlice {
    fn character_count(&self) -> Utf32CodeUnits {
        ShapedTextSlice::character_count(self)
    }

    fn total_advance(&self) -> Au {
        ShapedTextSlice::total_advance(self)
    }

    fn total_word_separators(&self) -> usize {
        ShapedTextSlice::total_word_separators(self)
    }

    fn glyph_advances(&self) -> impl Iterator<Item = GlyphAdvance> + '_ {
        self.glyphs().map(|glyph| GlyphAdvance {
            character_count: glyph.character_count(),
            advance: glyph.advance(),
            is_word_separator: glyph.char_is_word_separator(),
        })
    }
}

impl<T: AdvanceStore> AdvanceStore for Arc<T> {
    fn character_count(&self) -> Utf32CodeUnits {
        (**self).character_count()
    }

    fn total_advance(&self) -> Au {
        (**self).total_advance()
    }

    fn total_word_separators(&self) -> usize {
        (**self).total_word_separators()
    }

    fn glyph_advances(&self) -> impl Iterator<Item = GlyphAdvance> + '_ {
        (**self).glyph_advances()
    }
}

/// The horizontal extent `(start_x, end_x)`, from the start of the fragment, of `range`, a range
/// of the fragment's (transformed) characters, counted like `fragment_first_character`, the index
/// of the fragment's first character in the same counting. The range may begin before or end
/// after the fragment: the extent is then clipped to the fragment (start at 0, end at the
/// fragment's advance). `justification_adjustment` is the extra space added at every word
/// separator.
///
/// A range that begins after the fragment's last glyph gives the fragment's full advance for
/// both ends.
pub fn range_extent<S: AdvanceStore>(
    stores: &[S],
    fragment_first_character: Utf32CodeUnits,
    justification_adjustment: Au,
    range: &Range<Utf32CodeUnits>,
) -> (Au, Au) {
    let mut current_character_index = fragment_first_character;
    let mut current_advance = Au::zero();
    let mut start_advance = None;
    let mut end_advance = None;
    for store in stores {
        let store_character_count = store.character_count();
        if current_character_index + store_character_count < range.start {
            current_advance += store.total_advance()
                + (justification_adjustment * store.total_word_separators() as i32);
            current_character_index += store_character_count;
            continue;
        }

        if current_character_index >= range.end {
            break;
        }

        for glyph in store.glyph_advances() {
            if current_character_index >= range.start {
                start_advance = start_advance.or(Some(current_advance));
            }

            current_character_index += glyph.character_count;
            current_advance += glyph.advance;
            if glyph.is_word_separator {
                current_advance += justification_adjustment;
            }

            if current_character_index <= range.end {
                end_advance = Some(current_advance);
            }
        }
    }

    (
        start_advance.unwrap_or(current_advance),
        end_advance.unwrap_or(current_advance),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fake {
        glyphs: Vec<GlyphAdvance>,
    }

    impl AdvanceStore for Fake {
        fn character_count(&self) -> Utf32CodeUnits {
            self.glyphs.iter().map(|glyph| glyph.character_count).sum()
        }

        fn total_advance(&self) -> Au {
            self.glyphs.iter().map(|glyph| glyph.advance).sum()
        }

        fn total_word_separators(&self) -> usize {
            self.glyphs
                .iter()
                .filter(|glyph| glyph.is_word_separator)
                .count()
        }

        fn glyph_advances(&self) -> impl Iterator<Item = GlyphAdvance> + '_ {
            self.glyphs.iter().copied()
        }
    }

    fn px(value: i32) -> Au {
        Au::from_px(value)
    }

    fn glyph(advance: i32, separator: bool) -> GlyphAdvance {
        GlyphAdvance {
            character_count: Utf32CodeUnits(1),
            advance: px(advance),
            is_word_separator: separator,
        }
    }

    /// One store with one 10px glyph per character of `text`; spaces are word separators.
    fn store(text: &str) -> Fake {
        Fake {
            glyphs: text.chars().map(|c| glyph(10, c == ' ')).collect(),
        }
    }

    fn range(start: u32, end: u32) -> Range<Utf32CodeUnits> {
        Utf32CodeUnits(start)..Utf32CodeUnits(end)
    }

    fn extent(
        stores: &[Fake],
        first: u32,
        justification: i32,
        r: Range<Utf32CodeUnits>,
    ) -> (i32, i32) {
        let (start, end) = range_extent(stores, Utf32CodeUnits(first), px(justification), &r);
        (start.to_px(), end.to_px())
    }

    #[test]
    fn a_range_in_the_middle_of_one_store() {
        // "hello world": the match "llo" is characters 2..5.
        assert_eq!(extent(&[store("hello world")], 0, 0, range(2, 5)), (20, 50));
    }

    #[test]
    fn the_full_range_is_the_whole_advance() {
        assert_eq!(
            extent(&[store("hello world")], 0, 0, range(0, 11)),
            (0, 110)
        );
    }

    #[test]
    fn an_empty_range_at_the_start_has_no_width() {
        assert_eq!(extent(&[store("hello")], 0, 0, range(0, 0)), (0, 0));
    }

    #[test]
    fn an_empty_range_in_the_middle_has_no_width() {
        assert_eq!(extent(&[store("hello")], 0, 0, range(3, 3)), (30, 30));
    }

    #[test]
    fn a_range_that_spans_two_stores() {
        let stores = [store("hello"), store(" worl")];
        // Characters 3..8 are "lo wo": 30 .. 80.
        assert_eq!(extent(&stores, 0, 0, range(3, 8)), (30, 80));
        // A range entirely in the second store: characters 6..9.
        assert_eq!(extent(&stores, 0, 0, range(6, 9)), (60, 90));
    }

    #[test]
    fn a_range_that_runs_past_the_fragment_is_clipped_to_its_end() {
        assert_eq!(
            extent(&[store("hello world")], 0, 0, range(8, 20)),
            (80, 110)
        );
    }

    #[test]
    fn a_range_that_begins_before_the_fragment_is_clipped_to_its_start() {
        // The fragment holds characters 5..16 of its node; the range is 0..7.
        assert_eq!(extent(&[store("hello world")], 5, 0, range(0, 7)), (0, 20));
    }

    #[test]
    fn a_range_after_the_fragment_gives_its_full_advance_at_both_ends() {
        assert_eq!(extent(&[store("hello")], 0, 0, range(9, 12)), (50, 50));
    }

    #[test]
    fn justification_is_added_at_every_word_separator() {
        // "a b c": the spaces are at characters 1 and 3, each widened by 4px.
        let stores = [store("a b c")];
        // "b" is character 2..3: the first space (10 + 4) and 'a' (10) come before it.
        assert_eq!(extent(&stores, 0, 4, range(2, 3)), (24, 34));
        // The whole thing: 5 * 10 + 2 * 4.
        assert_eq!(extent(&stores, 0, 4, range(0, 5)), (0, 58));
    }

    #[test]
    fn justification_of_a_skipped_store_uses_its_separator_count() {
        let stores = [store("a b "), store("cd")];
        // The first store (4 characters) lies before the range and is skipped whole:
        // 4 * 10 + 2 separators * 4 = 48, then "c" is 5..6 and "d" 6..7.
        assert_eq!(extent(&stores, 0, 4, range(5, 6)), (58, 68));
    }

    #[test]
    fn a_glyph_for_two_characters_stands_for_both() {
        // A ligature "fi" (one glyph, two characters, 14px) then "n".
        let ligature = GlyphAdvance {
            character_count: Utf32CodeUnits(2),
            advance: px(14),
            is_word_separator: false,
        };
        let stores = [Fake {
            glyphs: vec![ligature, glyph(10, false)],
        }];
        // The match "n" is character 2..3, after the ligature.
        assert_eq!(extent(&stores, 0, 0, range(2, 3)), (14, 24));
        // A match that ends inside the ligature does not include it.
        assert_eq!(extent(&stores, 0, 0, range(1, 2)), (14, 14));
    }
}
