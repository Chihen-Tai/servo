/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Find in page: the embedder's find bar and the non-standard `window.find()`.

use std::cmp::Ordering;
use std::ops::Range;

use embedder_traits::{EmbedderMsg, FindOptions, FindQuery, FindResult};
use html5ever::{local_name, ns};
use js::context::{JSContext, NoGC};
use js::realm::CurrentRealm;
use layout_api::QueryMsg;
use script_bindings::codegen::GenericBindings::ElementBinding::ScrollLogicalPosition;
use script_bindings::codegen::GenericBindings::WindowBinding::ScrollBehavior;
use script_bindings::dom::UnrootedDom;
use servo_base::text::Utf32CodeUnits;
use style::computed_values::visibility::T as Visibility;
use style::values::specified::box_::DisplayOutside;

use crate::dom::bindings::codegen::Bindings::DocumentBinding::DocumentMethods;
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::codegen::Bindings::SelectionBinding::SelectionMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::characterdata::CharacterData;
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::Node;
use crate::dom::selection::compare_shadow_including_dom_positions;
use crate::dom::text::Text;
use crate::dom::window::scrolling_box::{ScrollAxisState, ScrollRequirement};

/// Separates text that is laid out in different blocks; it never matches.
const BREAK: char = '\0';

/// Where a character of a [`TextBuffer`] came from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Origin {
    /// The index of the text node, as given to [`TextBuffer::push_text`].
    pub node: u32,
    /// The offset of the character in that text node, in characters (not UTF-16 code units).
    pub offset: u32,
}

/// A searchable copy of rendered text: case folded, with whitespace runs collapsed to one space
/// (as `white-space: normal` renders them) and block boundaries marked so matches never span them.
#[derive(Default)]
pub struct TextBuffer {
    case_sensitive: bool,
    chars: Vec<char>,
    origins: Vec<Origin>,
}

fn fold(c: char, case_sensitive: bool) -> char {
    match c {
        ' ' | '\t' | '\n' | '\r' | '\x0c' | '\u{a0}' => ' ',
        _ if case_sensitive => c,
        _ if c.is_ascii() => c.to_ascii_lowercase(),
        // One character for one character, so offsets stay aligned.
        _ => c.to_lowercase().next().unwrap_or(c),
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

impl TextBuffer {
    pub fn new(case_sensitive: bool) -> Self {
        Self {
            case_sensitive,
            ..Default::default()
        }
    }

    pub fn push_text(&mut self, node: u32, text: &str) {
        for (offset, c) in text.chars().enumerate() {
            let folded = fold(c, self.case_sensitive);
            let collapses =
                folded == ' ' && matches!(self.chars.last(), None | Some(&' ') | Some(&BREAK));
            if !collapses {
                self.chars.push(folded);
                self.origins.push(Origin {
                    node,
                    offset: offset as u32,
                });
            }
        }
    }

    pub fn push_break(&mut self) {
        if self.chars.last() == Some(&' ') {
            self.chars.pop();
            self.origins.pop();
        }
        if !matches!(self.chars.last(), None | Some(&BREAK)) {
            self.chars.push(BREAK);
            self.origins.push(Origin { node: 0, offset: 0 });
        }
    }

    /// The non-overlapping matches of `query`, as character ranges of this buffer.
    pub fn find(&self, query: &str, whole_word: bool) -> Vec<Range<usize>> {
        let mut needle = TextBuffer::new(self.case_sensitive);
        needle.push_text(0, query);
        let needle = &needle.chars[..];
        let Some(&first) = needle.first() else {
            return vec![];
        };
        let haystack = &self.chars[..];
        let mut matches = vec![];
        let mut start = 0;
        // ponytail: naive scan, O(n·m) on pathological input; switch to a two-way search
        // (memchr::memmem on UTF-32) if that ever shows up in profiles.
        while start + needle.len() <= haystack.len() {
            let Some(found) = haystack[start..=haystack.len() - needle.len()]
                .iter()
                .position(|&c| c == first)
            else {
                break;
            };
            let begin = start + found;
            let end = begin + needle.len();
            let is_match = haystack[begin..end] == *needle &&
                (!whole_word ||
                    (!(begin > 0 &&
                        is_word_char(haystack[begin - 1]) &&
                        is_word_char(first)) &&
                        !(end < haystack.len() &&
                            is_word_char(haystack[end]) &&
                            is_word_char(needle[needle.len() - 1]))));
            if is_match {
                matches.push(begin..end);
                start = end;
            } else {
                start = begin + 1;
            }
        }
        matches
    }

    /// The DOM positions where `range` starts and ends.
    pub fn boundaries(&self, range: &Range<usize>) -> (Origin, Origin) {
        let mut end = self.origins[range.end - 1];
        end.offset += 1;
        (self.origins[range.start], end)
    }

    /// The parts of `range` in each text node, as `(node, character range)`.
    pub fn node_ranges(&self, range: &Range<usize>) -> Vec<(u32, Range<u32>)> {
        let mut parts: Vec<(u32, Range<u32>)> = vec![];
        for origin in &self.origins[range.clone()] {
            match parts.last_mut() {
                Some((node, part)) if *node == origin.node => part.end = origin.offset + 1,
                _ => parts.push((origin.node, origin.offset..origin.offset + 1)),
            }
        }
        parts
    }
}

/// Whether a match may continue across this element. As in Gecko's `nsFind.cpp`, blocks and
/// table parts separate text, `display: contents` does not, and images and `<hr>` do.
fn is_inline(element: &Element) -> bool {
    element.style_without_reflow().is_some_and(|style| {
        let display = style.get_box().display;
        display.outside() == DisplayOutside::Inline || display.is_contents()
    }) && !matches!(
        *element.local_name(),
        local_name!("br") | local_name!("img") | local_name!("hr")
    )
}

fn utf16_offset(text: &str, chars: u32) -> u32 {
    text.chars()
        .take(chars as usize)
        .map(|c| c.len_utf16() as u32)
        .sum()
}

/// Text inside these is not rendered as the element's text, or is in a replaced element.
fn skips_contents(element: &Element) -> bool {
    if element.is_display_none() {
        return true;
    }
    if *element.namespace() == ns!(svg) {
        return true;
    }
    *element.namespace() == ns!(html) &&
        matches!(
            *element.local_name(),
            local_name!("textarea") |
                local_name!("select") |
                local_name!("iframe") |
                local_name!("object") |
                local_name!("canvas") |
                local_name!("video") |
                local_name!("audio")
        )
}

/// Collect the rendered text nodes of `document` in tree order. Styles must be up to date.
///
/// The nodes are not rooted: rooting thousands of nodes makes unrooting quadratic, and nothing
/// can collect garbage while `no_gc` is held.
fn collect_text<'a>(
    no_gc: &'a NoGC,
    document: &Document,
    case_sensitive: bool,
) -> (TextBuffer, Vec<UnrootedDom<'a, Text>>) {
    let mut buffer = TextBuffer::new(case_sensitive);
    let mut nodes = vec![];
    let Some(root) = document.GetDocumentElement() else {
        return (buffer, nodes);
    };

    let mut last_parent: Option<UnrootedDom<Node>> = None;
    let mut last_block: Option<UnrootedDom<Node>> = None;
    let mut iter = root
        .upcast::<Node>()
        .traverse_preorder_unrooted(no_gc, ShadowIncluding::No);
    while let Some(node) = iter.peek().cloned() {
        if let Some(element) = node.downcast::<Element>() {
            if skips_contents(element) {
                iter.next_skipping_children();
                continue;
            }
            if *element.local_name() == local_name!("br") {
                buffer.push_break();
            }
            iter.next();
            continue;
        }
        iter.next();
        let Some(text) = UnrootedDom::downcast::<Text>(node.clone()) else {
            continue;
        };
        let Some(parent) = node.get_parent_node_unrooted(no_gc) else {
            continue;
        };
        if parent.downcast::<Element>().is_none_or(|parent| {
            parent
                .style_without_reflow()
                .is_none_or(|style| style.get_inherited_box().visibility != Visibility::Visible)
        }) {
            continue;
        }
        if last_parent.as_ref() != Some(&parent) {
            let block = parent
                .inclusive_ancestors_unrooted(no_gc, ShadowIncluding::No)
                .find(|ancestor| ancestor.downcast::<Element>().is_none_or(|e| !is_inline(e)));
            if block != last_block {
                buffer.push_break();
            }
            last_block = block;
            last_parent = Some(parent);
        }
        let data = text.upcast::<CharacterData>().data();
        buffer.push_text(nodes.len() as u32, &data);
        drop(data);
        nodes.push(text);
    }
    (buffer, nodes)
}

fn utf16_position(node: &Text, chars: u32) -> u32 {
    utf16_offset(&node.upcast::<CharacterData>().data(), chars)
}

/// Find `query` in `document`, starting at its selection, then select the match and scroll it
/// into view. With `again`, a match at the selection is skipped. Returns `None` and leaves the
/// selection alone if nothing matches, or if `wrap` is false and nothing matches before the end
/// (or start, going backwards) of the document.
pub(crate) fn find(
    cx: &mut JSContext,
    document: &Document,
    query: &str,
    options: FindOptions,
    again: bool,
    wrap: bool,
) -> Option<FindResult> {
    // One style flush; afterwards style data is read without further queries.
    document.window().layout_reflow(cx, QueryMsg::StyleQuery);
    let selection = document.GetSelection(cx)?;
    let anchor = selection.active_range(cx).map(|range| {
        if again && !options.backwards {
            (range.end_container(), range.end_offset())
        } else {
            (range.start_container(), range.start_offset())
        }
    });

    let no_gc = cx.no_gc();
    let (buffer, nodes) = collect_text(no_gc, document, options.case_sensitive);
    let matches = buffer.find(query, options.whole_word);
    clear_highlights(document);
    if matches.is_empty() {
        return None;
    }
    if options.highlight_all {
        set_highlights(document, &buffer, &nodes, &matches);
    }
    let position = |origin: Origin| {
        let node: &Text = &nodes[origin.node as usize];
        (node, utf16_position(node, origin.offset))
    };

    // Matches are in tree order, so the first one past the selection is a partition point.
    let index = match &anchor {
        None if options.backwards => None,
        None => Some(0),
        Some((node, offset)) => {
            let compare = |m: &Range<usize>| {
                let (match_node, match_offset) = position(buffer.boundaries(m).0);
                compare_shadow_including_dom_positions(
                    no_gc,
                    match_node.upcast(),
                    match_offset,
                    node,
                    *offset,
                )
            };
            if options.backwards {
                let before = matches.partition_point(|m| match compare(m) {
                    Ordering::Less => true,
                    Ordering::Equal => !again,
                    Ordering::Greater => false,
                });
                before.checked_sub(1)
            } else {
                Some(matches.partition_point(|m| compare(m) == Ordering::Less))
                    .filter(|&index| index < matches.len())
            }
        },
    };
    let (index, wrapped) = match index {
        Some(index) => (index, false),
        None if !wrap => return None,
        None if options.backwards => (matches.len() - 1, true),
        None => (0, true),
    };

    let (start, end) = buffer.boundaries(&matches[index]);
    let (start_node, start_offset) = position(start);
    let (end_node, end_offset) = position(end);
    let start_node = DomRoot::from_ref(start_node.upcast::<Node>());
    let end_node = DomRoot::from_ref(end_node.upcast::<Node>());
    let total = matches.len();
    drop(nodes);

    let _ = selection.SetBaseAndExtent(cx, &start_node, start_offset, &end_node, end_offset);
    if let Some(parent) = start_node.GetParentElement() {
        let axis = ScrollAxisState {
            position: ScrollLogicalPosition::Center,
            requirement: ScrollRequirement::IfNotVisible,
        };
        parent.scroll_into_view_with_options(cx, ScrollBehavior::Instant, axis, axis, None, None);
    }

    Some(FindResult {
        current: index + 1,
        total,
        wrapped,
    })
}

fn set_text_run_highlights(text: &Text, ranges: Vec<Range<Utf32CodeUnits>>) -> bool {
    text.upcast::<Node>()
        .layout_data()
        .borrow()
        .as_ref()
        .is_some_and(|layout_data| layout_data.set_text_run_highlights(ranges))
}

fn clear_highlights(document: &Document) {
    let old = std::mem::take(&mut *document.find_highlights().borrow_mut());
    if old.is_empty() {
        return;
    }
    for text in old {
        set_text_run_highlights(&text, vec![]);
    }
    document.window().layout().set_needs_new_display_list();
}

/// Paint every match: the ranges are handed straight to the text runs, so no layout is needed.
/// Text whose box is rebuilt later (by a DOM or style change) loses its highlights until the next
/// search.
fn set_highlights(
    document: &Document,
    buffer: &TextBuffer,
    nodes: &[UnrootedDom<Text>],
    matches: &[Range<usize>],
) {
    let mut per_node: Vec<(u32, Vec<Range<Utf32CodeUnits>>)> = vec![];
    for (node, range) in matches.iter().flat_map(|m| buffer.node_ranges(m)) {
        let range = Utf32CodeUnits(range.start)..Utf32CodeUnits(range.end);
        match per_node.last_mut() {
            Some((last, ranges)) if *last == node => ranges.push(range),
            _ => per_node.push((node, vec![range])),
        }
    }
    let mut highlighted = document.find_highlights().borrow_mut();
    for (node, ranges) in per_node {
        let text = &nodes[node as usize];
        if set_text_run_highlights(text, ranges) {
            highlighted.push(Dom::from_ref(&**text));
        }
    }
    document.window().layout().set_needs_new_display_list();
}

/// Handle a find request from the embedder and report the result back to it.
pub(crate) fn handle_find_request(
    cx: &mut CurrentRealm,
    document: &Document,
    query: Option<FindQuery>,
) {
    // Clearing removes highlights; the selected match stays selected, as in Firefox.
    let Some(query) = query else {
        clear_highlights(document);
        return;
    };
    let result = find(cx, document, &query.query, query.options, query.again, true);
    document.send_to_embedder(EmbedderMsg::FindResult(
        document.window().webview_id(),
        result,
    ));
}
