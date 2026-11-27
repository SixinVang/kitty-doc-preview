//! Search prompt and text matching shared by the Markdown and PDF views.
//!
//! Vim semantics: `/` searches forward, `?` backward, `n` repeats in the same
//! direction and `N` in the opposite one. Matches are case-insensitive unless
//! the needle contains an uppercase letter (smartcase).

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use docmodel::{char_cols, Attrs, Cell, Line, Rgb};

/// Search case mode.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Case {
    /// Case-insensitive until the needle contains an uppercase letter.
    #[default]
    Smart,
    Sensitive,
    Insensitive,
}

impl Case {
    pub fn parse(s: &str) -> Option<Case> {
        match s {
            "smart" => Some(Case::Smart),
            "sensitive" => Some(Case::Sensitive),
            "insensitive" => Some(Case::Insensitive),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Case::Smart => "smart",
            Case::Sensitive => "sensitive",
            Case::Insensitive => "insensitive",
        }
    }
}

/// An active `/` or `?` prompt. The view owns routing so `q` types a letter
/// instead of quitting while the prompt is open.
pub struct Prompt {
    pub buf: String,
    /// `/` searches forward, `?` backward.
    pub forward: bool,
}

pub enum Step {
    Continue,
    /// Submit the buffer; `None` means "reuse the previous needle".
    Submit(Option<String>),
    Cancel,
}

impl Prompt {
    pub fn new(forward: bool) -> Prompt {
        Prompt {
            buf: String::new(),
            forward,
        }
    }

    /// Status-bar rendering of the prompt (`/foo▏`).
    pub fn label(&self) -> String {
        format!("{}{}▏", if self.forward { '/' } else { '?' }, self.buf)
    }

    pub fn key(&mut self, k: KeyEvent) -> Step {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Esc => Step::Cancel,
            KeyCode::Enter => {
                let buf = std::mem::take(&mut self.buf);
                Step::Submit((!buf.is_empty()).then_some(buf))
            }
            KeyCode::Backspace => {
                self.buf.pop();
                Step::Continue
            }
            KeyCode::Char('u') if ctrl => {
                self.buf.clear();
                Step::Continue
            }
            KeyCode::Char('w') if ctrl => {
                while self.buf.chars().last().is_some_and(char::is_whitespace) {
                    self.buf.pop();
                }
                while self.buf.chars().last().is_some_and(|c| !c.is_whitespace()) {
                    self.buf.pop();
                }
                Step::Continue
            }
            KeyCode::Char(c) if !ctrl && !k.modifiers.contains(KeyModifiers::ALT) => {
                self.buf.push(c);
                Step::Continue
            }
            _ => Step::Continue,
        }
    }
}

/// `(from, to)` display-column ranges on `line` matching `needle`.
///
/// Matching is case-insensitive unless the needle contains an uppercase
/// letter (smartcase), mirroring the way people type prose in a preview.
#[allow(dead_code)] // kept as the convenient smartcase entry point
pub fn find_in_line(line: &Line, needle: &str) -> Vec<(usize, usize)> {
    find_in_line_case(line, needle, Case::Smart)
}

/// Like [`find_in_line`] with an explicit case mode.
pub fn find_in_line_case(line: &Line, needle: &str, case: Case) -> Vec<(usize, usize)> {
    if needle.is_empty() {
        return Vec::new();
    }
    let sensitive = match case {
        Case::Sensitive => true,
        Case::Insensitive => false,
        Case::Smart => needle.chars().any(char::is_uppercase),
    };
    let needle = if sensitive {
        needle.to_string()
    } else {
        needle.to_lowercase()
    };
    // Fold the line char by char so every folded byte knows the display
    // column of the original character.
    let mut folded = String::new();
    let mut starts: Vec<(usize, usize, usize)> = Vec::new(); // byte, col, char width
    let mut col = 0usize;
    for cell in &line.cells {
        for ch in cell.text.chars() {
            starts.push((folded.len(), col, char_cols(ch)));
            if sensitive {
                folded.push(ch);
            } else {
                folded.extend(ch.to_lowercase());
            }
            col += char_cols(ch);
        }
    }
    let mut out = Vec::new();
    let mut from_byte = 0usize;
    while from_byte < folded.len() {
        let Some(rel) = folded[from_byte..].find(needle.as_str()) else {
            break;
        };
        let start = from_byte + rel;
        let end = start + needle.len();
        let i = starts.partition_point(|s| s.0 <= start).saturating_sub(1);
        let j = starts.partition_point(|s| s.0 < end).saturating_sub(1);
        let Some((_, from_col, _)) = starts.get(i) else {
            break;
        };
        let Some((_, to_col, w)) = starts.get(j) else {
            break;
        };
        out.push((*from_col, to_col + w));
        from_byte = end;
    }
    out
}

/// Render `line` with search hits and (optionally) a mouse selection.
///
/// Background priority follows what the user is acting on: selection first,
/// then the current search hit, then ordinary hits, then the cell's own
/// background. Runs with the same attributes are merged, so a line with no
/// overlays encodes exactly as before.
#[allow(clippy::too_many_arguments)]
pub fn painted_line(
    line: &Line,
    width: usize,
    selection: Option<(usize, usize)>,
    hits: &[(usize, usize, bool)],
    marks: &[(usize, usize, Rgb)],
    sel_bg: Rgb,
    hit_bg: Rgb,
    cur_bg: Rgb,
) -> Line {
    let bg_at = |col: usize| -> Option<Rgb> {
        if selection.is_some_and(|(from, to)| col >= from && col < to) {
            return Some(sel_bg);
        }
        let mut bg = None;
        for &(from, to, current) in hits {
            if col >= from && col < to {
                if current {
                    return Some(cur_bg);
                }
                bg = Some(hit_bg);
            }
        }
        // Agent marks sit under the search highlight so a query stays legible.
        for &(from, to, tint) in marks {
            if col >= from && col < to {
                bg = Some(tint);
            }
        }
        bg
    };

    let mut cells: Vec<Cell> = Vec::new();
    let mut col = 0usize;
    for cell in &line.cells {
        let mut part = String::new();
        let mut part_bg: Option<Rgb> = None;
        for ch in cell.text.chars() {
            let bg = bg_at(col).or(cell.attrs.bg);
            if part.is_empty() {
                part_bg = bg;
            } else if bg != part_bg {
                cells.push(tinted(std::mem::take(&mut part), cell, part_bg));
                part_bg = bg;
            }
            part.push(ch);
            col += char_cols(ch);
        }
        if !part.is_empty() {
            cells.push(tinted(part, cell, part_bg));
        }
    }
    // A selection paints to the cursor even past the last glyph; search hits
    // never extend beyond text, so only the selection needs padding.
    if let Some((from, to)) = selection {
        let pad_end = to.min(width);
        let pad_start = col.max(from);
        if pad_end > pad_start {
            cells.push(Cell {
                text: " ".repeat(pad_end - pad_start),
                attrs: Attrs {
                    bg: Some(sel_bg),
                    ..Default::default()
                },
                url: None,
            });
        }
    }
    Line {
        cells,
        fill: line.fill,
    }
}

fn tinted(text: String, cell: &Cell, bg: Option<Rgb>) -> Cell {
    let mut attrs = cell.attrs;
    attrs.bg = bg;
    Cell {
        text,
        attrs,
        url: cell.url.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str) -> Line {
        let mut l = Line::default();
        l.cells.push(Cell::new(text, Attrs::default()));
        l
    }

    #[test]
    fn finds_case_insensitive_matches_and_columns() {
        let l = line("Rust and rust");
        assert_eq!(find_in_line(&l, "rust"), vec![(0, 4), (9, 13)]);
        assert_eq!(find_in_line(&l, "Rust"), vec![(0, 4)]);
        assert_eq!(find_in_line(&l, "nope"), Vec::new());
    }

    #[test]
    fn matches_count_cjk_display_columns() {
        let l = line("看中文看");
        // 看 0-2, 中 2-4, 文 4-6, 看 6-8
        assert_eq!(find_in_line(&l, "中文"), vec![(2, 6)]);
        assert_eq!(find_in_line(&l, "看"), vec![(0, 2), (6, 8)]);
    }

    #[test]
    fn painted_line_splits_on_overlays() {
        let bg = Rgb(1, 2, 3);
        let out = painted_line(
            &line("abcd"),
            80,
            None,
            &[(1, 3, false)],
            &[],
            Rgb(9, 9, 9),
            bg,
            Rgb(4, 5, 6),
        );
        let texts: Vec<&str> = out.cells.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, vec!["a", "bc", "d"]);
        assert_eq!(out.cells[1].attrs.bg, Some(bg));
    }

    #[test]
    fn current_hit_beats_other_hits_and_selection_beats_both() {
        let hit = Rgb(1, 1, 1);
        let cur = Rgb(2, 2, 2);
        let sel = Rgb(3, 3, 3);
        let hits = [(0, 4, false), (1, 2, true)];
        let out = painted_line(&line("abcd"), 80, None, &hits, &[], sel, hit, cur);
        assert_eq!(out.cells[0].attrs.bg, Some(hit));
        assert_eq!(out.cells[1].attrs.bg, Some(cur));
        let out = painted_line(&line("abcd"), 80, Some((0, 2)), &hits, &[], sel, hit, cur);
        assert_eq!(out.cells[0].attrs.bg, Some(sel));
    }

    #[test]
    fn case_modes_control_matching() {
        let l = line("Rust and rust");
        assert_eq!(
            find_in_line_case(&l, "Rust", Case::Insensitive),
            vec![(0, 4), (9, 13)]
        );
        assert_eq!(find_in_line_case(&l, "Rust", Case::Smart), vec![(0, 4)]);
        assert_eq!(find_in_line_case(&l, "Rust", Case::Sensitive), vec![(0, 4)]);
    }

    #[test]
    fn agent_marks_are_a_wash_under_the_search_hit() {
        let tint = Rgb(10, 20, 30);
        let hit = Rgb(1, 1, 1);
        let out = painted_line(
            &line("abcd"),
            80,
            None,
            &[(0, 2, false)],
            &[(1, 3, tint)],
            Rgb(9, 9, 9),
            hit,
            Rgb(2, 2, 2),
        );
        // Search wins where both apply; the mark tints only the uncovered part.
        assert_eq!(out.cells[0].attrs.bg, Some(hit));
        assert_eq!(out.cells[1].attrs.bg, Some(tint));
        assert_eq!(out.cells.last().unwrap().attrs.bg, None);
    }

    #[test]
    fn empty_needle_matches_nothing() {
        assert!(find_in_line(&line("abc"), "").is_empty());
    }
}
