//! LaTeX math: typeset display formulas to SVG (RaTeX) and flatten any
//! formula to Unicode for the text-only path.
//!
//! Display math becomes pixels through the same resvg pipeline as Mermaid
//! diagrams and pixel headings; inline math stays text, because a row is
//! either glyphs or an image placeholder, never both.

use docmodel::Rgb;
use ratex_layout::{layout, to_display_list, validate_layout, LayoutOptions};
use ratex_parser::parser::parse;
use ratex_svg::{render_to_svg, SvgOptions};
use ratex_types::color::Color;
use ratex_types::math_style::MathStyle;

/// User units per em in the emitted SVG. The rasterizer scales the whole
/// document, so only ratios matter; 40 matches RaTeX's own CLI default.
pub const FONT_SIZE: f64 = 40.0;
/// Padding on each side, in the same user units (1/4 em here keeps claws,
/// radical signs and scripts from touching the edge).
pub const PADDING: f64 = 10.0;

/// A typeset formula. `w`/`h` are the layout box in em, before scaling.
#[derive(Clone, Debug)]
pub struct Formula {
    pub svg: String,
    pub w: f64,
    pub h: f64,
}

impl Formula {
    /// Viewport size of the SVG in its own user units.
    pub fn px(&self) -> (f64, f64) {
        (
            self.w * FONT_SIZE + 2.0 * PADDING,
            self.h * FONT_SIZE + 2.0 * PADDING,
        )
    }
}

/// Typeset `tex` to a self-contained SVG (glyphs are outlines, no fonts are
/// needed downstream). `color` is the formula's ink color.
pub fn render(tex: &str, display: bool, color: Rgb) -> Result<Formula, String> {
    let tex = tex.trim();
    if tex.is_empty() {
        return Err("empty formula".into());
    }
    let ast = parse(tex).map_err(|e| format!("{e}"))?;
    let style = if display {
        MathStyle::Display
    } else {
        MathStyle::Text
    };
    let opts = LayoutOptions::default()
        .with_style(style)
        .with_color(Color::rgb(
            color.0 as f32 / 255.0,
            color.1 as f32 / 255.0,
            color.2 as f32 / 255.0,
        ));
    let lbox = layout(&ast, &opts);
    validate_layout(&lbox)?;
    let list = to_display_list(&lbox);
    let svg_opts = SvgOptions {
        font_size: FONT_SIZE,
        padding: PADDING,
        stroke_width: 1.5,
        embed_glyphs: true,
        font_dir: String::new(),
    };
    Ok(Formula {
        svg: px_units(render_to_svg(&list, &svg_opts)),
        w: list.width,
        h: list.height + list.depth,
    })
}

/// RaTeX writes the root size in `pt`; an SVG rasterizer would then scale the
/// whole drawing by 96/72 and clip it. The viewBox already is the pixel size,
/// so relabel the two units and the document maps 1:1 to device pixels.
fn px_units(svg: String) -> String {
    let mut out = String::with_capacity(svg.len());
    let mut rest = svg.as_str();
    while let Some(j) = rest.find('"') {
        out.push_str(&rest[..=j]);
        rest = &rest[j + 1..];
        if out.ends_with("pt\"") {
            out.truncate(out.len() - 3);
            out.push_str("px\"");
        }
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------------------
// Unicode fallback
// ---------------------------------------------------------------------------

/// Approximate a formula with plain Unicode text: Greek letters, operators,
/// fractions and scripts. Everything a terminal can show; whatever cannot be
/// expressed is kept verbatim rather than dropped.
pub fn plain(tex: &str) -> String {
    let cs: Vec<char> = tex.chars().collect();
    let mut out = String::new();
    walk(&cs, &mut out);
    // Collapse the whitespace a dropped command often leaves behind.
    let mut clean = String::with_capacity(out.len());
    let mut space = false;
    for c in out.chars() {
        if c.is_whitespace() {
            if !clean.is_empty() {
                space = true;
            }
        } else {
            if space {
                clean.push(' ');
                space = false;
            }
            clean.push(c);
        }
    }
    clean.trim_end().to_string()
}

fn walk(cs: &[char], out: &mut String) {
    let mut i = 0;
    while i < cs.len() {
        match cs[i] {
            '\\' => i = control(cs, i, out),
            '^' | '_' => {
                let sub = cs[i] == '_';
                i += 1;
                let arg = arg(cs, &mut i);
                let mut inner = String::new();
                walk(&arg, &mut inner);
                push_script(out, &inner, sub);
            }
            '{' | '}' => i += 1,
            '~' => {
                out.push(' ');
                i += 1;
            }
            '&' => i += 1,
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
}

/// Read one macro argument: a balanced `{...}` group or a single token.
fn arg(cs: &[char], i: &mut usize) -> Vec<char> {
    while *i < cs.len() && cs[*i].is_whitespace() {
        *i += 1;
    }
    if *i >= cs.len() {
        return Vec::new();
    }
    if cs[*i] == '{' {
        let mut depth = 0usize;
        let start = *i + 1;
        let mut j = *i;
        while j < cs.len() {
            match cs[j] {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        *i = j + 1;
                        return cs[start..j].to_vec();
                    }
                }
                '\\' => {
                    j += 1;
                }
                _ => {}
            }
            j += 1;
        }
        *i = cs.len();
        return cs[start.min(cs.len())..].to_vec();
    }
    if cs[*i] == '\\' {
        // A control sequence counts as one atom.
        let mut j = *i + 1;
        if j < cs.len() && cs[j].is_ascii_alphabetic() {
            while j < cs.len() && cs[j].is_ascii_alphabetic() {
                j += 1;
            }
        } else {
            j = (j + 1).min(cs.len());
        }
        let atom = cs[*i..j].to_vec();
        *i = j;
        return atom;
    }
    let c = cs[*i];
    *i += 1;
    vec![c]
}

fn control(cs: &[char], i: usize, out: &mut String) -> usize {
    let mut j = i + 1;
    if j >= cs.len() {
        return j;
    }
    if !cs[j].is_ascii_alphabetic() {
        // Control symbol (`\,`, `\{`, `\\`, …).
        match cs[j] {
            '\\' => out.push(' '),
            ',' | ';' | ':' | '!' | ' ' | '/' => out.push(' '),
            '{' | '}' | '%' | '$' | '&' | '#' | '_' => out.push(cs[j]),
            '|' => out.push('‖'),
            _ => {}
        }
        return j + 1;
    }
    while j < cs.len() && cs[j].is_ascii_alphabetic() {
        j += 1;
    }
    let name: String = cs[i + 1..j].iter().collect();
    let mut k = j;
    match name.as_str() {
        "frac" | "dfrac" | "tfrac" | "cfrac" => {
            let a = arg(cs, &mut k);
            let b = arg(cs, &mut k);
            let (a, b) = (walk_str(&a), walk_str(&b));
            out.push_str(&format!("{}/{}", wrap(&a), wrap(&b)));
        }
        "sqrt" => {
            // Optional root index: `\sqrt[3]{x}`.
            let mut root = String::new();
            let mut n = k;
            while n < cs.len() && cs[n].is_whitespace() {
                n += 1;
            }
            if n < cs.len() && cs[n] == '[' {
                let mut depth = 0usize;
                let mut m = n;
                while m < cs.len() {
                    match cs[m] {
                        '[' => depth += 1,
                        ']' => {
                            depth -= 1;
                            if depth == 0 {
                                root = walk_str(&cs[n + 1..m]);
                                k = m + 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                    m += 1;
                }
            }
            let a = arg(cs, &mut k);
            let a = walk_str(&a);
            let sign = if root.is_empty() {
                "√".to_string()
            } else {
                format!("{}√", superscript(&root).unwrap_or(root))
            };
            out.push_str(&sign);
            out.push_str(&wrap(&a));
        }
        "text" | "textrm" | "textbf" | "textit" | "textsf" | "texttt" | "operatorname"
        | "mathrm" | "mathbf" | "mathit" | "mathsf" | "mathtt" | "mathcal" | "mathbb"
        | "mathfrak" | "boldsymbol" | "bm" | "mbox" | "hbox" => {
            let a = arg(cs, &mut k);
            out.push_str(&walk_str(&a));
        }
        "left" | "right" | "middle" | "big" | "Big" | "bigg" | "Bigg" | "bigl" | "bigr" => {
            // Drop the macro, keep the delimiter it applies to.
            while k < cs.len() && cs[k].is_whitespace() {
                k += 1;
            }
            if k < cs.len() {
                match cs[k] {
                    '.' => k += 1,
                    '\\' => {
                        k += 1;
                        if k < cs.len() {
                            out.push(cs[k]);
                            k += 1;
                        }
                    }
                    c => {
                        out.push(c);
                        k += 1;
                    }
                }
            }
        }
        "begin" | "end" => {
            let env = walk_str(&arg(cs, &mut k));
            out.push_str(delimiter(&env, name == "end"));
            out.push(' ');
        }
        "quad" | "qquad" | "enspace" | "thinspace" | "medspace" | "thickspace" | "space" => {
            out.push(' ')
        }
        "displaystyle" | "textstyle" | "scriptstyle" | "limits" | "nolimits" => {}
        "lvert" | "rvert" => out.push('|'),
        "lVert" | "rVert" => out.push('‖'),
        "langle" => out.push('⟨'),
        "rangle" => out.push('⟩'),
        _ => {
            if let Some(sym) = symbol(&name) {
                out.push_str(sym);
            } else if let Some(f) = function(&name) {
                out.push_str(f);
            } else if name.len() == 1 {
                // Unknown single-letter macro: keep the letter.
                out.push_str(&name);
            }
        }
    }
    k
}

/// Delimiters for the matrix-like environments, which a terminal cannot
/// stack; brackets at least keep the grouping visible.
fn delimiter(env: &str, close: bool) -> &'static str {
    match (env.trim(), close) {
        ("pmatrix", false) => "(",
        ("pmatrix", true) => ")",
        ("bmatrix", false) => "[",
        ("bmatrix", true) => "]",
        ("Bmatrix", false) => "{",
        ("Bmatrix", true) => "}",
        ("vmatrix" | "Vmatrix", false) => "|",
        ("vmatrix" | "Vmatrix", true) => "|",
        _ => "",
    }
}

fn walk_str(cs: &[char]) -> String {
    let mut s = String::new();
    walk(cs, &mut s);
    s.trim().to_string()
}

/// Parenthesize a fraction part or a radicand when it is not a single atom.
fn wrap(s: &str) -> String {
    let bare = s
        .chars()
        .all(|c| c.is_alphanumeric() || c == '.' || c == '\'');
    if bare && s.chars().count() <= 2 {
        s.to_string()
    } else {
        format!("({s})")
    }
}

fn push_script(out: &mut String, inner: &str, sub: bool) {
    let inner = inner.trim();
    let mapped = if sub {
        subscript(inner)
    } else {
        superscript(inner)
    };
    match mapped {
        Some(s) => out.push_str(&s),
        None => {
            out.push(if sub { '_' } else { '^' });
            if inner.chars().count() == 1 {
                out.push_str(inner);
            } else {
                out.push('(');
                out.push_str(inner);
                out.push(')');
            }
        }
    }
}

fn map_chars(s: &str, table: &[(char, char)]) -> Option<String> {
    let mut out = String::new();
    for c in s.chars() {
        let to = table
            .iter()
            .find(|(from, _)| *from == c)
            .map(|(_, to)| *to)?;
        out.push(to);
    }
    (!out.is_empty()).then_some(out)
}

fn superscript(s: &str) -> Option<String> {
    const SUP: &[(char, char)] = &[
        ('0', '⁰'),
        ('1', '¹'),
        ('2', '²'),
        ('3', '³'),
        ('4', '⁴'),
        ('5', '⁵'),
        ('6', '⁶'),
        ('7', '⁷'),
        ('8', '⁸'),
        ('9', '⁹'),
        ('+', '⁺'),
        ('-', '⁻'),
        ('−', '⁻'),
        ('=', '⁼'),
        ('(', '⁽'),
        (')', '⁾'),
        ('n', 'ⁿ'),
        ('i', 'ⁱ'),
        ('a', 'ᵃ'),
        ('b', 'ᵇ'),
        ('c', 'ᶜ'),
        ('d', 'ᵈ'),
        ('e', 'ᵉ'),
        ('f', 'ᶠ'),
        ('g', 'ᵍ'),
        ('h', 'ʰ'),
        ('j', 'ʲ'),
        ('k', 'ᵏ'),
        ('l', 'ˡ'),
        ('m', 'ᵐ'),
        ('o', 'ᵒ'),
        ('p', 'ᵖ'),
        ('r', 'ʳ'),
        ('s', 'ˢ'),
        ('t', 'ᵗ'),
        ('u', 'ᵘ'),
        ('v', 'ᵛ'),
        ('w', 'ʷ'),
        ('x', 'ˣ'),
        ('y', 'ʸ'),
        ('z', 'ᶻ'),
        ('T', 'ᵀ'),
        ('°', '°'),
    ];
    map_chars(s, SUP)
}

fn subscript(s: &str) -> Option<String> {
    const SUB: &[(char, char)] = &[
        ('0', '₀'),
        ('1', '₁'),
        ('2', '₂'),
        ('3', '₃'),
        ('4', '₄'),
        ('5', '₅'),
        ('6', '₆'),
        ('7', '₇'),
        ('8', '₈'),
        ('9', '₉'),
        ('+', '₊'),
        ('-', '₋'),
        ('−', '₋'),
        ('=', '₌'),
        ('(', '₍'),
        (')', '₎'),
        ('a', 'ₐ'),
        ('e', 'ₑ'),
        ('h', 'ₕ'),
        ('i', 'ᵢ'),
        ('j', 'ⱼ'),
        ('k', 'ₖ'),
        ('l', 'ₗ'),
        ('m', 'ₘ'),
        ('n', 'ₙ'),
        ('o', 'ₒ'),
        ('p', 'ₚ'),
        ('r', 'ᵣ'),
        ('s', 'ₛ'),
        ('t', 'ₜ'),
        ('u', 'ᵤ'),
        ('v', 'ᵥ'),
        ('x', 'ₓ'),
    ];
    map_chars(s, SUB)
}

/// Operator names that are simply roman text in the output.
fn function(name: &str) -> Option<&'static str> {
    Some(match name {
        "lim" => "lim",
        "sin" => "sin",
        "cos" => "cos",
        "tan" => "tan",
        "cot" => "cot",
        "sec" => "sec",
        "csc" => "csc",
        "arcsin" => "arcsin",
        "arccos" => "arccos",
        "arctan" => "arctan",
        "sinh" => "sinh",
        "cosh" => "cosh",
        "tanh" => "tanh",
        "log" => "log",
        "ln" => "ln",
        "lg" => "lg",
        "exp" => "exp",
        "max" => "max",
        "min" => "min",
        "sup" => "sup",
        "inf" => "inf",
        "det" => "det",
        "dim" => "dim",
        "ker" => "ker",
        "arg" => "arg",
        "deg" => "deg",
        "gcd" => "gcd",
        "hom" => "hom",
        "Pr" => "Pr",
        _ => return None,
    })
}

fn symbol(name: &str) -> Option<&'static str> {
    Some(match name {
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" => "ϵ",
        "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" => "θ",
        "vartheta" => "ϑ",
        "iota" => "ι",
        "kappa" => "κ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "pi" => "π",
        "varpi" => "ϖ",
        "rho" => "ρ",
        "varrho" => "ϱ",
        "sigma" => "σ",
        "varsigma" => "ς",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" => "ϕ",
        "varphi" => "φ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Xi" => "Ξ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Upsilon" => "Υ",
        "Phi" => "Φ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        "times" => "×",
        "cdot" => "·",
        "div" => "÷",
        "pm" => "±",
        "mp" => "∓",
        "ast" => "∗",
        "star" => "⋆",
        "circ" => "∘",
        "bullet" => "•",
        "oplus" => "⊕",
        "otimes" => "⊗",
        "infty" => "∞",
        "sum" => "∑",
        "prod" => "∏",
        "coprod" => "∐",
        "int" => "∫",
        "iint" => "∬",
        "iiint" => "∭",
        "oint" => "∮",
        "partial" => "∂",
        "nabla" => "∇",
        "le" | "leq" => "≤",
        "ge" | "geq" => "≥",
        "ne" | "neq" => "≠",
        "lt" => "<",
        "gt" => ">",
        "approx" => "≈",
        "equiv" => "≡",
        "sim" => "∼",
        "simeq" => "≃",
        "cong" => "≅",
        "propto" => "∝",
        "ll" => "≪",
        "gg" => "≫",
        "in" => "∈",
        "notin" => "∉",
        "ni" => "∋",
        "subset" => "⊂",
        "supset" => "⊃",
        "subseteq" => "⊆",
        "supseteq" => "⊇",
        "cup" => "∪",
        "cap" => "∩",
        "emptyset" | "varnothing" => "∅",
        "forall" => "∀",
        "exists" => "∃",
        "nexists" => "∄",
        "neg" | "lnot" => "¬",
        "land" | "wedge" => "∧",
        "lor" | "vee" => "∨",
        "to" | "rightarrow" => "→",
        "leftarrow" | "gets" => "←",
        "leftrightarrow" => "↔",
        "Rightarrow" | "implies" => "⇒",
        "Leftarrow" => "⇐",
        "Leftrightarrow" | "iff" => "⇔",
        "mapsto" => "↦",
        "uparrow" => "↑",
        "downarrow" => "↓",
        "ldots" | "dots" => "…",
        "cdots" => "⋯",
        "vdots" => "⋮",
        "ddots" => "⋱",
        "hbar" => "ℏ",
        "ell" => "ℓ",
        "Re" => "ℜ",
        "Im" => "ℑ",
        "aleph" => "ℵ",
        "angle" => "∠",
        "perp" => "⊥",
        "parallel" => "∥",
        "triangle" => "△",
        "square" => "□",
        "degree" => "°",
        "prime" => "′",
        "mid" => "∣",
        "vert" => "|",
        "Vert" => "‖",
        "setminus" => "∖",
        "dagger" => "†",
        "ddagger" => "‡",
        "S" => "§",
        "P" => "¶",
        "copyright" => "©",
        "pounds" => "£",
        "euro" => "€",
        "checkmark" => "✓",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn greek_and_operators() {
        assert_eq!(plain(r"\alpha \times \beta \le \infty"), "α × β ≤ ∞");
    }

    #[test]
    fn fractions_and_roots() {
        assert_eq!(plain(r"\frac{a}{b}"), "a/b");
        assert_eq!(plain(r"\frac{x+1}{2}"), "(x+1)/2");
        assert_eq!(plain(r"\sqrt{x}"), "√x");
        assert_eq!(plain(r"\sqrt{x+1}"), "√(x+1)");
    }

    #[test]
    fn operator_names_stay_text() {
        assert_eq!(plain(r"\lim_{n \to \infty} a_n"), "lim_(n → ∞) aₙ");
        assert_eq!(plain(r"\sin x + \log y"), "sin x + log y");
    }

    #[test]
    fn scripts() {
        assert_eq!(plain("x^2"), "x²");
        assert_eq!(plain("a_i"), "aᵢ");
        assert_eq!(plain("e^{i\\pi}"), "e^(iπ)");
        assert_eq!(plain("x_{n+1}"), "xₙ₊₁");
    }

    #[test]
    fn text_macros_and_spacing() {
        assert_eq!(plain(r"\text{if } x > 0"), "if x > 0");
        assert_eq!(plain(r"\left( x \right)"), "( x )");
        assert_eq!(plain(r"a \, b"), "a b");
    }

    #[test]
    fn matrices_keep_their_brackets() {
        assert_eq!(
            plain(r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}"),
            "( a b c d )"
        );
    }

    #[test]
    fn renders_svg_with_geometry() {
        let f = render(r"\frac{a}{b}", true, Rgb(255, 255, 255)).unwrap();
        assert!(f.svg.starts_with("<svg"));
        assert!(f.w > 0.0 && f.h > 0.0);
        let (pw, ph) = f.px();
        assert!(pw > f.w * FONT_SIZE, "padding is inside the viewport");
        assert!(ph > f.h * FONT_SIZE);
    }

    #[test]
    fn root_viewport_maps_to_pixels() {
        let f = render("x", true, Rgb(0, 0, 0)).unwrap();
        let root = f.svg.split('>').next().unwrap();
        assert!(root.contains("px\""), "{root}");
        assert!(
            !root.contains("pt\""),
            "pt would be scaled by 96/72: {root}"
        );
    }

    #[test]
    fn rejects_garbage() {
        assert!(render(r"\frac{", true, Rgb::default()).is_err());
    }
}
