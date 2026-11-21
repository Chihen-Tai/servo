/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use script::test::find_in_page::{Origin, TextBuffer};

fn buffer(case_sensitive: bool, parts: &[&str]) -> TextBuffer {
    let mut buffer = TextBuffer::new(case_sensitive);
    for (node, part) in parts.iter().enumerate() {
        if *part == "|" {
            buffer.push_break();
        } else {
            buffer.push_text(node as u32, part);
        }
    }
    buffer
}

#[test]
fn case_folding() {
    let text = buffer(false, &["Apple apple APPLE"]);
    assert_eq!(text.find("apple", false), vec![0..5, 6..11, 12..17]);
    let text = buffer(true, &["Apple apple APPLE"]);
    assert_eq!(text.find("apple", false), vec![6..11]);
    assert_eq!(text.find("Apple", false), vec![0..5]);
}

#[test]
fn whole_word() {
    let text = buffer(false, &["cat concat cats cat_ cat."]);
    assert_eq!(text.find("cat", false).len(), 5);
    assert_eq!(text.find("cat", true), vec![0..3, 21..24]);
}

#[test]
fn whitespace_collapses_like_rendering() {
    let text = buffer(false, &["hello \n\t  ", "  world"]);
    assert_eq!(text.find("hello world", false), vec![0..11]);
    assert_eq!(text.find("hello    world", false), vec![0..11]);
    let (start, end) = text.boundaries(&(0..11));
    assert_eq!(start, Origin { node: 0, offset: 0 });
    assert_eq!(end, Origin { node: 1, offset: 7 });
}

#[test]
fn spans_inline_nodes_but_not_blocks() {
    let text = buffer(false, &["foo", "bar"]);
    assert_eq!(text.find("foobar", false), vec![0..6]);
    let (start, end) = text.boundaries(&(0..6));
    assert_eq!(
        (start.node, start.offset, end.node, end.offset),
        (0, 0, 1, 3)
    );
    let text = buffer(false, &["foo", "|", "bar"]);
    assert!(text.find("foobar", false).is_empty());
    assert!(text.find("foo bar", false).is_empty());
}

#[test]
fn non_overlapping_and_utf16_offsets() {
    let text = buffer(false, &["aaaa"]);
    assert_eq!(text.find("aa", false), vec![0..2, 2..4]);
    let text = buffer(false, &["\u{1F600}x\u{1F600}X"]);
    let matches = text.find("x", false);
    assert_eq!(matches.len(), 2);
    assert_eq!(text.boundaries(&matches[1]).0.offset, 3);
    assert!(text.find("", false).is_empty());
}

#[test]
fn nbsp_matches_space() {
    let text = buffer(false, &["a\u{a0}\u{a0}b"]);
    assert_eq!(text.find("a b", false), vec![0..3]);
    assert_eq!(text.find("a  b", false), vec![0..3]);
}

#[test]
fn node_ranges_split_spanning_matches() {
    let text = buffer(false, &["ab ", "cd"]);
    let matches = text.find("b c", false);
    assert_eq!(text.node_ranges(&matches[0]), vec![(0, 1..3), (1, 0..1)]);
}
