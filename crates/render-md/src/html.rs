//! A deliberately small HTML reader for raw HTML in Markdown.
//!
//! Markdown files routinely embed HTML that a cell grid cannot express well:
//! centered image tables, badges, `<picture>` wrappers, styled captions. This
//! module tokenises that HTML (no HTML5 tree fixing, no CSS) and converts the
//! useful subset into the same [`Node`]s the Markdown parser produces:
//!
//! - headings, paragraphs, lists, block quotes, rules, `pre`/`code`
//! - `b`/`strong`, `i`/`em`, `s`/`del`, inline `code`, `br`
//! - `a href` links (resolved later against the document) and `img src`
//! - tables: text-only tables become a real `Node::Table`; tables with images
//!   or block content are flattened cell by cell so those images still show up
//!
//! Unknown elements are transparent (their children are kept); `script`,
//! `style`, `svg` and comments are dropped. Every produced node carries the
//! source range it came from, so block hashes and editor line sync keep
//! working.

use crate::doc::{dedupe, plain, slugify, Align, Item, Node, Span, Style};
use std::collections::HashSet;
use std::ops::Range;

/// One lexed tag or run of text.
pub(crate) enum Token {
    Start {
        name: String,
        attrs: Vec<(String, String)>,
        self_closing: bool,
        start: usize,
        end: usize,
    },
    End {
        name: String,
        end: usize,
    },
    Text {
        text: String,
        start: usize,
        end: usize,
    },
}

/// Attributes are matched case-insensitively.
pub(crate) fn attr<'a>(attrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Lex an HTML fragment into tags and text. Comments, doctypes and the
/// contents of `script`/`style`/`svg`/`math` are dropped.
pub(crate) fn tokens(html: &str) -> Vec<Token> {
    let b = html.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'<' {
            let start = i;
            while i < b.len() && b[i] != b'<' {
                i += 1;
            }
            push_text_token(&mut out, &html[start..i], start, i);
            continue;
        }
        if html[i..].starts_with("<!--") {
            i = find(&html[i + 4..], "-->").map_or(b.len(), |p| i + 4 + p + 3);
            continue;
        }
        if html[i..].starts_with("<![CDATA[") {
            i = find(&html[i + 9..], "]]>").map_or(b.len(), |p| i + 9 + p + 3);
            continue;
        }
        if html[i..].starts_with("<!") || html[i..].starts_with("<?") {
            i = find(&html[i..], ">").map_or(b.len(), |p| i + p + 1);
            continue;
        }
        // A bare `<` that does not start a tag is text.
        let next = b.get(i + 1).copied().unwrap_or(b' ');
        if !next.is_ascii_alphabetic() && next != b'/' {
            push_text_token(&mut out, "<", i, i + 1);
            i += 1;
            continue;
        }
        let Some(tag) = parse_tag(html, i) else {
            push_text_token(&mut out, "<", i, i + 1);
            i += 1;
            continue;
        };
        i = tag.end;
        match tag.kind {
            TagKind::Start {
                name,
                self_closing,
            } => {
                out.push(Token::Start {
                    attrs: tag.attrs,
                    name: name.clone(),
                    self_closing,
                    start: tag.start,
                    end: tag.end,
                });
                // Raw-text elements: keep the pair, drop the payload.
                if !self_closing && is_raw_text(&name) {
                    if let Some((_, end_end)) = find_raw_end(html, i, &name) {
                        out.push(Token::End {
                            name,
                            end: end_end,
                        });
                        i = end_end;
                    }
                }
            }
            TagKind::End { name } => out.push(Token::End {
                name,
                end: tag.end,
            }),
        }
    }
    out
}

fn push_text_token(out: &mut Vec<Token>, raw: &str, start: usize, end: usize) {
    let text = decode_entities(raw);
    if !text.is_empty() {
        out.push(Token::Text { text, start, end });
    }
}

/// Parse the raw HTML block into renderable blocks with source ranges
/// relative to `html`.
pub fn parse(html: &str, anchors: &mut HashSet<String>) -> Vec<(Range<usize>, Node)> {
    let dom = build(html);
    let mut out = Vec::new();
    walk_children(&dom, &Ctx::default(), &mut out, anchors);
    out
}

// ---- tree ----

enum Dom {
    Elem(Elem),
    Text { text: String, range: Range<usize> },
}

impl Dom {
    fn range(&self) -> &Range<usize> {
        match self {
            Dom::Elem(e) => &e.range,
            Dom::Text { range, .. } => range,
        }
    }
}

struct Elem {
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<Dom>,
    range: Range<usize>,
}

fn build(html: &str) -> Vec<Dom> {
    struct Open {
        elem: Elem,
    }
    let mut stack: Vec<Open> = Vec::new();
    let mut root: Vec<Dom> = Vec::new();

    fn current<'a>(stack: &'a mut [Open], root: &'a mut Vec<Dom>) -> &'a mut Vec<Dom> {
        match stack.last_mut() {
            Some(open) => &mut open.elem.children,
            None => root,
        }
    }
    fn close(stack: &mut Vec<Open>, root: &mut Vec<Dom>, name: &str, end: usize) {
        let Some(pos) = stack.iter().rposition(|o| o.elem.name == name) else {
            return;
        };
        while stack.len() > pos {
            let Open { mut elem } = stack.pop().unwrap();
            elem.range.end = elem.range.end.max(end);
            current(stack, root).push(Dom::Elem(elem));
        }
    }

    for tok in tokens(html) {
        match tok {
            Token::Text { text, start, end } => {
                if text.trim().is_empty() && stack.is_empty() {
                    continue;
                }
                current(&mut stack, &mut root).push(Dom::Text {
                    text,
                    range: start..end,
                });
            }
            Token::Start {
                name,
                attrs,
                self_closing,
                start,
                end,
            } => {
                let elem = Elem {
                    name: name.clone(),
                    attrs,
                    children: Vec::new(),
                    range: start..end,
                };
                if self_closing || is_void(&name) {
                    current(&mut stack, &mut root).push(Dom::Elem(elem));
                } else {
                    stack.push(Open { elem });
                }
            }
            Token::End { name, end, .. } => close(&mut stack, &mut root, &name, end),
        }
    }
    // Tolerate unclosed elements (truncated docs, the classic missing
    // `</table>`): close them at the end of the last child.
    while let Some(Open { mut elem }) = stack.pop() {
        let end = elem.children.last().map_or(elem.range.end, |d| d.range().end);
        elem.range.end = elem.range.end.max(end);
        current(&mut stack, &mut root).push(Dom::Elem(elem));
    }
    root
}

// ---- conversion ----

#[derive(Clone, Default)]
struct Ctx {
    bold: bool,
    italic: bool,
    strike: bool,
    code: bool,
    link: Option<String>,
}

fn push_range(range: &mut Option<Range<usize>>, add: &Range<usize>) {
    if add.end <= add.start {
        return;
    }
    *range = Some(match range.take() {
        Some(r) => r.start.min(add.start)..r.end.max(add.end),
        None => add.clone(),
    });
}

fn walk_children(
    children: &[Dom],
    ctx: &Ctx,
    out: &mut Vec<(Range<usize>, Node)>,
    anchors: &mut HashSet<String>,
) {
    let mut inline = Vec::new();
    let mut range: Option<Range<usize>> = None;
    for child in children {
        match child {
            Dom::Text { text, .. } => push_text(&mut inline, text, ctx),
            Dom::Elem(e) if is_block(&e.name) => {
                flush(&mut inline, &mut range, out);
                block(e, ctx, out, anchors);
                continue;
            }
            Dom::Elem(e) => inline_elem(e, ctx, &mut inline, &mut range, out),
        }
        push_range(&mut range, child.range());
    }
    flush(&mut inline, &mut range, out);
}

fn inline_children(
    children: &[Dom],
    ctx: &Ctx,
    inline: &mut Vec<Span>,
    out: &mut Vec<(Range<usize>, Node)>,
) {
    let mut ignored = None;
    for child in children {
        match child {
            Dom::Text { text, .. } => push_text(inline, text, ctx),
            Dom::Elem(e) => inline_elem(e, ctx, inline, &mut ignored, out),
        }
    }
}

fn inline_elem(
    e: &Elem,
    ctx: &Ctx,
    inline: &mut Vec<Span>,
    range: &mut Option<Range<usize>>,
    out: &mut Vec<(Range<usize>, Node)>,
) {
    match e.name.as_str() {
        "br" => push_span(
            inline,
            "\n".into(),
            Style::default(),
            ctx.link.clone(),
        ),
        "img" => {
            let Some(src) = attr(&e.attrs, "src").filter(|s| !s.is_empty()) else {
                return;
            };
            if inline.iter().all(|s| s.text.trim().is_empty()) {
                inline.clear();
                out.push((e.range.clone(), Node::Image { url: src.to_string() }));
            } else {
                let alt = attr(&e.attrs, "alt").unwrap_or("");
                let label = if alt.trim().is_empty() { src } else { alt };
                push_span(
                    inline,
                    format!("[image: {}]", label.trim()),
                    Style {
                        italic: true,
                        ..Default::default()
                    },
                    ctx.link.clone(),
                );
            }
        }
        name => {
            let mut inner = ctx.clone();
            match name {
                "b" | "strong" => inner.bold = true,
                "i" | "em" | "cite" | "var" | "dfn" => inner.italic = true,
                "s" | "del" | "strike" => inner.strike = true,
                "code" | "kbd" | "samp" | "tt" => inner.code = true,
                "a" => {
                    if let Some(href) = attr(&e.attrs, "href").filter(|h| !h.is_empty()) {
                        inner.link = Some(href.to_string());
                    }
                }
                _ => {}
            }
            inline_children(&e.children, &inner, inline, out);
        }
    }
    push_range(range, &e.range);
}

fn block(
    e: &Elem,
    ctx: &Ctx,
    out: &mut Vec<(Range<usize>, Node)>,
    anchors: &mut HashSet<String>,
) {
    match e.name.as_str() {
        "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
            let mut inline = Vec::new();
            inline_children(&e.children, ctx, &mut inline, out);
            trim(&mut inline);
            if inline.is_empty() {
                return;
            }
            let level = e.name[1..].parse::<u8>().unwrap_or(6);
            let slug = slugify(&plain(&inline));
            let slug = if slug.is_empty() {
                "section".to_string()
            } else {
                slug
            };
            let anchor = dedupe(slug, anchors);
            out.push((
                e.range.clone(),
                Node::Heading {
                    level,
                    anchor,
                    spans: inline,
                },
            ));
        }
        "hr" => out.push((e.range.clone(), Node::Rule)),
        "pre" => {
            let text = raw_text(e);
            out.push((
                e.range.clone(),
                Node::Code {
                    lang: pre_lang(e),
                    text: text.trim_end().to_string(),
                },
            ));
        }
        "ul" | "ol" => {
            let start = if e.name == "ol" {
                attr(&e.attrs, "start").and_then(|s| s.trim().parse().ok())
            } else {
                None
            };
            let items: Vec<Item> = e
                .children
                .iter()
                .filter_map(|c| match c {
                    Dom::Elem(li) if li.name == "li" => Some(li),
                    _ => None,
                })
                .map(|li| Item {
                    task: None,
                    children: block_children(&li.children, ctx, anchors),
                })
                .collect();
            if items.is_empty() {
                walk_children(&e.children, ctx, out, anchors);
            } else {
                out.push((e.range.clone(), Node::List { start, items }));
            }
        }
        "blockquote" => out.push((
            e.range.clone(),
            Node::Quote {
                alert: None,
                children: block_children(&e.children, ctx, anchors),
            },
        )),
        "table" => table(e, ctx, out, anchors),
        _ => walk_children(&e.children, ctx, out, anchors),
    }
}

fn block_children(
    children: &[Dom],
    ctx: &Ctx,
    anchors: &mut HashSet<String>,
) -> Vec<Node> {
    let mut out = Vec::new();
    walk_children(children, ctx, &mut out, anchors);
    out.into_iter().map(|(_, n)| n).collect()
}

fn table(
    e: &Elem,
    ctx: &Ctx,
    out: &mut Vec<(Range<usize>, Node)>,
    anchors: &mut HashSet<String>,
) {
    let mut rows: Vec<(bool, Vec<&Elem>)> = Vec::new();
    collect_rows(&e.children, &mut rows);
    if rows.is_empty() {
        walk_children(&e.children, ctx, out, anchors);
        return;
    }
    let simple = rows.iter().all(|(_, cells)| {
        cells.iter().all(|c| {
            inline_only(c)
                && attr(&c.attrs, "colspan").is_none()
                && attr(&c.attrs, "rowspan").is_none()
        })
    });
    if !simple {
        // Images and block content cannot live in a text table: emit each
        // cell as its own block, in row order.
        for (_, cells) in rows {
            for cell in cells {
                walk_children(&cell.children, ctx, out, anchors);
            }
        }
        return;
    }

    let ncols = rows.iter().map(|(_, cells)| cells.len()).max().unwrap_or(0);
    let mut aligns = vec![Align::Left; ncols];
    for (_, cells) in &rows {
        for (i, cell) in cells.iter().enumerate() {
            if let Some(a) = cell_align(cell) {
                if i < aligns.len() {
                    aligns[i] = a;
                }
            }
        }
    }
    let mut head: Vec<Vec<Span>> = Vec::new();
    let mut body: Vec<Vec<Vec<Span>>> = Vec::new();
    for (is_head, cells) in rows {
        if is_head && head.is_empty() {
            head = cells.iter().map(|c| cell_spans(c, ctx)).collect();
        } else {
            body.push(cells.iter().map(|c| cell_spans(c, ctx)).collect());
        }
    }
    out.push((
        e.range.clone(),
        Node::Table {
            aligns,
            head,
            rows: body,
        },
    ));
}

fn collect_rows<'a>(children: &'a [Dom], rows: &mut Vec<(bool, Vec<&'a Elem>)>) {
    for child in children {
        let Dom::Elem(e) = child else { continue };
        match e.name.as_str() {
            "tr" => {
                let cells: Vec<&Elem> = e
                    .children
                    .iter()
                    .filter_map(|c| match c {
                        Dom::Elem(cell) if cell.name == "td" || cell.name == "th" => Some(cell),
                        _ => None,
                    })
                    .collect();
                if !cells.is_empty() {
                    let is_head = cells.iter().all(|c| c.name == "th");
                    rows.push((is_head, cells));
                }
            }
            "thead" | "tbody" | "tfoot" => collect_rows(&e.children, rows),
            _ => {}
        }
    }
}

fn cell_spans(cell: &Elem, ctx: &Ctx) -> Vec<Span> {
    let mut inline = Vec::new();
    let mut ignored = Vec::new();
    inline_children(&cell.children, ctx, &mut inline, &mut ignored);
    trim(&mut inline);
    inline
}

fn cell_align(cell: &Elem) -> Option<Align> {
    if let Some(a) = attr(&cell.attrs, "align") {
        return parse_align(a);
    }
    let style = attr(&cell.attrs, "style")?;
    for part in style.split(';') {
        if let Some((key, value)) = part.split_once(':') {
            if key.trim().eq_ignore_ascii_case("text-align") {
                return parse_align(value);
            }
        }
    }
    None
}

fn parse_align(value: &str) -> Option<Align> {
    match value.trim().to_ascii_lowercase().as_str() {
        "center" | "middle" => Some(Align::Center),
        "right" => Some(Align::Right),
        "left" => Some(Align::Left),
        _ => None,
    }
}

fn pre_lang(e: &Elem) -> String {
    if let Some(lang) = attr(&e.attrs, "class").and_then(lang_from_class) {
        return lang;
    }
    for child in &e.children {
        if let Dom::Elem(code) = child {
            if code.name == "code" {
                if let Some(lang) = attr(&code.attrs, "class").and_then(lang_from_class) {
                    return lang;
                }
            }
        }
    }
    String::new()
}

fn lang_from_class(class: &str) -> Option<String> {
    class
        .split_whitespace()
        .find_map(|c| c.strip_prefix("language-"))
        .map(|s| s.to_string())
}

/// Plain text of a subtree, preserving `<br>` as newlines.
fn raw_text(e: &Elem) -> String {
    fn walk(e: &Elem, out: &mut String) {
        for child in &e.children {
            match child {
                Dom::Text { text, .. } => out.push_str(text),
                Dom::Elem(el) if el.name == "br" => out.push('\n'),
                Dom::Elem(el) => walk(el, out),
            }
        }
    }
    let mut out = String::new();
    walk(e, &mut out);
    out
}

// ---- inline helpers ----

fn push_text(inline: &mut Vec<Span>, text: &str, ctx: &Ctx) {
    let text = collapse_ws(text);
    if text.is_empty() {
        return;
    }
    let style = Style {
        bold: ctx.bold,
        italic: ctx.italic,
        strike: ctx.strike,
        code: ctx.code,
        link: ctx.link.is_some(),
    };
    match inline.last_mut() {
        Some(last) if last.style == style && last.url == ctx.link => last.text.push_str(&text),
        _ => inline.push(Span {
            text,
            style,
            url: ctx.link.clone(),
        }),
    }
}

fn push_span(inline: &mut Vec<Span>, text: String, style: Style, url: Option<String>) {
    match inline.last_mut() {
        Some(last) if last.style == style && last.url == url => last.text.push_str(&text),
        _ => inline.push(Span { text, style, url }),
    }
}

fn flush(
    inline: &mut Vec<Span>,
    range: &mut Option<Range<usize>>,
    out: &mut Vec<(Range<usize>, Node)>,
) {
    trim(inline);
    if inline.is_empty() {
        range.take();
        return;
    }
    let spans = std::mem::take(inline);
    let r = range.take().unwrap_or(0..0);
    out.push((r, Node::Para(spans)));
}

fn trim(inline: &mut Vec<Span>) {
    if let Some(first) = inline.first_mut() {
        first.text = first.text.trim_start().to_string();
    }
    if let Some(last) = inline.last_mut() {
        last.text = last.text.trim_end().to_string();
    }
    inline.retain(|s| !s.text.is_empty());
}

fn collapse_ws(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = false;
    for c in text.chars() {
        if c.is_whitespace() {
            space = true;
        } else {
            if space {
                out.push(' ');
            }
            space = false;
            out.push(c);
        }
    }
    if space && !out.is_empty() {
        out.push(' ');
    }
    out
}

// ---- tags ----

pub(crate) fn is_void(name: &str) -> bool {
    matches!(
        name,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn is_raw_text(name: &str) -> bool {
    matches!(
        name,
        "script" | "style" | "svg" | "math" | "template" | "noscript"
    )
}

fn is_block(name: &str) -> bool {
    matches!(
        name,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "caption"
            | "center"
            | "dd"
            | "details"
            | "dialog"
            | "dir"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hgroup"
            | "hr"
            | "li"
            | "main"
            | "menu"
            | "nav"
            | "ol"
            | "p"
            | "pre"
            | "section"
            | "summary"
            | "table"
            | "tbody"
            | "td"
            | "tfoot"
            | "th"
            | "thead"
            | "tr"
            | "ul"
    )
}

/// Whether a table cell can be represented as a row of styled spans.
/// Wrappers such as `p`/`div`/`span` are fine; images and real block content
/// are not.
fn inline_only(e: &Elem) -> bool {
    if matches!(
        e.name.as_str(),
        "img"
            | "pre"
            | "table"
            | "hr"
            | "ul"
            | "ol"
            | "li"
            | "blockquote"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "figure"
            | "details"
            | "form"
    ) {
        return false;
    }
    e.children.iter().all(|c| match c {
        Dom::Elem(c) => inline_only(c),
        Dom::Text { .. } => true,
    })
}

// ---- entities ----

fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 1..];
        let Some(semi) = after.find(';').filter(|p| *p <= 12) else {
            out.push('&');
            rest = after;
            continue;
        };
        match entity(&after[..semi]) {
            Some(value) => {
                out.push_str(&value);
                rest = &after[semi + 1..];
            }
            None => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn entity(name: &str) -> Option<String> {
    if let Some(num) = name.strip_prefix('#') {
        let code = if let Some(hex) = num.strip_prefix(['x', 'X']) {
            u32::from_str_radix(hex, 16).ok()?
        } else {
            num.parse::<u32>().ok()?
        };
        return char::from_u32(code).map(|c| c.to_string());
    }
    let c = match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{00a0}',
        "ensp" => '\u{2002}',
        "emsp" => '\u{2003}',
        "mdash" => '—',
        "ndash" => '–',
        "hellip" => '…',
        "middot" => '·',
        "bull" => '•',
        "copy" => '©',
        "reg" => '®',
        "trade" => '™',
        "times" => '×',
        "divide" => '÷',
        "laquo" => '«',
        "raquo" => '»',
        "ldquo" => '“',
        "rdquo" => '”',
        "lsquo" => '‘',
        "rsquo" => '’',
        "larr" => '←',
        "rarr" => '→',
        "uarr" => '↑',
        "darr" => '↓',
        "harr" => '↔',
        "check" => '✓',
        "cross" => '✗',
        _ => return None,
    };
    Some(c.to_string())
}

// ---- scanner ----

enum TagKind {
    Start { name: String, self_closing: bool },
    End { name: String },
}

struct RawTag {
    kind: TagKind,
    attrs: Vec<(String, String)>,
    start: usize,
    /// Byte offset just past the closing `>`.
    end: usize,
}

fn parse_tag(html: &str, start: usize) -> Option<RawTag> {
    let b = html.as_bytes();
    let mut i = start + 1;
    let closing = b.get(i) == Some(&b'/');
    if closing {
        i += 1;
    }
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    let name_start = i;
    while i < b.len() && is_name_byte(b[i]) {
        i += 1;
    }
    if i == name_start {
        return None;
    }
    let name = html[name_start..i].to_ascii_lowercase();
    let mut attrs = Vec::new();
    let mut self_closing = false;
    while i < b.len() {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        match b.get(i) {
            None => break,
            Some(b'>') => {
                i += 1;
                break;
            }
            Some(b'/') => {
                self_closing = true;
                i += 1;
                continue;
            }
            _ => {}
        }
        let key_start = i;
        while i < b.len()
            && !matches!(b[i], b'=' | b'>' | b'/' | b' ' | b'\t' | b'\n' | b'\r')
        {
            i += 1;
        }
        if i == key_start {
            i += 1;
            continue;
        }
        let key = html[key_start..i].to_ascii_lowercase();
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if b.get(i) == Some(&b'=') {
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            match b.get(i) {
                Some(&q) if q == b'"' || q == b'\'' => {
                    i += 1;
                    let vstart = i;
                    while i < b.len() && b[i] != q {
                        i += 1;
                    }
                    value = decode_entities(&html[vstart..i]);
                    if i < b.len() {
                        i += 1;
                    }
                }
                _ => {
                    let vstart = i;
                    while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'>' {
                        i += 1;
                    }
                    let mut raw = &html[vstart..i];
                    if raw.ends_with('/') && b.get(i) == Some(&b'>') {
                        raw = &raw[..raw.len() - 1];
                        self_closing = true;
                    }
                    value = decode_entities(raw);
                }
            }
        }
        attrs.push((key, value));
    }
    let kind = if closing {
        TagKind::End { name }
    } else {
        TagKind::Start {
            name,
            self_closing,
        }
    };
    Some(RawTag {
        kind,
        attrs,
        start,
        end: i.min(b.len()),
    })
}

fn is_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.')
}

fn find(haystack: &str, needle: &str) -> Option<usize> {
    haystack.find(needle)
}

/// Find `</name ...>` and return (start of the end tag, offset past it).
fn find_raw_end(html: &str, from: usize, name: &str) -> Option<(usize, usize)> {
    let lower = html.to_ascii_lowercase();
    let needle = format!("</{name}");
    let mut at = from;
    while let Some(pos) = lower[at..].find(&needle) {
        let start = at + pos;
        let after = start + needle.len();
        let boundary = html[after..].chars().next();
        if boundary.is_some_and(|c| c.is_ascii_whitespace() || c == '>') {
            let end = html[start..].find('>').map(|p| start + p + 1)?;
            return Some((start, end));
        }
        at = after;
    }
    None
}
