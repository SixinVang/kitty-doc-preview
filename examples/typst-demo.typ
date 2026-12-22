// Small self-contained Typst document for trying `docp examples/typst-demo.typ`.
// Uses only Typst built-ins and the fonts embedded in Typst (Libertinus Serif,
// New Computer Modern, New Computer Modern Math, DejaVu Sans Mono), so it
// renders without any system font installed.

#set document(title: "docp Typst demo")
#set page(paper: "a4", margin: 2.5cm)
#set text(size: 11pt)
#set heading(numbering: "1.1")

#align(center)[
  #text(size: 24pt, weight: "bold")[Typst in docp]

  #text(size: 12pt, fill: luma(90))[
    A self-contained demo for the `docp` Typst preview
  ]
]

#v(0.5em)

= Why Typst

Typst is a markup-based typesetting system: `= Heading` for sections, plain
paragraphs for prose, and `#let` for functions. docp compiles this file
in-process with Typst 0.14.2 and paints the pages in the terminal.

- Headings, lists and tables are laid out by Typst itself.
- Text is extracted from the page frames, so `/` search and `n`/`N` work.
- Saving the file re-renders it in place.

== Shapes and colours

#let boxy(title, body, color) = {
  rect(width: 100%, radius: 4pt, inset: 10pt, stroke: 1pt + color,
    fill: color.lighten(80%))[
    *#title*

    #body
  ]
}

#boxy("Rounded rectangle", [A `#rect` with a stroke, a fill and rounded corners.], blue)

#align(center)[
  #circle(radius: 14pt, fill: rgb("#7aa2f7")) \
  #text(size: 9pt)[a `#circle` inside a centred block]
]

== A table

#table(
  columns: (auto, auto, auto),
  inset: 6pt,
  align: (left, center, right),
  table.header([*Feature*], [*Terminal*], [*Pixels*]),
  [Body text], [searchable], [--],
  [Headings], [--], [rasterised],
  [Math], [--], [rasterised],
)

== Code

Inline code like `let x = 1` stays in the prose. A fenced block gets Typst's
own syntax highlighting:

```rust
fn main() {
    let mut out = String::new();
    for page in 0..doc.pages.len() {
        out.push_str(&render_page(&doc.pages[page], 150.0 / 72.0));
    }
    println!("{out}");
}
```

== Math

Inline math like $x^2 + y^2 = z^2$ runs with the paragraph; display math gets
its own centred line:

$ sum_(i=1)^n i = (n(n+1)) / 2 $

#pagebreak()

= A second page

Pressing `n` jumps here and `p` comes back; `docp --page 2` opens on this page
directly.

== Links

Typst's home page: #link("https://typst.app")[typst.app]. External links are
kept on the page frame, so the text layer can report them.

== What to try in docp

+ Save the file while the preview is open: the page reloads and keeps your
  scroll position.
+ Search for `rasterised` with `/`: the hits are tinted into the page.
+ Zoom with `z`/`Z` and pan with `h`/`l`.
+ Edit the heading above and save: only the changed page is re-rendered.
+ Run `docp --cat examples/typst-demo.typ` to print the extracted text
  without opening the alternate screen.

#v(1em)

#rect(width: 100%, inset: 8pt, stroke: (left: 3pt + rgb("#7aa2f7")))[
  *Note:* pages are rendered as a cached full-page raster and cropped into
  bands, so the very first paint of a large document takes longer than later
  scrolls.
]
