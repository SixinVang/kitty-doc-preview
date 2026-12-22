---
name: docp-preview
description: Open Markdown, reStructuredText, PDF or image files in a live docp preview pane inside Rex, and drive that pane natively (goto page/line, tinted highlights, state, close). Use when the user asks to show, preview, render or open a .md/.rst/.pdf/image document, or when a long report, wide table, Mermaid diagram or finished PDF is worth reviewing visually instead of as raw text.
---

# docp preview panes

`docp` is this project's terminal document viewer: it renders Markdown and
reStructuredText (text + pixel headings, tables, Mermaid, images), PDFs
(paged, zoomable) and images
using the kitty graphics protocol. It must run **inside a terminal pane**, so in
Rex the way to show a document is a `rex split` running docp, not a command in
the agent's own pane.

Read `README.md` for keys, config and rendering behaviour.

## When to use it

Use docp when:

- the user says to open / show / preview / render a `.md`, `.rst`, `.pdf`, `.png`,
  `.jpg`, `.gif`, `.webp`, or a path they call "the doc", "the report", "the
  spec", "the paper";
- you just wrote or heavily edited a long Markdown document (report, design doc,
  changelog, `docs/*.md`) and the user will want to read it — a live pane beats
  a wall of chat text;
- the content is visually structured: wide tables, Mermaid diagrams, embedded
  images, multi-page PDFs.

Do **not** use docp to read a file yourself. Use the `read` tool (or
`docp --cat FILE` only when you specifically want docp's styled text in a
capture). Never open docp in the agent's own pane: it takes over the alternate
screen, needs keyboard input, and would block the session. Never pass `--wait`.

## Preconditions

1. Rex context: `REX_BLOCK` is set. Current Rex does **not** export
   `REX_SESSION`; resolve it with
   `rex block inspect "$REX_BLOCK" --json | jq -r .session_id` (the bundled
   script does this automatically). If `REX_BLOCK` is unset, run
   `rex whoami --json` and `rex ls --json`, and ask the user which session/pane
   to use.
2. `docp` on `PATH` (`command -v docp`, else `~/.local/bin/docp`). If missing,
   tell the user to install it (`cargo install --git
   https://github.com/SixinVang/kitty-doc-preview docp`) — don't build or install
   it unasked.
3. A kitty-graphics terminal. Rex has it; docp prints
   `terminal does not support the kitty graphics protocol` and exits when it
   doesn't. Verify a pane with `rex capture` after opening (step below).

## Open a preview

Prefer the bundled helper — it resolves absolute paths, reuses an existing pane
for the same file, verifies the render and closes the pane if docp bailed:

```sh
~/.agents/skills/docp-preview/scripts/docp-pane.sh open notes.md
# with options
~/.agents/skills/docp-preview/scripts/docp-pane.sh open paper.pdf --page 12 --ratio 55
```

Resolve the script path from this skill's directory (Pi reports it at load time);
the copy above assumes the skill is installed as `~/.agents/skills/docp-preview`.

It prints the `block:<id>` on stdout, a human note on stderr. Exit codes:
`0` ok, `2` not in Rex, `3` bad input, `4` rex/docp failed (message already
printed).

Subcommands: `open FILE [--page N] [--line N] [--highlight TEXT] [--ratio R]
[--theme terminal|dark|light] [--reopen] [--no-control]`, `goto FILE --page N
[--pos 0..1]` or `goto FILE --line N`, `highlight FILE TEXT [--color HEX]
[--alpha 0.05..0.45] [--no-jump]`, `clear FILE`, `state FILE`, `reload FILE`,
`raw FILE JSON`, `close FILE`, `close-block BLOCK_ID`, `list`.

### Manual equivalent (no script available)

```sh
path=$(realpath notes.md)
session=${REX_SESSION:-$(rex block inspect "$REX_BLOCK" --json | jq -r .session_id)}
out=$(rex split -s "$session" -b "$REX_BLOCK" --split=right --ratio 40 \
      --label "docp: $(basename "$path")" --focus=false --json -- docp "$path")
pane=$(printf '%s' "$out" | jq -er '.block_ids[0]')
sleep 1
rex capture -s "$REX_SESSION" -b "$pane" --trim | head -20
```

Keep `--focus=false` so the user's focus stays where it was, keep the
`docp: <basename>` label so the pane can be found again, and always pass an
absolute path. Use `--split=right --ratio 30..55` by default; `--split=above`
when the document is wide (tables) and the pane has more width than height.

## Reuse, reload, close

- docp reloads by **itself** when the file is saved — for Markdown it patches
  changed blocks and keeps the scroll anchor; PDFs reopen at the same page. So
  after editing a document that already has a pane, just save (or let the edit
  land); do not open another pane.
- Same file opened twice = two panes. Check first:
  `~/.agents/skills/docp-preview/scripts/docp-pane.sh list`, or
  `rex block ls -s "$session" --json | jq -r '.blocks[] | select(.label|startswith("docp: ")) | "\(.block_id)\t\(.label)"'`.
  Labels use the basename only, so `a/notes.md` and `b/notes.md` share a label —
  keep one such document open at a time, or close by block id.
- Force a fresh render (changed flags/binary, docp wedged): `... open FILE
  --reopen`.
- Close when the user is done: `... close FILE` or `... close-block $pane`.
  Closing the pane kills docp; docp does not need a socket cleanup step unless
  it was started with `--ipc` (only the Neovim plugin does that).
- The pane dies if the user presses `q`; a later `rex capture` then reports a
  missing block. That is a normal close, not an error — reopen if needed.

## Drive the pane: native control first

`docp-pane.sh open` gives the pane a control socket and every command below
talks to it through `docp ctl` — no keystrokes, no guessing from a screen
capture. Use keys only for things the protocol does not cover (user-like
scrolling, quitting) and never type into the agent's own pane.

```sh
S=~/.agents/skills/docp-preview/scripts/docp-pane.sh
$S goto paper.pdf --page 12                # PDF page, 1-based
$S goto paper.pdf --page 12 --pos 0.35     # 35 % down that page
$S goto notes.md --line 240                # Markdown source line
$S state paper.pdf                          # JSON: page/pages/pos/highlights…
$S state notes.md                           # JSON: line/row/percent/highlights
$S reload paper.pdf                         # reopen in place
```

`goto`/`state` reply with one JSON line on stdout and exit non-zero on an
error. Markdown `goto --line` lands on the block that contains the line (the
same approximation editor sync uses), not an exact row.

### Tinted highlights

`highlight` tints every match with a wash over the existing background — the
text keeps its own colours. The colour is yours to choose; alpha is capped so
the page stays readable:

```sh
$S highlight notes.md "TODO" --color "#f5a623"
$S highlight paper.pdf "conclusion" --color "#7aa2f7" --alpha 0.18
$S highlight notes.md --mark "error=#f7768e" --mark "warning=#e0af68"
$S highlight paper.pdf "method" --no-jump   # tint without moving the viewport
$S clear notes.md                            # drop every tint and search hit
```

- A `highlight` call replaces the previous set; send all `--mark`s together
  rather than accumulating them.
- Alpha defaults to `0.22` and is clamped to `0.05–0.45`; the Markdown view
  mixes the colour into the cell background, and PDF tiles blend it into the
  raster at that opacity. Avoid bright saturated colours at high alpha — the
  point is a wash, not a highlighter pen.
- Each `--mark` is `TEXT=#rrggbb`. Colours are hex (`#rgb` or `#rrggbb`).
- `--case smart|sensitive|insensitive` applies to Markdown. MuPDF's PDF text
  search is case-insensitive regardless; the ack says `"case":"insensitive"`.
- `highlight` replies with the match count immediately; the pane re-rasterises
  asynchronously, so `state` a moment later reports the settled `hits` per mark.
- Tints sit under the `/` search highlight, so a user search stays visible.

The raw protocol is a newline-delimited JSON line on the socket
(`{"v":1,"type":"goto","page":12}`); `raw FILE JSON` forwards one verbatim.

A preview opened from Neovim (`:DocpPreview`) accepts the same commands on its
editor socket, `stdpath("run") .. "/docp-<bufnr>.sock"`. The buffer number is
the one shown by `:echo bufnr()`; drive it with
`docp ctl --socket <that path> state`, without disturbing scroll sync.

### Interactive keys (fallback)

```sh
rex send-key -s "$REX_SESSION" -b "$pane" n          # PDF: next page
rex send-key -s "$REX_SESSION" -b "$pane" shift+g    # scroll to end / follow
rex send-key -s "$REX_SESSION" -b "$pane" q          # quit (pane closes)
rex capture -s "$REX_SESSION" -b "$pane" --trim      # read the status bar
rex zoom -s "$REX_SESSION" "$pane" --on              # temporarily maximize
```

`send-key` lowercases letter names, so use `shift+g` for `G`. Free-form scroll
keys (`j`, `d`, `]`) are better left to the user.

## Options worth knowing

| flag | use |
|---|---|
| `--page N` | open a PDF at page N (1-based) — matches a quoted page number |
| `--theme terminal\|dark\|light` | `terminal` follows Rex's palette; use `dark`/`light` if contrast looks wrong |
| `--max-width N` | cap the content width (cells) for Markdown/PDF/Typst; default 0 follows the pane width |
| `--font-sans FILE` / `--font-sans-file PATH` | different heading font |
| `--line N` | open a flow document (Markdown/RST) at source line N (block granularity) |
| `--highlight TEXT` | tint matches on open (same wash as `highlight`) |
| `--control PATH` | control socket; the helper picks one automatically |
| `--cat` | non-interactive styled text on stdout, flow documents and images only |

## Troubleshooting

| symptom | cause / fix |
|---|---|
| `terminal does not support the kitty graphics protocol` | docp ran outside a graphics-capable pane. Ensure the split is in Rex, not a captured/headless shell. |
| `no such file` | relative path resolved against the wrong cwd; pass an absolute path (the helper does). |
| pane flashes and closes | docp exited: usually the path or the graphics check. Capture right after `--keep-open` or rerun in a shell pane to read the message. |
| empty/garbled capture but docp is alive | images are sent out of band; text still captures fine. Judge success by the status bar, not by the image. |
| PDF text extraction requested | not implemented (`pdf text output needs the text layer (M3)`); read the PDF another way and note the limitation. |
| `--ipc` error | editor scroll sync is Markdown/RST-only and needs an interactive preview; agents should use `--control` instead. |
| `no control socket for …` | the pane predates control support or was opened with `--no-control`: `open FILE --reopen`. |
| tint looks too strong | lower `--alpha` (default 0.22, max 0.45) or pick a darker colour. |
| `docp ctl` times out | the preview is wedged or was opened without `--control`; check `state`, then `reload` or `--reopen`. |

## Report to the user

Say what opened and where: file name, pane position ("split on the right",
"maximized"), page number for PDFs, and that it reloads on save. Mention
failures verbatim (capability errors, missing binary) instead of retrying
silently, and confirm the close when asked to tidy up.
