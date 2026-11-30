/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
// Portions Copyright 2022 The Chromium Authors. BSD-3-Clause; see LICENSE-CHROMIUM.

//! A fast path for the HTML fragment parsing algorithm (`innerHTML` and friends).
//!
//! Ported from Blink's `third_party/blink/renderer/core/html/parser/html_document_parser_fastpath.cc`:
//!
//! > Copyright 2022 The Chromium Authors
//! > Use of this source code is governed by a BSD-style license that can be
//! > found in the LICENSE file.
//!
//! (BSD-3-Clause, see `LICENSE-CHROMIUM`.)
//!
//! It only accepts markup for which the HTML tree builder would build exactly the nesting the
//! tags spell out: a small set of tags, every container closed by its own end tag, no nesting
//! that the tree builder fixes up (`p` only holds phrasing content, no `a` in `a`, `li` in
//! `li` or `button` in `button`), no comments, no custom elements, no `is`/`on*` attributes,
//! duplicate attributes, NULs, carriage returns or uncommon character references. Anything
//! else returns `None` and the caller runs the general parser. Unlike Blink, the input is
//! validated completely before the first node is created, so bailing out never leaves nodes
//! behind and costs only the scan.

use std::borrow::Cow;

use html5ever::{LocalName, QualName, local_name, ns};
use js::context::JSContext;

use crate::dom::SuppressObserver;
use crate::dom::bindings::codegen::Bindings::DocumentBinding::DocumentMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::document::Document;
use crate::dom::documentfragment::DocumentFragment;
use crate::dom::element::{Element, ElementCreator};
use crate::dom::html::htmlformelement::HTMLFormElement;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::node::{Node, NodeTraits};
use crate::dom::servoparser::{ElementAttribute, ParsingAlgorithm, create_element_for_token};
use crate::dom::text::Text;

/// Blink's limit; the general parser handles deeper trees without recursion.
const MAX_DEPTH: usize = 512;

#[derive(Clone, Copy, PartialEq)]
enum Content {
    Flow,
    Phrasing,
    ListItems,
}

#[derive(Clone, Copy, PartialEq)]
enum Special {
    None,
    A,
    Li,
    Button,
}

#[derive(Clone, Copy)]
struct TagInfo {
    void: bool,
    /// Allowed where only phrasing content is allowed.
    phrasing: bool,
    content: Content,
    special: Special,
}

const fn container(phrasing: bool, content: Content, special: Special) -> TagInfo {
    TagInfo {
        void: false,
        phrasing,
        content,
        special,
    }
}

const fn void(phrasing: bool) -> TagInfo {
    TagInfo {
        void: true,
        phrasing,
        content: Content::Phrasing,
        special: Special::None,
    }
}

fn tag_info(name: &str) -> Option<(LocalName, TagInfo)> {
    use Content::*;
    let flow = container(false, Flow, Special::None);
    let phrasing = container(true, Phrasing, Special::None);
    let heading = container(false, Phrasing, Special::None);
    Some(match name {
        "div" => (local_name!("div"), flow),
        "footer" => (local_name!("footer"), flow),
        "header" => (local_name!("header"), flow),
        "section" => (local_name!("section"), flow),
        "article" => (local_name!("article"), flow),
        "aside" => (local_name!("aside"), flow),
        "nav" => (local_name!("nav"), flow),
        "main" => (local_name!("main"), flow),
        "ul" => (local_name!("ul"), container(false, ListItems, Special::None)),
        "ol" => (local_name!("ol"), container(false, ListItems, Special::None)),
        "li" => (local_name!("li"), container(false, Flow, Special::Li)),
        "p" => (local_name!("p"), heading),
        "h1" => (local_name!("h1"), heading),
        "h2" => (local_name!("h2"), heading),
        "h3" => (local_name!("h3"), heading),
        "h4" => (local_name!("h4"), heading),
        "h5" => (local_name!("h5"), heading),
        "h6" => (local_name!("h6"), heading),
        "a" => (local_name!("a"), container(true, Flow, Special::A)),
        "button" => (
            local_name!("button"),
            container(true, Phrasing, Special::Button),
        ),
        "span" => (local_name!("span"), phrasing),
        "label" => (local_name!("label"), phrasing),
        "b" => (local_name!("b"), phrasing),
        "i" => (local_name!("i"), phrasing),
        "strong" => (local_name!("strong"), phrasing),
        "em" => (local_name!("em"), phrasing),
        "small" => (local_name!("small"), phrasing),
        "code" => (local_name!("code"), phrasing),
        "input" => (local_name!("input"), void(true)),
        "br" => (local_name!("br"), void(true)),
        _ => return None,
    })
}

enum Op<'a> {
    Start {
        name: LocalName,
        void: bool,
        attrs: std::ops::Range<usize>,
    },
    End,
    Text(Cow<'a, str>),
}

struct Parser<'a> {
    src: &'a str,
    pos: usize,
    depth: usize,
    inside_a: bool,
    inside_li: bool,
    inside_button: bool,
    ops: Vec<Op<'a>>,
    attrs: Vec<(LocalName, Cow<'a, str>)>,
}

type Res<T> = Result<T, ()>;

fn is_ws(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\x0c')
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Res<u8> {
        self.src.as_bytes().get(self.pos).copied().ok_or(())
    }

    fn skip_ws(&mut self) {
        while self.peek().is_ok_and(is_ws) {
            self.pos += 1;
        }
    }

    /// Text up to the next `<` or the end, with character references decoded.
    fn scan_text(&mut self, stop: u8) -> Res<Cow<'a, str>> {
        let bytes = self.src.as_bytes();
        let start = self.pos;
        while let Some(&c) = bytes.get(self.pos) {
            match c {
                b'&' => return self.scan_escaped(start, stop),
                b'\r' | b'\0' => return Err(()),
                _ if c == stop => break,
                _ => self.pos += 1,
            }
        }
        Ok(Cow::Borrowed(&self.src[start..self.pos]))
    }

    fn scan_escaped(&mut self, start: usize, stop: u8) -> Res<Cow<'a, str>> {
        let bytes = self.src.as_bytes();
        let mut out = String::from(&self.src[start..self.pos]);
        let mut run = self.pos;
        while let Some(&c) = bytes.get(self.pos) {
            match c {
                b'&' => {
                    out.push_str(&self.src[run..self.pos]);
                    out.push(self.char_ref()?);
                    run = self.pos;
                },
                b'\r' | b'\0' => return Err(()),
                _ if c == stop => break,
                _ => self.pos += 1,
            }
        }
        out.push_str(&self.src[run..self.pos]);
        Ok(Cow::Owned(out))
    }

    /// A `;`-terminated character reference whose decoding involves no parse error
    /// replacement: a few common named ones and numeric ones outside the replaced ranges.
    fn char_ref(&mut self) -> Res<char> {
        let rest = &self.src[self.pos + 1..];
        let end = rest.bytes().take(32).position(|c| c == b';').ok_or(())?;
        let name = &rest[..end];
        let c = match name {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            "nbsp" => '\u{a0}',
            _ => {
                let digits = name.strip_prefix('#').ok_or(())?;
                let (digits, radix) = match digits.strip_prefix(['x', 'X']) {
                    Some(hex) => (hex, 16),
                    None => (digits, 10),
                };
                if digits.is_empty() ||
                    digits.len() > 8 ||
                    !digits.bytes().all(|c| (c as char).is_digit(radix))
                {
                    return Err(());
                }
                let n = u32::from_str_radix(digits, radix).map_err(|_| ())?;
                let ok = matches!(n, 0x09 | 0x0a | 0x0c | 0x20..=0x7e | 0xa0..=0xfdcf | 0xfdf0..=0x10ffff) &&
                    n & 0xfffe != 0xfffe;
                char::from_u32(n).filter(|_| ok).ok_or(())?
            },
        };
        self.pos += end + 2;
        Ok(c)
    }

    fn scan_tag_name(&mut self) -> Res<Cow<'a, str>> {
        let bytes = self.src.as_bytes();
        let start = self.pos;
        let mut lower = true;
        while let Some(&c) = bytes.get(self.pos) {
            if c.is_ascii_alphabetic() || (self.pos > start && c.is_ascii_digit()) {
                lower &= !c.is_ascii_uppercase();
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start || !matches!(self.peek()?, b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\x0c') {
            return Err(());
        }
        let name = &self.src[start..self.pos];
        Ok(if lower {
            Cow::Borrowed(name)
        } else {
            Cow::Owned(name.to_ascii_lowercase())
        })
    }

    /// Attributes up to and including the closing `>` (or `/>`).
    fn parse_attributes(&mut self) -> Res<std::ops::Range<usize>> {
        let first = self.attrs.len();
        loop {
            self.skip_ws();
            match self.peek()? {
                b'>' => {
                    self.pos += 1;
                    break;
                },
                b'/' => {
                    self.pos += 1;
                    if self.peek()? != b'>' {
                        return Err(());
                    }
                    self.pos += 1;
                    break;
                },
                _ => {},
            }
            let start = self.pos;
            let bytes = self.src.as_bytes();
            while bytes
                .get(self.pos)
                .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'-')
            {
                self.pos += 1;
            }
            let name = &self.src[start..self.pos];
            if name.is_empty() ||
                name.eq_ignore_ascii_case("is") ||
                name.eq_ignore_ascii_case("form") ||
                (name.len() > 2 && name[..2].eq_ignore_ascii_case("on"))
            {
                return Err(());
            }
            let name = if name.bytes().any(|c| c.is_ascii_uppercase()) {
                LocalName::from(name.to_ascii_lowercase())
            } else {
                LocalName::from(name)
            };
            self.skip_ws();
            let value = if self.peek()? == b'=' {
                self.pos += 1;
                self.skip_ws();
                match self.peek()? {
                    quote @ (b'"' | b'\'') => {
                        self.pos += 1;
                        let value = self.scan_text(quote)?;
                        if self.peek()? != quote {
                            return Err(());
                        }
                        self.pos += 1;
                        value
                    },
                    _ => {
                        let start = self.pos;
                        while bytes
                            .get(self.pos)
                            .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
                        {
                            self.pos += 1;
                        }
                        if !matches!(self.peek()?, b'>' | b' ' | b'\t' | b'\n' | b'\x0c') {
                            return Err(());
                        }
                        Cow::Borrowed(&self.src[start..self.pos])
                    },
                }
            } else {
                Cow::Borrowed("")
            };
            if self.attrs[first..].iter().any(|(n, _)| *n == name) {
                return Err(());
            }
            self.attrs.push((name, value));
        }
        Ok(first..self.attrs.len())
    }

    /// Children until the end of input or an end tag (`pos` is left on its `/`).
    fn parse_children(&mut self, content: Content) -> Res<()> {
        loop {
            let text = self.scan_text(b'<')?;
            if !text.is_empty() {
                self.ops.push(Op::Text(text));
            }
            if self.pos == self.src.len() {
                return Ok(());
            }
            self.pos += 1;
            if self.peek()? == b'/' {
                return Ok(());
            }
            self.parse_element(content)?;
        }
    }

    fn parse_element(&mut self, parent_content: Content) -> Res<()> {
        let tag = self.scan_tag_name()?;
        let (name, info) = tag_info(&tag).ok_or(())?;
        let allowed = match parent_content {
            Content::Flow => true,
            Content::Phrasing => info.phrasing,
            Content::ListItems => info.special == Special::Li,
        };
        let nested = match info.special {
            Special::A => self.inside_a,
            Special::Button => self.inside_button,
            Special::Li => self.inside_li && parent_content != Content::ListItems,
            Special::None => false,
        };
        self.depth += 1;
        if !allowed || nested || self.depth > MAX_DEPTH {
            return Err(());
        }
        let attrs = self.parse_attributes()?;
        self.ops.push(Op::Start {
            name,
            void: info.void,
            attrs,
        });
        if !info.void {
            let mut info = info;
            if parent_content == Content::Phrasing {
                // An `a` in phrasing content may only hold phrasing content: a block start
                // tag would close an enclosing `p`.
                info.content = Content::Phrasing;
            }
            self.parse_container_children(info)?;
            let close = self.src.as_bytes().get(self.pos + 1..self.pos + 1 + tag.len());
            if !close.is_some_and(|close| close.eq_ignore_ascii_case(tag.as_bytes())) {
                return Err(());
            }
            self.pos += 1 + tag.len();
            self.skip_ws();
            if self.peek()? != b'>' {
                return Err(());
            }
            self.pos += 1;
            self.ops.push(Op::End);
        }
        self.depth -= 1;
        Ok(())
    }

    /// Parses `info`'s children with the restrictions it places on its descendants; at the
    /// end `pos` is on the `/` of an end tag.
    fn parse_container_children(&mut self, info: TagInfo) -> Res<()> {
        let saved = (self.inside_a, self.inside_li, self.inside_button);
        match info.special {
            Special::A => self.inside_a = true,
            Special::Li => self.inside_li = true,
            Special::Button => self.inside_button = true,
            Special::None => {},
        }
        self.parse_children(info.content)?;
        (self.inside_a, self.inside_li, self.inside_button) = saved;
        if self.pos == self.src.len() {
            return Err(());
        }
        Ok(())
    }
}

/// Operations for building the nodes of a parsed fragment, and the attributes they refer to.
pub(crate) struct Parsed<'a> {
    ops: Vec<Op<'a>>,
    attrs: Vec<(LocalName, Cow<'a, str>)>,
}

/// The parsed operations for `markup` in a context element named `context`, or `None` if
/// the general parser is needed.
fn parse<'a>(context: &str, markup: &'a str) -> Option<Parsed<'a>> {
    let info = if context == "body" {
        container(false, Content::Flow, Special::None)
    } else {
        let (_, info) = tag_info(context)?;
        if info.void {
            return None;
        }
        info
    };
    let mut parser = Parser {
        src: markup,
        pos: 0,
        depth: 0,
        inside_a: false,
        inside_li: false,
        inside_button: false,
        ops: Vec::new(),
        attrs: Vec::new(),
    };
    match info.special {
        Special::A => parser.inside_a = true,
        Special::Li => parser.inside_li = true,
        Special::Button => parser.inside_button = true,
        Special::None => {},
    }
    parser.parse_children(info.content).ok()?;
    if parser.pos != markup.len() {
        return None;
    }
    Some(Parsed {
        ops: parser.ops,
        attrs: parser.attrs,
    })
}

/// Creates the nodes of `parsed` in `document` and appends them to `parent`, as the tree
/// builder would.
///
/// `new_fragment` says that `parent` is a document fragment created for this parse, so that
/// script cannot observe the insertions.
fn build(
    cx: &mut JSContext,
    parsed: Parsed<'_>,
    document: &Document,
    parent: &Node,
    new_fragment: bool,
) {
    let insert = |cx: &mut JSContext, node: &Node, parent: &Node| {
        if new_fragment {
            parent.append_new_child_unobserved(cx, node);
        } else {
            Node::insert(cx, node, parent, None, SuppressObserver::Unsuppressed);
        }
    };
    let Parsed { ops, mut attrs } = parsed;
    let reaction_stack = document.custom_element_reaction_stack();
    let mut stack: Vec<DomRoot<Node>> = vec![DomRoot::from_ref(parent)];
    for op in ops {
        let parent = stack.last().expect("unbalanced fast path ops");
        match op {
            Op::Start { name, void, attrs: range } => {
                let element_attrs = attrs[range]
                    .iter_mut()
                    .map(|(name, value)| {
                        ElementAttribute::new(
                            QualName::new(None, ns!(), name.clone()),
                            DOMString::from(std::mem::take(value)),
                        )
                    })
                    .collect();
                let element = create_element_for_token(
                    cx,
                    QualName::new(None, ns!(html), name),
                    element_attrs,
                    document,
                    ElementCreator::ParserCreated(1),
                    ParsingAlgorithm::Fragment,
                    &reaction_stack,
                    false,
                );
                insert(cx, element.upcast(), parent);
                if !void {
                    stack.push(DomRoot::upcast(element));
                }
            },
            Op::End => {
                stack.pop();
            },
            Op::Text(text) => {
                let text = Text::new(cx, DOMString::from(text), document);
                insert(cx, text.upcast(), parent);
            },
        }
    }
}

/// Runs the fast path for the fragment parsing algorithm with context element `context`;
/// `None` if `markup` or the context need the general parser.
pub(crate) fn parse_fragment(
    cx: &mut JSContext,
    context: &Element,
    markup: &str,
) -> Option<DomRoot<DocumentFragment>> {
    // In a form, the parser would associate form controls with it (Blink bails out too).
    if !context.html_element_in_html_document() ||
        context
            .upcast::<Node>()
            .inclusive_ancestors(ShadowIncluding::No)
            .any(|node| node.is::<HTMLFormElement>())
    {
        return None;
    }
    let parsed = parse(context.local_name(), markup)?;

    // The general parser creates the nodes in a new document and adopts them into the
    // context's; creating them in the context's document directly is the same for the
    // elements accepted above (the only adopting steps among them, `input`'s, reset state
    // that a new element does not have).
    let document: DomRoot<Document> = context.owner_document();
    let fragment = DocumentFragment::new(cx, &document);
    build(cx, parsed, &document, fragment.upcast(), true);
    Some(fragment)
}

/// The fast path for parsing a whole HTML document from a string (`DOMParser`): `markup`
/// without a doctype, `html`, `head` or `body` tag ends up in the body that the tree builder
/// creates for empty input, preceded by nothing but ignored whitespace.
pub(crate) fn parse_document_markup(markup: &str) -> Option<Parsed<'_>> {
    // A character reference at the start could decode to whitespace, which the tree builder
    // drops before the body exists.
    let content = markup.trim_start_matches([' ', '\t', '\n', '\x0c']);
    if content.starts_with('&') {
        return None;
    }
    parse("body", content)
}

/// Appends the nodes of `parsed` to the body of `document`, which the general parser
/// built from empty input.
pub(crate) fn build_document_body(cx: &mut JSContext, parsed: Parsed<'_>, document: &Document) {
    let body = document.GetBody().expect("parsing empty input creates a body");
    build(cx, parsed, document, body.upcast(), false);
}
