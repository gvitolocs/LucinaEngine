/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Scrolling a find match into view (LucinaNet LN-C138).
//!
//! The match is a character range of a text node. Its rectangle comes from the layout query
//! `query_range_rects`, which creates no DOM object. The scroll is the engine's ordinary
//! scroll-into-view of the cssom-view specification, through `Element::scroll_into_view_with_options`
//! with the match's rectangle as the target: the page sees the `scroll` event the engine queues
//! for any scroll, and nothing else. No `Selection` or `Range` is made, nothing is mutated and
//! the focus does not move.
//!
//! Nothing in this file logs, and no text is read here.

use std::ops::Range;

use app_units::Au;
use embedder_traits::FindScrollAck;
use euclid::{Rect, Vector2D};
use js::context::JSContext;
use layout_api::ScrollContainerQueryFlags;
use servo_base::text::Utf32CodeUnits;
use style_traits::CSSPixel;
use webrender_api::units::LayoutVector2D;

use crate::dom::bindings::codegen::Bindings::ElementBinding::ScrollLogicalPosition;
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::codegen::Bindings::WindowBinding::ScrollBehavior;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::node::findtarget::scroll_ack;
use crate::dom::node::{Node, NodeTraits};
use crate::dom::window::scrolling_box::{ScrollAxisState, ScrollRequirement};

/// Brings the characters `range` of `text_node` into view if they are not, centred in every
/// scrollport that needs a scroll, and says what happened.
///
/// The scroll is instant (this engine has no smooth scrolling).
pub(crate) fn scroll_match_into_view(
    cx: &mut JSContext,
    text_node: &Node,
    range: Range<Utf32CodeUnits>,
) -> FindScrollAck {
    let window = text_node.owner_window();
    let rects = window.range_rects_query(cx, text_node, range.start, range.end);
    // A match over several lines has a rectangle per line: the first one is the one to show.
    let Some(rect) = rects.first().copied() else {
        return scroll_ack(false, false);
    };
    let Some(parent) = text_node.GetParentElement() else {
        return scroll_ack(false, false);
    };
    let parent_node = parent.upcast::<Node>();

    // The rectangle is in the space of the parent element's boxes; the target of the scroll is
    // given relative to the parent's content box.
    let content_box_origin = parent_node.content_box(cx).unwrap_or_default().origin;
    let inner: Rect<Au, CSSPixel> = rect.translate(-content_box_origin.to_vector());

    let center_if_needed = ScrollAxisState {
        position: ScrollLogicalPosition::Center,
        requirement: ScrollRequirement::IfNotVisible,
    };
    let mut scrolled = false;

    // The text may be directly inside a scroll container: the parent itself. Scrolling an
    // element into view only scrolls the ancestors of the element, so the parent's own scrollport
    // is handled here. The rectangle does not move with the parent's own scroll offset, the text
    // does.
    let own_box = parent
        .scrolling_box(ScrollContainerQueryFlags::Inclusive)
        .filter(|scrolling_box| std::ptr::eq(scrolling_box.node(), parent_node));
    if let Some(own) = &own_box {
        let position = own.scroll_position(cx);
        let target = inner.translate(content_box_origin.to_vector() - as_au_vector(position));
        let new_position =
            own.determine_scroll_into_view_position(cx, center_if_needed, center_if_needed, target);
        if new_position != position {
            own.scroll_to(cx, new_position, ScrollBehavior::Instant);
            scrolled = true;
        }
    }

    // Then the scrollports above the parent (and the viewport).
    let own_offset_now = own_box
        .map(|scrolling_box| scrolling_box.scroll_position(cx))
        .unwrap_or_default();
    let inner_for_ancestors = inner.translate(-as_au_vector(own_offset_now));
    let scrolled_above = parent.scroll_into_view_with_options(
        cx,
        ScrollBehavior::Instant,
        center_if_needed,
        center_if_needed,
        None,
        Some(inner_for_ancestors),
    );
    scroll_ack(true, scrolled || scrolled_above)
}

fn as_au_vector(vector: LayoutVector2D) -> Vector2D<Au, CSSPixel> {
    Vector2D::new(Au::from_f32_px(vector.x), Au::from_f32_px(vector.y))
}

#[cfg(test)]
mod tests {
    /// The logging rule by inspection of this file's own non-test source: it logs nothing, reads
    /// no text, creates no selection or range and moves no focus. The forbidden names are
    /// written with `concat!` so this test does not match itself.
    #[test]
    fn the_non_test_source_logs_nothing_and_touches_no_selection_range_or_focus() {
        let source = include_str!("findscroll.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        let code: String = production
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let forbidden = [
            concat!("log", "::"),
            concat!("debug", "!("),
            concat!("trace", "!("),
            concat!("warn", "!("),
            concat!("info", "!("),
            concat!("error", "!("),
            concat!("println", "!("),
            concat!("eprintln", "!("),
            concat!("dbg", "!("),
            concat!("Get", "Selection"),
            concat!("Range", "::new"),
            concat!("run_the_", "focusing_steps"),
            concat!(".", "data()"),
            concat!("Get", "TextContent"),
        ];
        for name in forbidden {
            assert!(!code.contains(name), "findscroll.rs mentions {name}");
        }
    }
}
