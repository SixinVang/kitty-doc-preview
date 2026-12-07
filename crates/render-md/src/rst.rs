//! A reStructuredText reader for the block model in [`crate::doc`].
//!
//! Scope: the constructs that show up in READMEs, API docs and books —
//! sections, paragraphs with inline markup, bullet/enumerated/definition and
//! field lists, literal and doctest blocks, block quotes, admonitions,
//! transitions, grid/simple tables, images/figures, raw HTML, hyperlink
//! targets, substitutions, footnote definitions, and the common directives.
//!
//! The parser is line- and indentation-based, carries real source ranges for
//! every block (so hashes, live reload and editor line sync keep working),
//! and shares the Markdown node model, so all rendering paths (text, pixels,
//! images, links) are reused unchanged.

use crate::doc::{dedupe, plain, slugify, Align, Alert, Block, Doc, Item, Meta, Node, Span, Style};
use crate::html;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use xxhash_rust::xxh3::xxh3_64;

/// Parse an reStructuredText document.
pub fn parse(src: &str) -> Doc {
    let lines = split_lines(src);
    let mut ctx = Ctx::default();
    prescan(&lines, &mut ctx);
    let nodes = parse_lines(src, lines, &mut ctx);
    let blocks = nodes
        .into_iter()
        .map(|(node, range)| Block {
            hash: xxh3_64(src[range.clone()].as_bytes()),
            src: range,
            node,
        })
        .collect();
    Doc { blocks }
}

// ---- lines ----

#[derive(Clone)]
struct L {
    text: String,
    start: usize,
    end: usize,
}

impl L {
    fn indent(&self) -> usize {
        self.text.len() - self.text.trim_start_matches(is_space).len()
    }

    fn trim_start_len(&self) -> usize {
        self.indent()
    }

    fn trimmed(&self) -> &str {
        self.text.trim()
    }

    fn is_blank(&self) -> bool {
        self.trimmed().is_empty()
    }
}

fn is_space(c: char) -> bool {
    c == ' ' || c == '\t'
}

fn split_lines(src: &str) -> Vec<L> {
    let mut out = Vec::new();
    let mut start = 0;
    for chunk in src.split_inclusive('\n') {
        let body = chunk.trim_end_matches('\n').trim_end_matches('\r');
        let end = start + body.len();
        out.push(L {
            text: body.to_string(),
            start,
            end,
        });
        start += chunk.len();
    }
    if src.is_empty() {
        out.push(L {
            text: String::new(),
            start: 0,
            end: 0,
        });
    }
    out
}

fn dedent(mut line: L, n: usize) -> L {
    if n == 0 || line.is_blank() {
        return line;
    }
    let cut = n.min(line.text.len());
    if line.text[..cut].chars().all(is_space) {
        let rest = &line.text[cut..];
        line.start += cut;
        line.text = rest.to_string();
    }
    line
}

// ---- shared state ----

#[derive(Default)]
struct Ctx {
    anchors: HashSet<String>,
    targets: HashMap<String, String>,
    subs: HashMap<String, String>,
    /// Adornment styles in order of first use: `(character, overline)`.
    styles: Vec<(char, bool)>,
    anonymous: RefCell<VecDeque<String>>,
    /// `.. _name:` targets with no URL: attach to the next section anchor.
    pending_targets: Vec<String>,
    headings: Vec<(u8, String, String)>,
}

struct P<'a, 'c> {
    src: &'a str,
    lines: Vec<L>,
    i: usize,
    ctx: &'c mut Ctx,
}

fn parse_lines(src: &str, lines: Vec<L>, ctx: &mut Ctx) -> Vec<(Node, Range<usize>)> {
    let mut p = P {
        src,
        lines,
        i: 0,
        ctx,
    };
    p.parse_all()
}

// ---- inline markup ----

fn emit(out: &mut Vec<Span>, text: &str, style: Style, url: Option<String>) {
    if text.is_empty() {
        return;
    }
    match out.last_mut() {
        Some(last) if last.style == style && last.url == url => last.text.push_str(text),
        _ => out.push(Span {
            text: text.to_string(),
            style,
            url,
        }),
    }
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(n) = chars.next() {
                out.push(n);
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn inline(text: &str, ctx: &Ctx) -> Vec<Span> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut plain = String::new();

    fn flush(out: &mut Vec<Span>, plain: &mut String) {
        if !plain.is_empty() {
            emit(out, plain, Style::default(), None);
            plain.clear();
        }
    }

    while i < bytes.len() {
        let rest = &text[i..];
        // Escapes.
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            flush(&mut out, &mut plain);
            let n = rest.chars().nth(1).unwrap_or_default();
            emit(&mut out, &n.to_string(), Style::default(), None);
            i += 1 + n.len_utf8();
            continue;
        }
        // Inline literal: ``text``.
        if let Some(body) = rest.strip_prefix("``") {
            if let Some(end) = body.find("``") {
                let inner = &body[..end];
                if !inner.is_empty() {
                    flush(&mut out, &mut plain);
                    emit(
                        &mut out,
                        &unescape(inner),
                        Style {
                            code: true,
                            ..Default::default()
                        },
                        None,
                    );
                    i += 2 + end + 2;
                    continue;
                }
            }
        }
        // Strong: **text**.
        if let Some(body) = rest.strip_prefix("**") {
            if let Some(end) = body.find("**") {
                let inner = &body[..end];
                if !inner.trim().is_empty() {
                    flush(&mut out, &mut plain);
                    emit(
                        &mut out,
                        &unescape(inner),
                        Style {
                            bold: true,
                            ..Default::default()
                        },
                        None,
                    );
                    i += 2 + end + 2;
                    continue;
                }
            }
        }
        // Emphasis: *text*.
        if let Some(body) = rest.strip_prefix('*') {
            if let Some(end) = body.find('*') {
                let inner = &body[..end];
                if !inner.trim().is_empty() && !inner.starts_with('*') {
                    flush(&mut out, &mut plain);
                    emit(
                        &mut out,
                        &unescape(inner),
                        Style {
                            italic: true,
                            ..Default::default()
                        },
                        None,
                    );
                    i += 1 + end + 1;
                    continue;
                }
            }
        }
        // Interpreted text / references: `text`, `text <url>`_
        if let Some(body) = rest.strip_prefix('`') {
            if let Some(end) = body.find('`') {
                let inner = &body[..end];
                let after = &body[end + 1..];
                if !inner.is_empty() {
                    let consumed = 1 + end + 1;
                    // Role suffix: `text`:role:
                    if let Some((role, rest_after)) = role_suffix(after) {
                        flush(&mut out, &mut plain);
                        push_role(&mut out, inner, &role, ctx);
                        i += consumed + rest_after;
                        continue;
                    }
                    if let Some(reference) = after.strip_prefix("__") {
                        flush(&mut out, &mut plain);
                        let (label, embedded) = link_target(inner);
                        let url = embedded.or_else(|| ctx.anonymous.borrow_mut().pop_front());
                        push_reference(&mut out, &label, url);
                        i += consumed + (after.len() - reference.len());
                        continue;
                    }
                    if let Some(reference) = after.strip_prefix('_') {
                        flush(&mut out, &mut plain);
                        let (label, embedded) = link_target(inner);
                        let url = match embedded {
                            Some(url) => Some(url),
                            None => resolve_reference(inner, ctx),
                        };
                        push_reference(&mut out, &label, url);
                        i += consumed + (after.len() - reference.len());
                        continue;
                    }
                    // Default role: title reference (italic).
                    flush(&mut out, &mut plain);
                    emit(
                        &mut out,
                        &unescape(inner),
                        Style {
                            italic: true,
                            ..Default::default()
                        },
                        None,
                    );
                    i += consumed;
                    continue;
                }
            }
        }
        // Inline role before the text: :role:`text`
        if bytes[i] == b':' {
            if let Some((role, used)) = role_prefix(rest) {
                if let Some(body) = rest[used..].strip_prefix('`') {
                    if let Some(end) = body.find('`') {
                        let inner = &body[..end];
                        flush(&mut out, &mut plain);
                        push_role(&mut out, inner, &role, ctx);
                        i += used + 1 + end + 1;
                        continue;
                    }
                }
            }
        }
        // Substitution: |name|
        if bytes[i] == b'|' {
            if let Some(end) = rest[1..].find('|') {
                let name = &rest[1..1 + end];
                if !name.is_empty() && !name.contains(' ') {
                    if let Some(value) = ctx.subs.get(name) {
                        flush(&mut out, &mut plain);
                        emit(&mut out, value, Style::default(), None);
                        i += 1 + end + 1;
                        continue;
                    }
                }
            }
        }
        // Footnote / citation reference: [1]_ [CIT2002]_
        if bytes[i] == b'[' {
            if let Some(close) = rest.find(']') {
                if rest[close + 1..].starts_with('_') {
                    flush(&mut out, &mut plain);
                    emit(
                        &mut out,
                        &rest[..=close],
                        Style {
                            code: true,
                            ..Default::default()
                        },
                        None,
                    );
                    i += close + 1 + 1;
                    continue;
                }
            }
        }
        // Bare URLs.
        if is_url_start(rest) {
            let end = rest
                .find(|c: char| c.is_whitespace())
                .unwrap_or(rest.len());
            let mut end = end;
            while end > 0 {
                let last = rest[..end].chars().last().unwrap();
                if matches!(last, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}') {
                    end -= last.len_utf8();
                } else {
                    break;
                }
            }
            if end > 0 {
                flush(&mut out, &mut plain);
                let url = &rest[..end];
                emit(
                    &mut out,
                    url,
                    Style {
                        link: true,
                        ..Default::default()
                    },
                    Some(url.to_string()),
                );
                i += end;
                continue;
            }
        }
        // Simple reference: word_ / word__
        if bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' {
            let start = i;
            let mut j = i;
            while j < bytes.len() {
                let c = bytes[j] as char;
                if c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '+' | ':') {
                    j += c.len_utf8();
                } else {
                    break;
                }
            }
            if j > start && j < bytes.len() && bytes[j] == b'_' {
                let name_end = j;
                let name = &text[start..name_end];
                // A trailing `_` only forms a reference when the word is not
                // part of a longer run (e.g. identifiers).
                let before_ok = start == 0
                    || !text[..start]
                        .chars()
                        .last()
                        .is_some_and(|c| c.is_alphanumeric() || c == '_');
                if before_ok && !name.is_empty() {
                    let anon = bytes.get(name_end + 1) == Some(&b'_');
                    flush(&mut out, &mut plain);
                    if anon {
                        let url = ctx.anonymous.borrow_mut().pop_front();
                        push_reference(&mut out, name, url);
                    } else {
                        let url = resolve_reference(name, ctx);
                        push_reference(&mut out, name, url);
                    }
                    i = name_end + if anon { 2 } else { 1 };
                    continue;
                }
            }
        }
        let c = rest.chars().next().unwrap();
        plain.push(c);
        i += c.len_utf8();
    }
    flush(&mut out, &mut plain);
    out
}

fn is_url_start(s: &str) -> bool {
    ["http://", "https://", "ftp://", "mailto:"]
        .iter()
        .any(|p| s.starts_with(p))
}

/// `label <url>` in interpreted text: the label and its embedded target.
fn link_target(inner: &str) -> (String, Option<String>) {
    let text = inner.trim();
    if text.ends_with('>') {
        if let Some(at) = text.rfind(" <") {
            let label = text[..at].trim();
            let url = text[at + 2..text.len() - 1].trim();
            if !url.is_empty() {
                return (unescape(label), Some(url.to_string()));
            }
        }
    }
    (unescape(text), None)
}

fn split_link(inner: &str) -> (String, String) {
    let inner = inner.trim();
    if inner.ends_with('>') {
        if let Some(at) = inner.rfind(" <") {
            let label = inner[..at].trim();
            let target = inner[at + 2..inner.len() - 1].trim();
            if !target.is_empty() {
                return (unescape(label), target.to_string());
            }
        }
    }
    (unescape(inner), inner.to_string())
}

fn resolve_reference(name: &str, ctx: &Ctx) -> Option<String> {
    if let Some(url) = ctx.targets.get(name) {
        return Some(url.clone());
    }
    let slug = slugify(name);
    if !slug.is_empty() && ctx.anchors.contains(&slug) {
        return Some(format!("#{slug}"));
    }
    None
}

fn push_reference(out: &mut Vec<Span>, text: &str, url: Option<String>) {
    let style = Style {
        link: url.is_some(),
        ..Default::default()
    };
    emit(out, text, style, url);
}

fn push_role(out: &mut Vec<Span>, text: &str, role: &str, ctx: &Ctx) {
    // Formula text is LaTeX, not reST text: `\alpha` and `\\` must survive,
    // so it skips the escape pass below.
    if role == "math" {
        emit(out, &crate::math::plain(text), Style::default(), None);
        return;
    }
    let text = unescape(text);
    let code = Style {
        code: true,
        ..Default::default()
    };
    let italic = Style {
        italic: true,
        ..Default::default()
    };
    let bold = Style {
        bold: true,
        ..Default::default()
    };
    match role {
        "code" | "literal" | "file" | "command" | "program" | "envvar" | "option" | "kbd"
        | "samp" | "menuselection" | "guilabel" => emit(out, &text, code, None),
        "emphasis" | "dfn" | "term" => emit(out, &text, italic, None),
        "strong" => emit(out, &text, bold, None),
        "ref" => {
            let (label, name) = split_link(&text);
            let url = resolve_reference(&name, ctx);
            push_reference(out, &label, url);
        }
        "doc" | "download" => {
            let (label, path) = split_link(&text);
            let target = path.split('#').next().unwrap_or(&path).to_string();
            push_reference(out, &label, Some(target));
        }
        "sub" | "sup" | "title" | "abbr" => emit(out, &text, Style::default(), None),
        _ => emit(out, &text, Style::default(), None),
    }
}

/// `:role:` at the start of `s`, returning the role and bytes consumed.
fn role_prefix(s: &str) -> Option<(String, usize)> {
    let rest = s.strip_prefix(':')?;
    let end = rest.find(':')?;
    let role = &rest[..end];
    if role.is_empty() || !role.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
        return None;
    }
    Some((role.to_string(), 1 + end + 1))
}

/// `:role:` immediately after a closing backtick.
fn role_suffix(s: &str) -> Option<(String, usize)> {
    let rest = s.strip_prefix(':')?;
    let end = rest.find(':')?;
    let role = &rest[..end];
    if role.is_empty() || !role.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
        return None;
    }
    Some((role.to_string(), 1 + end + 1))
}

// ---- prescan ----

fn prescan(lines: &[L], ctx: &mut Ctx) {
    for line in lines {
        let t = line.trimmed();
        if let Some((name, value)) = parse_target(t) {
            if !value.is_empty() {
                ctx.targets.insert(name, value);
            }
        } else if let Some((name, value)) = parse_substitution(t) {
            ctx.subs.insert(name, value);
        }
    }
}

fn parse_target(t: &str) -> Option<(String, String)> {
    let rest = t.strip_prefix(".. _")?;
    if rest.starts_with('_') {
        return None;
    }
    let quoted = rest.starts_with('`');
    let (name, value) = rest.split_once(':')?;
    let name = name.trim();
    let name = name
        .strip_prefix('`')
        .and_then(|n| n.strip_suffix('`'))
        .unwrap_or(name);
    if name.is_empty() || (!quoted && name.contains(' ')) {
        return None;
    }
    Some((name.to_string(), value.trim().to_string()))
}

fn parse_substitution(t: &str) -> Option<(String, String)> {
    let rest = t.strip_prefix(".. |")?;
    let (name, after) = rest.split_once('|')?;
    if name.is_empty() {
        return None;
    }
    let after = after.trim_start();
    let (kind, value) = after.split_once("::")?;
    let value = value.trim();
    let text = match kind.trim() {
        "replace" | "unicode" => value.to_string(),
        "image" => format!("[image: {value}]"),
        _ => return None,
    };
    Some((name.to_string(), text))
}

// ---- block parser ----

impl<'a, 'c> P<'a, 'c> {
    fn parse_all(&mut self) -> Vec<(Node, Range<usize>)> {
        let mut out = Vec::new();
        loop {
            self.skip_blank();
            if self.i >= self.lines.len() {
                break;
            }
            let ind = self.lines[self.i].indent();
            if ind > 0 {
                self.block_quote(ind, &mut out);
            } else {
                self.block(&mut out);
            }
        }
        out
    }

    fn skip_blank(&mut self) {
        while self.i < self.lines.len() && self.lines[self.i].is_blank() {
            self.i += 1;
        }
    }

    fn cur(&self) -> Option<&L> {
        self.lines.get(self.i)
    }

    fn range_from(&self, start_i: usize) -> Range<usize> {
        let start = self.lines[start_i].start;
        let end = self
            .lines
            .get(self.i.saturating_sub(1))
            .map_or(start, |l| l.end);
        start..end.max(start)
    }

    fn child(&mut self, lines: Vec<L>) -> Vec<(Node, Range<usize>)> {
        parse_lines(self.src, lines, &mut *self.ctx)
    }

    fn child_nodes(&mut self, lines: Vec<L>) -> Vec<Node> {
        self.child(lines).into_iter().map(|(n, _)| n).collect()
    }

    /// Consume the indented block that follows a directive, without
    /// de-indenting it (options and content are split before dedenting).
    fn take_raw(&mut self, min: usize) -> Vec<L> {
        let mut out = Vec::new();
        while self.i < self.lines.len() {
            let line = &self.lines[self.i];
            if !line.is_blank() && line.indent() < min {
                break;
            }
            out.push(line.clone());
            self.i += 1;
        }
        while out.last().is_some_and(L::is_blank) {
            out.pop();
        }
        out
    }

    /// Consume following lines that are blank or indented at least `min`,
    /// de-indenting by `min`. Trailing blank lines are dropped.
    fn take_region(&mut self, min: usize) -> Vec<L> {
        let mut out = Vec::new();
        while self.i < self.lines.len() {
            let line = &self.lines[self.i];
            if line.is_blank() {
                out.push(line.clone());
                self.i += 1;
                continue;
            }
            if line.indent() >= min {
                out.push(dedent(line.clone(), min));
                self.i += 1;
            } else {
                break;
            }
        }
        while out.last().is_some_and(L::is_blank) {
            out.pop();
        }
        out
    }

    fn block(&mut self, out: &mut Vec<(Node, Range<usize>)>) {
        let start = self.i;
        let Some(line) = self.cur().cloned() else {
            return;
        };
        let t = line.trimmed().to_string();

        if let Some((lines_used, ch, overline, title)) = self.heading_at(self.i) {
            let level = self.level(ch, overline);
            let spans = inline(&title, self.ctx);
            let title_plain = plain(&spans);
            let slug = slugify(&title_plain);
            let slug = if slug.is_empty() {
                "section".to_string()
            } else {
                slug
            };
            let anchor = dedupe(slug, &mut self.ctx.anchors);
            for name in std::mem::take(&mut self.ctx.pending_targets) {
                self.ctx.targets.insert(name, format!("#{anchor}"));
            }
            self.ctx
                .headings
                .push((level, title_plain, anchor.clone()));
            self.i += lines_used;
            out.push((
                Node::Heading {
                    level,
                    anchor,
                    spans,
                },
                self.range_from(start),
            ));
            return;
        }

        if t.starts_with("..") {
            self.explicit_markup(out);
            return;
        }
        if is_transition(&t) {
            self.i += 1;
            out.push((Node::Rule, self.range_from(start)));
            return;
        }
        if is_grid_border(&t) {
            self.grid_table(out);
            return;
        }
        if is_simple_border(&t) {
            self.simple_table(out);
            return;
        }
        if bullet_marker(&t).is_some() {
            self.list(out, false);
            return;
        }
        if enum_marker(&t).is_some() {
            self.list(out, true);
            return;
        }
        if field_marker(&t).is_some() {
            self.field_list(out);
            return;
        }
        if option_marker(&t).is_some() {
            self.option_list(out);
            return;
        }
        if t == "|" || t.starts_with("| ") {
            self.line_block(out);
            return;
        }
        if t.starts_with(">>>") {
            self.doctest(out);
            return;
        }
        // Definition list: a term immediately followed by an indented body.
        if self
            .lines
            .get(self.i + 1)
            .is_some_and(|n| !n.is_blank() && n.indent() > line.indent())
        {
            self.definition_list(out);
            return;
        }
        self.paragraph(out);
    }

    fn level(&mut self, ch: char, overline: bool) -> u8 {
        let key = (ch, overline);
        let level = match self.ctx.styles.iter().position(|s| *s == key) {
            Some(i) => i + 1,
            None => {
                self.ctx.styles.push(key);
                self.ctx.styles.len()
            }
        };
        level.clamp(1, 6) as u8
    }

    fn heading_at(&self, i: usize) -> Option<(usize, char, bool, String)> {
        let line = self.lines.get(i)?;
        if line.is_blank() || line.indent() > 0 {
            return None;
        }
        let adorn = |l: &L| adornment(l.trimmed());
        // Overline title.
        if let (Some(ch), Some(title), Some(under)) = (
            adorn(line),
            self.lines.get(i + 1),
            self.lines.get(i + 2),
        ) {
            if !title.is_blank() && title.indent() == 0 {
                if let Some(uch) = adorn(under) {
                    if ch == uch {
                        return Some((3, ch, true, title.trimmed().to_string()));
                    }
                }
            }
        }
        // Underline title.
        let next = self.lines.get(i + 1)?;
        if !line.is_blank() && line.indent() == 0 {
            if let Some(ch) = adorn(next) {
                if !adorn(line).is_some() {
                    let title = line.trimmed();
                    if next.trimmed().chars().count() >= title.chars().count() {
                        return Some((2, ch, false, title.to_string()));
                    }
                }
            }
        }
        None
    }

    // ---- explicit markup ----

    fn explicit_markup(&mut self, out: &mut Vec<(Node, Range<usize>)>) {
        let start = self.i;
        let t = self.lines[self.i].trimmed().to_string();
        let rest = t.trim_start_matches("..").trim_start();

        // Hyperlink target: `.. _name: url` / `.. __: url`
        if let Some((name, value)) = parse_target(&t) {
            if value.is_empty() {
                self.ctx.pending_targets.push(name);
            } else {
                self.ctx.targets.insert(name, value);
            }
            self.i += 1;
            self.skip_blank_region();
            let _ = start;
            return;
        }
        if let Some(url) = rest.strip_prefix("__:") {
            let url = url.trim().to_string();
            if !url.is_empty() {
                self.ctx.anonymous.borrow_mut().push_back(url);
            }
            self.i += 1;
            self.skip_blank_region();
            return;
        }
        // Substitution definition.
        if t.starts_with(".. |") {
            self.i += 1;
            self.skip_blank_region();
            return;
        }
        // Footnote / citation definition.
        if let Some((label, first)) = footnote_label(rest) {
            self.i += 1;
            let body = self.take_region(self.lines[self.i.saturating_sub(1)].indent() + 1);
            let mut tail = first;
            for l in &body {
                if !tail.is_empty() {
                    tail.push(' ');
                }
                tail.push_str(l.trimmed());
            }
            let mut spans = Vec::new();
            emit(
                &mut spans,
                &format!("[{label}]"),
                Style {
                    code: true,
                    ..Default::default()
                },
                None,
            );
            emit(&mut spans, " ", Style::default(), None);
            spans.extend(inline(&tail, self.ctx));
            out.push((Node::Para(spans), self.range_from(start)));
            return;
        }
        // Directive: `.. name:: args`
        if let Some((name, args)) = parse_directive(rest) {
            self.directive(start, &name, &args, out);
            return;
        }
        // Plain comment: drop the line and its indented body.
        self.i += 1;
        self.skip_blank_region();
        let _ = start;
    }

    /// Consume the indented body that follows explicit markup.
    fn skip_blank_region(&mut self) {
        let ind = self
            .lines
            .get(self.i.saturating_sub(1))
            .map_or(1, |l| l.indent() + 1);
        let _ = self.take_region(ind.max(1));
        while self.i < self.lines.len() && self.lines[self.i].is_blank() {
            self.i += 1;
        }
    }

    fn directive(
        &mut self,
        start: usize,
        name: &str,
        args: &str,
        out: &mut Vec<(Node, Range<usize>)>,
    ) {
        let line = self.lines[start].clone();
        let line_range = line.start..line.end;
        let base = line.indent() + 1;
        self.i += 1;
        let raw = self.take_raw(base);
        let (options, content) = split_options(raw);
        let content_lines = dedent_lines(content, base);
        let content_text = content_lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        if let Some(nodes) = self.directive_nodes(
            name,
            args,
            &options,
            content_lines,
            &content_text,
            &line_range,
        ) {
            out.extend(nodes);
        }
    }

    fn directive_nodes(
        &mut self,
        name: &str,
        args: &str,
        options: &HashMap<String, String>,
        lines: Vec<L>,
        text: &str,
        line_range: &Range<usize>,
    ) -> Option<Vec<(Node, Range<usize>)>> {
        let lname = name.to_ascii_lowercase();
        let single = |node: Node| Some(vec![(node, line_range.clone())]);
        match lname.as_str() {
            "code" | "code-block" | "sourcecode" | "parsed-literal" | "highlight" => {
                let lang = options
                    .get("language")
                    .cloned()
                    .unwrap_or_else(|| args.trim().to_string());
                let lang = if lname == "parsed-literal" || lname == "highlight" {
                    String::new()
                } else {
                    lang
                };
                single(Node::Code {
                    lang,
                    text: text.trim_end().to_string(),
                })
            }
            "math" => single(Node::Math {
                tex: text.trim_end().to_string(),
            }),
            "image" => single(Node::Image {
                url: args.trim().to_string(),
            }),
            "figure" => {
                let mut nodes = vec![
                    (
                        Node::Image {
                            url: args.trim().to_string(),
                        },
                        line_range.clone(),
                    ),
                ];
                nodes.extend(self.child(lines));
                Some(nodes)
            }
            "raw" => {
                if args.to_ascii_lowercase().contains("html") {
                    // Map the HTML reader's offsets back into the source:
                    // `text` is the de-indented content lines joined by `\n`.
                    let mut starts: Vec<(usize, usize, usize)> = Vec::new();
                    let mut offset = 0;
                    for l in &lines {
                        starts.push((offset, l.start, l.end));
                        offset += l.text.len() + 1;
                    }
                    let node_for = |rel: usize, ends: bool| -> usize {
                        let rel = rel.min(text.len());
                        let idx = starts
                            .partition_point(|(off, _, _)| *off <= rel)
                            .saturating_sub(1);
                        let (off, start, end) = starts[idx];
                        let at = start + rel.saturating_sub(off);
                        if ends {
                            at.min(end)
                        } else {
                            at
                        }
                    };
                    let parsed = html::parse(text, &mut self.ctx.anchors);
                    let nodes: Vec<(Node, Range<usize>)> = parsed
                        .into_iter()
                        .map(|(rel, node)| {
                            (node, node_for(rel.start, false)..node_for(rel.end, true))
                        })
                        .collect();
                    if nodes.is_empty() {
                        None
                    } else {
                        Some(nodes)
                    }
                } else {
                    single(Node::Code {
                        lang: args.trim().to_string(),
                        text: text.trim_end().to_string(),
                    })
                }
            }
            "note" | "tip" | "important" | "warning" | "caution" | "attention" | "danger"
            | "error" | "hint" | "seealso" | "admonition" => {
                let alert = alert_for(&lname);
                let mut children = Vec::new();
                if lname == "admonition" && !args.trim().is_empty() {
                    let mut spans = inline(args.trim(), self.ctx);
                    for s in &mut spans {
                        s.style.bold = true;
                    }
                    children.push(Node::Para(spans));
                }
                children.extend(self.child_nodes(lines));
                single(Node::Quote { alert, children })
            }
            "versionadded" | "versionchanged" | "deprecated" => {
                let label = match lname.as_str() {
                    "versionadded" => format!("New in version {}", args.trim()),
                    "versionchanged" => format!("Changed in version {}", args.trim()),
                    _ => format!("Deprecated since version {}", args.trim()),
                }
                .trim_end()
                .to_string();
                let mut children = vec![Node::Para(vec![Span {
                    text: label,
                    style: Style {
                        bold: true,
                        ..Default::default()
                    },
                    url: None,
                }])];
                children.extend(self.child_nodes(lines));
                single(Node::Quote {
                    alert: Some(Alert::Note),
                    children,
                })
            }
            "topic" | "sidebar" => {
                let mut children = Vec::new();
                if !args.trim().is_empty() {
                    let mut spans = inline(args.trim(), self.ctx);
                    for s in &mut spans {
                        s.style.bold = true;
                    }
                    children.push(Node::Para(spans));
                }
                children.extend(self.child_nodes(lines));
                single(Node::Quote { alert: None, children })
            }
            "epigraph" | "highlights" | "pull-quote" | "compound" | "container" => {
                single(Node::Quote {
                    alert: None,
                    children: self.child_nodes(lines),
                })
            }
            "rubric" => {
                let mut spans = inline(args.trim(), self.ctx);
                for s in &mut spans {
                    s.style.bold = true;
                }
                single(Node::Para(spans))
            }
            "include" => single(Node::Para(vec![Span {
                text: format!("include: {}", args.trim()),
                style: Style {
                    code: true,
                    ..Default::default()
                },
                url: None,
            }])),
            "contents" | "toctree" | "sectnum" | "header" | "footer" | "meta" | "class"
            | "default-role" | "role" | "target-notes" | "index" | "only" | "ifconfig" => None,
            _ => {
                // Unknown directive: keep its arguments and body instead of
                // dropping content silently.
                let mut nodes = Vec::new();
                if !args.trim().is_empty() {
                    let mut spans = Vec::new();
                    emit(
                        &mut spans,
                        &format!("{lname}: "),
                        Style {
                            code: true,
                            ..Default::default()
                        },
                        None,
                    );
                    spans.extend(inline(args.trim(), self.ctx));
                    nodes.push((Node::Para(spans), line_range.clone()));
                }
                nodes.extend(self.child(lines));
                if nodes.is_empty() {
                    None
                } else {
                    Some(nodes)
                }
            }
        }
    }

    // ---- quotes / definitions ----

    fn block_quote(&mut self, ind: usize, out: &mut Vec<(Node, Range<usize>)>) {
        let start = self.i;
        let mut lines = self.take_region(ind);
        // An attribution line (`-- Author`) belongs to the quote but is
        // rendered in italics.
        let mut attribution = None;
        if let Some(last) = lines.last() {
            if let Some(a) = last.trimmed().strip_prefix("--") {
                attribution = Some(a.trim().to_string());
                lines.pop();
            }
        }
        let mut children = self.child_nodes(lines);
        if let Some(a) = attribution {
            let mut spans = inline(&a, self.ctx);
            for s in &mut spans {
                s.style.italic = true;
            }
            children.push(Node::Para(spans));
        }
        if !children.is_empty() {
            out.push((
                Node::Quote {
                    alert: None,
                    children,
                },
                self.range_from(start),
            ));
        }
    }

    fn definition_list(&mut self, out: &mut Vec<(Node, Range<usize>)>) {
        let start = self.i;
        let term = self.lines[self.i].trimmed().to_string();
        self.i += 1;
        let ind = self.lines[self.i].indent();
        let lines = self.take_region(ind);
        let body = self.child_nodes(lines);
        out.push((
            Node::Definition {
                term: inline(&term, self.ctx),
                body,
            },
            self.range_from(start),
        ));
        while self.i < self.lines.len() && self.lines[self.i].is_blank() {
            self.i += 1;
        }
    }

    fn field_list(&mut self, out: &mut Vec<(Node, Range<usize>)>) {
        let start = self.i;
        let mut entries = Vec::new();
        while self.i < self.lines.len() {
            let line = self.lines[self.i].clone();
            let Some((name, value)) = field_marker(line.trimmed()) else {
                break;
            };
            self.i += 1;
            let mut value = value.trim().to_string();
            // Continuation lines are indented.
            while let Some(next) = self.lines.get(self.i) {
                if next.is_blank() || next.indent() == 0 {
                    break;
                }
                if !value.is_empty() {
                    value.push(' ');
                }
                value.push_str(next.trimmed());
                self.i += 1;
            }
            entries.push(Meta { key: name, value });
            // Continue with another field across blank lines.
            let mut j = self.i;
            while self.lines.get(j).is_some_and(L::is_blank) {
                j += 1;
            }
            match self.lines.get(j) {
                Some(l) if l.indent() == 0 && field_marker(l.trimmed()).is_some() => {
                    self.i = j;
                }
                _ => break,
            }
        }
        if !entries.is_empty() {
            out.push((Node::Frontmatter(entries), self.range_from(start)));
        }
    }

    // ---- lists ----

    #[allow(clippy::while_let_loop)]
    fn list(&mut self, out: &mut Vec<(Node, Range<usize>)>, ordered: bool) {
        let start = self.i;
        let mut items = Vec::new();
        let mut list_start: Option<u64> = None;
        loop {
            let Some(line) = self.cur().cloned() else { break };
            if line.indent() != 0 || line.is_blank() {
                break;
            }
            let t = line.trimmed();
            if is_transition(t) {
                break;
            }
            let marker = if ordered {
                enum_marker(t)
            } else {
                bullet_marker(t).map(|m| (m, None, false))
            };
            let Some((marker_len, value, ordered_item)) = marker else {
                break;
            };
            if ordered != ordered_item {
                break;
            }
            if value.is_some() && list_start.is_none() {
                list_start = value;
            }
            let rest = &t[marker_len..];
            let rest_trimmed = rest.trim_start();
            let skip = rest.len() - rest_trimmed.len();
            let content_col = marker_len + skip;
            let first = L {
                text: rest_trimmed.to_string(),
                start: line.start + line.trim_start_len() + content_col,
                end: line.end,
            };
            let first_blank = first.text.is_empty();
            self.i += 1;
            let collect_col = if first_blank {
                (marker_len + 1).max(1)
            } else {
                content_col
            };
            let mut region: Vec<L> = Vec::new();
            if !first_blank {
                region.push(first);
            }
            let mut rest_lines = self.take_region(collect_col);
            region.append(&mut rest_lines);
            let children = self.child_nodes(region);
            items.push(Item {
                task: None,
                children,
            });
            self.skip_single_blank();
        }
        if items.is_empty() {
            self.paragraph(out);
            return;
        }
        out.push((
            Node::List {
                start: if ordered { Some(list_start.unwrap_or(1)) } else { None },
                items,
            },
            self.range_from(start),
        ));
    }

    fn skip_single_blank(&mut self) {
        let mut j = self.i;
        while self.lines.get(j).is_some_and(L::is_blank) {
            j += 1;
        }
        if self.lines.get(j).is_some_and(|l| !l.is_blank() && l.indent() == 0) {
            self.i = j;
        }
    }

    fn option_list(&mut self, out: &mut Vec<(Node, Range<usize>)>) {
        let start = self.i;
        let mut rows = Vec::new();
        while self.i < self.lines.len() {
            let line = self.lines[self.i].clone();
            let t = line.trimmed();
            let Some((opt, desc)) = option_marker(t) else {
                break;
            };
            self.i += 1;
            let mut desc = desc.to_string();
            while let Some(next) = self.lines.get(self.i) {
                if next.is_blank() || next.indent() == 0 {
                    break;
                }
                if !desc.is_empty() {
                    desc.push(' ');
                }
                desc.push_str(next.trimmed());
                self.i += 1;
            }
            rows.push(vec![
                vec![Span {
                    text: opt,
                    style: Style {
                        code: true,
                        ..Default::default()
                    },
                    url: None,
                }],
                inline(&desc, self.ctx),
            ]);
            while self.i < self.lines.len() && self.lines[self.i].is_blank() {
                self.i += 1;
            }
        }
        out.push((
            Node::Table {
                aligns: vec![Align::Left, Align::Left],
                head: Vec::new(),
                rows,
            },
            self.range_from(start),
        ));
    }

    fn line_block(&mut self, out: &mut Vec<(Node, Range<usize>)>) {
        let start = self.i;
        let mut spans = Vec::new();
        let mut first = true;
        while self.i < self.lines.len() {
            let line = self.lines[self.i].clone();
            let t = line.trimmed();
            if !(t == "|" || t.starts_with("| ")) {
                break;
            }
            let depth = line.indent();
            let mut content = t[1..].trim_start_matches(' ').to_string();
            if depth > 0 {
                content = format!("{}{}", " ".repeat(depth), content);
            }
            if !first {
                emit(
                    &mut spans,
                    "\n",
                    Style::default(),
                    None,
                );
            }
            first = false;
            spans.extend(inline(&content, self.ctx));
            self.i += 1;
        }
        out.push((Node::Para(spans), self.range_from(start)));
    }

    fn doctest(&mut self, out: &mut Vec<(Node, Range<usize>)>) {
        let start = self.i;
        let mut text = String::new();
        while self.i < self.lines.len() {
            let line = &self.lines[self.i];
            if line.is_blank() {
                break;
            }
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&line.text);
            self.i += 1;
        }
        out.push((
            Node::Code {
                lang: "python".into(),
                text,
            },
            self.range_from(start),
        ));
    }

    // ---- paragraphs and literals ----

    fn paragraph(&mut self, out: &mut Vec<(Node, Range<usize>)>) {
        let start = self.i;
        let mut parts: Vec<String> = Vec::new();
        while self.i < self.lines.len() {
            let line = &self.lines[self.i];
            if line.is_blank() {
                break;
            }
            // A nested block that follows without a blank line has already
            // been handled by the dispatcher; continuation lines must not
            // start a new construct.
            parts.push(line.trimmed().to_string());
            self.i += 1;
        }
        let mut text = parts.join(" ");
        let mut literal = false;
        if let Some(stripped) = text.strip_suffix("::") {
            literal = true;
            let before = stripped.trim_end();
            text = if stripped.len() != before.len() {
                before.to_string()
            } else {
                format!("{before}:")
            };
        }
        let spans = inline(&text, self.ctx);
        if !spans.is_empty() {
            out.push((Node::Para(spans), self.range_from(start)));
        }
        if !literal {
            return;
        }
        // Literal block: blank line(s) then an indented region.
        let save = self.i;
        while self.i < self.lines.len() && self.lines[self.i].is_blank() {
            self.i += 1;
        }
        let Some(lit_ind) = self.lines.get(self.i).map(L::indent).filter(|i| *i > 0) else {
            self.i = save;
            return;
        };
        let lit_start = self.i;
        let lines = self.take_region(lit_ind);
        let text = lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        out.push((
            Node::Code {
                lang: String::new(),
                text,
            },
            self.range_from(lit_start),
        ));
    }

    // ---- tables ----

    fn grid_table(&mut self, out: &mut Vec<(Node, Range<usize>)>) {
        let start = self.i;
        let mut region = Vec::new();
        while let Some(line) = self.lines.get(self.i) {
            let t = line.trimmed();
            if !(t.starts_with('+') || t.starts_with('|')) {
                break;
            }
            region.push(line.clone());
            self.i += 1;
        }
        if let Some((head, rows)) = parse_grid_table(&region, self.ctx) {
            out.push((
                Node::Table {
                    aligns: vec![Align::Left; head.len().max(rows.iter().map(Vec::len).max().unwrap_or(0))],
                    head,
                    rows,
                },
                self.range_from(start),
            ));
        }
    }

    fn simple_table(&mut self, out: &mut Vec<(Node, Range<usize>)>) {
        let start = self.i;
        let mut region = Vec::new();
        while let Some(line) = self.lines.get(self.i) {
            if line.is_blank() {
                break;
            }
            let border = is_simple_border(line.trimmed());
            region.push(line.clone());
            self.i += 1;
            if border {
                // A border followed by another row is the header separator;
                // one followed by anything else closes the table.
                let more = self
                    .lines
                    .get(self.i)
                    .is_some_and(|n| !n.is_blank() && !is_simple_border(n.trimmed()));
                if !more {
                    break;
                }
            }
        }
        if let Some((head, rows)) = parse_simple_table(&region, self.ctx) {
            out.push((
                Node::Table {
                    aligns: vec![Align::Left; head.len().max(rows.iter().map(Vec::len).max().unwrap_or(0))],
                    head,
                    rows,
                },
                self.range_from(start),
            ));
        }
    }
}

// ---- directive/table helpers ----

fn split_options(raw: Vec<L>) -> (HashMap<String, String>, Vec<L>) {
    let mut options = HashMap::new();
    let mut i = 0;
    while i < raw.len() && raw[i].is_blank() {
        i += 1;
    }
    while i < raw.len() {
        let t = raw[i].trimmed();
        let Some((key, value)) = option_field(t) else {
            break;
        };
        options.insert(key, value);
        i += 1;
    }
    while i < raw.len() && raw[i].is_blank() {
        i += 1;
    }
    (options, raw[i..].to_vec())
}

fn option_field(t: &str) -> Option<(String, String)> {
    let rest = t.strip_prefix(':')?;
    let (key, value) = rest.split_once(':')?;
    let key = key.trim();
    if key.is_empty() || key.contains(' ') {
        return None;
    }
    Some((key.to_ascii_lowercase(), value.trim().to_string()))
}

fn dedent_lines(lines: Vec<L>, _base: usize) -> Vec<L> {
    let min = lines
        .iter()
        .filter(|l| !l.is_blank())
        .map(L::indent)
        .min()
        .unwrap_or(0);
    lines.into_iter().map(|l| dedent(l, min)).collect()
}

fn alert_for(name: &str) -> Option<Alert> {
    Some(match name {
        "note" | "seealso" => Alert::Note,
        "tip" | "hint" => Alert::Tip,
        "important" | "attention" => Alert::Important,
        "warning" | "error" => Alert::Warning,
        "caution" | "danger" => Alert::Caution,
        _ => return None,
    })
}

fn footnote_label(rest: &str) -> Option<(String, String)> {
    let rest = rest.strip_prefix('[')?;
    let (label, after) = rest.split_once(']')?;
    if label.is_empty() {
        return None;
    }
    Some((label.to_string(), after.trim().to_string()))
}

fn parse_directive(rest: &str) -> Option<(String, String)> {
    let (name, args) = rest.split_once("::")?;
    let name = name.trim();
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '+'))
    {
        return None;
    }
    Some((name.to_string(), args.trim().to_string()))
}

fn is_transition(t: &str) -> bool {
    let mut chars = t.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    t.chars().count() >= 4
        && chars.all(|c| c == first)
        && !first.is_alphanumeric()
        && !first.is_whitespace()
}

fn adornment(t: &str) -> Option<char> {
    let mut chars = t.chars();
    let first = chars.next()?;
    if !"=-`:'\"~^_*+#<>.".contains(first) {
        return None;
    }
    if chars.all(|c| c == first) && t.chars().count() >= 2 {
        Some(first)
    } else {
        None
    }
}

fn is_grid_border(t: &str) -> bool {
    t.starts_with('+')
        && t.len() > 2
        && t.chars()
            .all(|c| matches!(c, '+' | '-' | '=' | ' '))
        && t.contains(['-', '='])
}

fn is_simple_border(t: &str) -> bool {
    let mut runs = 0;
    let mut in_run = false;
    for c in t.chars() {
        match c {
            '=' => {
                if !in_run {
                    runs += 1;
                    in_run = true;
                }
            }
            ' ' => in_run = false,
            _ => return false,
        }
    }
    runs >= 2
}

fn bullet_marker(t: &str) -> Option<usize> {
    let mut chars = t.char_indices();
    let (_, c) = chars.next()?;
    if !matches!(c, '*' | '+' | '-' | '•' | '‣' | '⁃') {
        return None;
    }
    let next = chars.next();
    match next {
        Some((i, ' ')) => Some(i),
        Some((i, '\t')) => Some(i),
        None => Some(c.len_utf8()),
        _ => None,
    }
}

fn enum_marker(t: &str) -> Option<(usize, Option<u64>, bool)> {
    // (marker length, numeric start, is ordered)
    let (token_end, token) = if let Some(rest) = t.strip_prefix('(') {
        let end = rest.find(')')?;
        (end + 2, &t[1..1 + end])
    } else {
        let end = t.find(['.', ')'])?;
        (end + 1, &t[..end])
    };
    let sep = t[token_end - 1..].chars().next()?;
    if sep != '.' && sep != ')' {
        return None;
    }
    let after = &t[token_end..];
    if !(after.is_empty() || after.starts_with(' ') || after.starts_with('\t')) {
        return None;
    }
    let value = if token == "#" {
        1
    } else if !token.is_empty() && token.chars().all(|c| c.is_ascii_digit()) {
        token.parse().ok()?
    } else if token.chars().count() == 1 {
        let c = token.chars().next()?;
        if c.is_ascii_alphabetic() {
            (c.to_ascii_lowercase() as u64) - ('a' as u64) + 1
        } else {
            return None;
        }
    } else {
        roman(token)?
    };
    Some((token_end, Some(value), true))
}

fn roman(token: &str) -> Option<u64> {
    let mut total = 0u64;
    let mut prev = 0u64;
    for c in token.to_ascii_lowercase().chars().rev() {
        let v = match c {
            'i' => 1,
            'v' => 5,
            'x' => 10,
            'l' => 50,
            'c' => 100,
            'd' => 500,
            'm' => 1000,
            _ => return None,
        };
        if v < prev {
            total -= v;
        } else {
            total += v;
            prev = v;
        }
    }
    (total > 0).then_some(total)
}

fn field_marker(t: &str) -> Option<(String, String)> {
    let rest = t.strip_prefix(':')?;
    let (name, _) = rest.split_once(':')?;
    if name.is_empty() || name.contains(' ') {
        return None;
    }
    let after = &rest[name.len() + 1..];
    // `:code:`text`` is an inline role, not a field.
    if !(after.is_empty() || after.starts_with([' ', '\t'])) {
        return None;
    }
    Some((name.to_string(), after.trim().to_string()))
}

fn option_marker(t: &str) -> Option<(String, String)> {
    // `-a, --all  description`, `--out=FILE`, `/V`, `+x`.
    let start = t.chars().next()?;
    if !matches!(start, '-' | '/' | '+') {
        return None;
    }
    let first = t.split_whitespace().next()?;
    if first.len() < 2 {
        return None;
    }
    if start == '-' && first == "--" {
        return None;
    }
    let rest = &t[first.len()..];
    let sep = rest.find("  ")?;
    let desc = rest[sep..].trim_start();
    Some((t[..first.len()].to_string(), desc.to_string()))
}

// ---- tables ----

type Rows = Vec<Vec<Vec<Span>>>;

fn parse_grid_table(lines: &[L], ctx: &Ctx) -> Option<(Vec<Vec<Span>>, Rows)> {
    let border = lines.first()?.text.clone();
    let bounds: Vec<usize> = border
        .char_indices()
        .filter(|(_, c)| *c == '+')
        .map(|(i, _)| i)
        .collect();
    if bounds.len() < 2 {
        return None;
    }
    let mut raw: Vec<Vec<String>> = Vec::new();
    let mut header_at: Option<usize> = None;
    let mut current: Option<Vec<Vec<String>>> = None;
    for line in lines {
        let t = line.text.trim_end();
        if t.starts_with('+') {
            if let Some(cells) = current.take() {
                raw.push(
                    cells
                        .into_iter()
                        .map(|c| c.join(" ").trim().to_string())
                        .collect(),
                );
            }
            if t.contains('=') && header_at.is_none() {
                header_at = Some(raw.len());
            }
        } else if t.starts_with('|') {
            let cells = split_grid_row(line.text.as_str(), &bounds);
            match &mut current {
                Some(acc) => {
                    for (i, c) in cells.into_iter().enumerate() {
                        if i < acc.len() {
                            acc[i].push(c);
                        }
                    }
                }
                None => {
                    current = Some(cells.into_iter().map(|c| vec![c]).collect());
                }
            }
        }
    }
    if let Some(cells) = current.take() {
        raw.push(
            cells
                .into_iter()
                .map(|c| c.join(" ").trim().to_string())
                .collect(),
        );
    }
    if raw.is_empty() {
        return None;
    }
    let split = header_at.unwrap_or(0).min(raw.len());
    let head = if split > 0 {
        raw[0].iter().map(|c| inline(c, ctx)).collect()
    } else {
        Vec::new()
    };
    let body: Vec<Vec<Vec<Span>>> = raw
        .iter()
        .skip(if split > 0 { 1 } else { 0 })
        .map(|row| row.iter().map(|c| inline(c, ctx)).collect())
        .collect();
    Some((head, body))
}

/// Slice a table row at display-column ranges. Grid/simple table borders are
/// ASCII, so their byte offsets are display columns, but cell content can be
/// CJK (two columns per character) — byte slicing would drift.
fn split_columns(line: &str, ranges: &[(usize, usize)]) -> Vec<String> {
    use unicode_width::UnicodeWidthChar;
    let mut out = vec![String::new(); ranges.len()];
    let mut col = 0usize;
    for ch in line.chars() {
        let cw = ch.width().unwrap_or(0);
        for (i, (start, end)) in ranges.iter().enumerate() {
            if col >= *start && col < *end {
                out[i].push(ch);
            }
        }
        col += cw;
    }
    out.into_iter().map(|s| s.trim().to_string()).collect()
}

fn split_grid_row(line: &str, bounds: &[usize]) -> Vec<String> {
    let ranges: Vec<(usize, usize)> = bounds
        .windows(2)
        .map(|p| (p[0] + 1, p[1]))
        .collect();
    split_columns(line, &ranges)
}

fn parse_simple_table(lines: &[L], ctx: &Ctx) -> Option<(Vec<Vec<Span>>, Rows)> {
    let border = lines.first()?.text.clone();
    let bounds: Vec<(usize, usize)> = {
        let mut out = Vec::new();
        let mut start = None;
        for (i, c) in border.char_indices() {
            match (c, start) {
                ('=', None) => start = Some(i),
                (' ', Some(s)) => {
                    out.push((s, i));
                    start = None;
                }
                _ => {}
            }
        }
        if let Some(s) = start {
            out.push((s, border.len()));
        }
        out
    };
    if bounds.len() < 2 {
        return None;
    }
    let mut raw: Vec<(bool, Vec<String>)> = Vec::new();
    for line in lines.iter().skip(1) {
        let t = line.text.trim_end();
        if t.chars().all(|c| c == '=' || c == ' ') {
            raw.push((true, Vec::new()));
            continue;
        }
        let cells = split_columns(t, &bounds);
        raw.push((false, cells));
    }
    // The first separator that still has a data row after it is the header
    // boundary; a trailing one is just the table's bottom rule.
    let header_sep = raw
        .iter()
        .enumerate()
        .find(|(i, (sep, _))| *sep && raw[i + 1..].iter().any(|(s, _)| !*s))
        .map(|(i, _)| i);
    let mut head: Vec<Vec<Span>> = Vec::new();
    let mut body: Vec<Vec<Vec<Span>>> = Vec::new();
    for (i, (sep, row)) in raw.into_iter().enumerate() {
        if sep {
            continue;
        }
        if header_sep.is_some_and(|h| i < h) {
            if head.is_empty() {
                head = row.iter().map(|c| inline(c, ctx)).collect();
            }
        } else {
            body.push(row.iter().map(|c| inline(c, ctx)).collect());
        }
    }
    Some((head, body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc::plain;

    fn nodes(src: &str) -> Vec<Node> {
        parse(src).blocks.into_iter().map(|b| b.node).collect()
    }

    fn para_text(n: &Node) -> String {
        match n {
            Node::Para(s) => plain(s),
            Node::Heading { spans, .. } => plain(spans),
            other => format!("{other:?}"),
        }
    }

    #[test]
    fn sections_get_levels_and_anchors() {
        let d = parse("Title\n=====\n\nSection\n-------\n\nSub\n~~~\n");
        let h: Vec<(u8, String)> = d
            .blocks
            .iter()
            .filter_map(|b| match &b.node {
                Node::Heading { level, anchor, .. } => Some((*level, anchor.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(h, vec![(1, "title".into()), (2, "section".into()), (3, "sub".into())]);
    }

    #[test]
    fn inline_markup_and_links() {
        let n = nodes("Some **bold**, *italic*, ``code`` and `link <https://x>`_ plus `other`_.\n");
        let Node::Para(spans) = &n[0] else { panic!("{n:?}") };
        assert_eq!(plain(spans), "Some bold, italic, code and link plus other.");
        assert!(spans.iter().any(|s| s.style.bold && s.text == "bold"));
        assert!(spans.iter().any(|s| s.style.italic && s.text == "italic"));
        assert!(spans.iter().any(|s| s.style.code && s.text == "code"));
        assert!(spans
            .iter()
            .any(|s| s.url.as_deref() == Some("https://x") && s.text == "link"));
    }

    #[test]
    fn math_directive_and_role() {
        let n = nodes(
            "Math block:\n\n.. math::\n\n   \\frac{a}{b} \\le \\sqrt{c}\n\nInline :math:`\\alpha^2` ends.\n",
        );
        assert!(
            n.iter()
                .any(|x| matches!(x, Node::Math { tex } if tex.contains("\\frac{a}{b}"))),
            "{n:?}"
        );
        let text = n.iter().map(para_text).collect::<Vec<_>>().join("\n");
        // The role content is LaTeX: `\alpha^2` becomes a Greek superscript,
        // and the leading backslash is not an reST escape.
        assert!(text.contains("α²"), "{text}");
    }

    #[test]
    fn bullet_and_enumerated_lists_nest() {
        let n = nodes("- one\n- two\n\n  - nested\n\n1. first\n2. second\n");
        match &n[0] {
            Node::List { start: None, items } => {
                assert_eq!(items.len(), 2);
                assert!(matches!(items[1].children.last(), Some(Node::List { .. })));
            }
            other => panic!("{other:?}"),
        }
        match &n[1] {
            Node::List { start: Some(1), items } => assert_eq!(items.len(), 2),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn definition_and_field_lists() {
        let n = nodes("Author\n    Ada Lovelace\n\n:Version: 1.0\n:Author: Ada\n");
        match &n[0] {
            Node::Definition { term, body } => {
                assert_eq!(plain(term), "Author");
                assert_eq!(para_text(&body[0]), "Ada Lovelace");
            }
            other => panic!("{other:?}"),
        }
        match &n[1] {
            Node::Frontmatter(entries) => {
                assert_eq!(entries[0].key, "Version");
                assert_eq!(entries[1].value, "Ada");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn literal_and_code_blocks() {
        let n = nodes("Example::\n\n    literal **text**\n\n.. code-block:: rust\n\n    fn main() {}\n");
        assert_eq!(para_text(&n[0]), "Example:");
        assert!(matches!(&n[1], Node::Code { lang, text } if lang.is_empty() && text.contains("literal **text**")));
        assert!(matches!(&n[2], Node::Code { lang, text } if lang == "rust" && text.contains("fn main")));
    }

    #[test]
    fn quotes_admonitions_and_doctests() {
        let n = nodes(">>> 1 + 1\n2\n\n    quoted\n    -- Ada\n\n.. note::\n\n    Careful.\n");
        assert!(matches!(&n[0], Node::Code { lang, .. } if lang == "python"));
        match &n[1] {
            Node::Quote { alert: None, children } => {
                assert_eq!(para_text(&children[0]), "quoted");
                assert!(plain(match &children[1] { Node::Para(s) => s, _ => panic!() }).contains("Ada"));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            &n[2],
            Node::Quote {
                alert: Some(Alert::Note),
                ..
            }
        ));
    }

    #[test]
    fn grid_and_simple_tables() {
        let grid = "+------+------+\n| A    | B    |\n+======+======+\n| 1    | 2    |\n+------+------+\n";
        match &nodes(grid)[0] {
            Node::Table { head, rows, .. } => {
                assert_eq!(plain(&head[0]), "A");
                assert_eq!(plain(&head[1]), "B");
                assert_eq!(plain(&rows[0][1]), "2");
            }
            other => panic!("{other:?}"),
        }
        let simple = "=====  =====\nA      B\n=====  =====\n1      2\n=====  =====\n";
        match &nodes(simple)[0] {
            Node::Table { head, rows, .. } => {
                assert_eq!(plain(&head[0]), "A");
                assert_eq!(plain(&rows[0][0]), "1");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn images_figures_and_raw_html() {
        let n = nodes(
            ".. image:: pic.png\n   :alt: shot\n\n.. figure:: fig.svg\n\n   A caption\n\n.. raw:: html\n\n   <p>hi <b>there</b></p>\n",
        );
        assert!(matches!(&n[0], Node::Image { url } if url == "pic.png"));
        assert!(matches!(&n[1], Node::Image { url } if url == "fig.svg"));
        assert_eq!(para_text(&n[2]), "A caption");
        match &n[3] {
            Node::Para(spans) => assert_eq!(plain(spans), "hi there"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn internal_references_resolve_to_heading_anchors() {
        let d = parse("RST 渲染测试\n=============\n\n见 `RST 渲染测试`_.\n");
        let Node::Para(spans) = &d.blocks[1].node else {
            panic!("{:?}", d.blocks[1].node)
        };
        assert!(spans
            .iter()
            .any(|s| s.url.as_deref() == Some("#rst-渲染测试")));
    }

    #[test]
    fn internal_targets_and_anonymous_refs() {
        let src = ".. _label:\n\nSection\n=======\n\nSee `label`_.\n\n.. __: https://anon\n\n`target`__\n";
        let d = parse(src);
        let links: Vec<(String, String)> = d
            .blocks
            .iter()
            .filter_map(|b| match &b.node {
                Node::Para(spans) => spans
                    .iter()
                    .find(|s| s.url.is_some())
                    .map(|s| (s.text.clone(), s.url.clone().unwrap())),
                _ => None,
            })
            .collect();
        assert_eq!(
            links,
            vec![
                ("label".to_string(), "#section".to_string()),
                ("target".to_string(), "https://anon".to_string()),
            ]
        );
    }

    #[test]
    fn a_paragraph_can_start_with_an_inline_role() {
        let n = nodes(":code:`x` is literal, not a field.\n");
        assert!(
            matches!(&n[0], Node::Para(spans) if spans.iter().any(|s| s.style.code && s.text == "x")),
            "{n:?}"
        );
    }

    #[test]
    fn targets_and_substitutions_resolve() {
        let src = ".. _site: https://example.com\n\n.. |name| replace:: World\n\nHello |name| and `site`_.\n";
        let n = nodes(src);
        let Node::Para(spans) = n.last().unwrap() else { panic!("{n:?}") };
        assert_eq!(plain(spans), "Hello World and site.");
        assert!(spans
            .iter()
            .any(|s| s.url.as_deref() == Some("https://example.com")));
    }

    #[test]
    fn directives_give_derived_blocks_distinct_ranges() {
        let src = ".. figure:: a.png\n\n   caption here\n\n.. raw:: html\n\n   <p>one</p><p>two</p>\n";
        let d = parse(src);
        assert!(matches!(&d.blocks[0].node, Node::Image { url } if url == "a.png"));
        assert_eq!(para_text(&d.blocks[1].node), "caption here");
        assert_eq!(para_text(&d.blocks[2].node), "one");
        assert_eq!(para_text(&d.blocks[3].node), "two");
        for b in &d.blocks {
            assert_eq!(xxh3_64(src[b.src.clone()].as_bytes()), b.hash);
        }
        let hashes: HashSet<u64> = d.blocks.iter().map(|b| b.hash).collect();
        assert_eq!(hashes.len(), d.blocks.len(), "duplicate block hashes");
    }

    #[test]
    fn every_block_hash_matches_its_source_range() {
        let src = "Title\n=====\n\nPara **bold**.\n\n- item\n\n.. note::\n\n   body\n\n=====  =====\nA      B\n=====  =====\n1      2\n=====  =====\n";
        let d = parse(src);
        assert!(!d.blocks.is_empty());
        for b in &d.blocks {
            assert!(b.src.start <= b.src.end);
            assert_eq!(xxh3_64(src[b.src.clone()].as_bytes()), b.hash);
        }
    }
}
