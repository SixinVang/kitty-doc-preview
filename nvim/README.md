# docp.nvim

Live [docp](../../README.md) preview for Markdown and reStructuredText in a Rex
split, with bidirectional scroll sync. Any file docp opens as a flow document
(`.md`, `.markdown`, `.rst`, `.rest`) works; no extra configuration is needed.

Requires Neovim 0.10+ (uses `vim.system`, `vim.uv`) and
[Rex](https://github.com/tfcace/rex): the preview pane is opened with
`rex split`, so `REX_BLOCK` must be set (it is inside a Rex terminal).
`REX_SESSION` is used when present; current Rex only exports `REX_BLOCK`, so
the plugin resolves the session with `rex block inspect "$REX_BLOCK" --json`.

## Install

This plugin ships inside the docp repository, under `nvim/`. Source of truth:
<https://github.com/SixinVang/kitty-doc-preview>

lazy.nvim installs the plugin and builds the `docp` binary for you:

```lua
{
  "SixinVang/kitty-doc-preview",
  name = "docp",
  lazy = false, -- config() adds nvim/ to 'runtimepath'
  build = "cargo build --release",
  config = function(plugin)
    vim.opt.rtp:append(plugin.dir .. "/nvim")
    require("docp").setup({ docp_bin = plugin.dir .. "/target/release/docp" })
  end,
}
```

The first `build` compiles the Rust workspace (MuPDF included, a few minutes);
rebuild after updates with `:Lazy build docp`. If `docp` is already on `PATH`,
drop `build` and pass `docp_bin = "docp"`.

Standalone binary (optional; see the main
[README install section](../../README.md#install) for updating and
uninstalling):

```sh
cargo install --git https://github.com/SixinVang/kitty-doc-preview docp
```

Without a plugin manager, clone the repo, add its `nvim/` directory to
`runtimepath` before plugins load, and build the binary:

```lua
vim.opt.rtp:append(vim.fn.expand("~/src/kitty-doc-preview/nvim"))
require("docp").setup({ docp_bin = "docp" })
```

## Commands

| command | effect |
|---|---|
| `:DocpPreview` | open a preview pane for the current buffer (closes a previous one) |
| `:DocpClose` | close the pane, the socket and the IPC client |
| `:DocpToggle` | preview if closed, close if open |
| `:DocpGoto [line]` | scroll the preview to `line`, or to the cursor line |
| `:DocpHighlight [text]` | tint `text` in the preview; without an argument use the Visual selection (one mark per non-empty line) or the word under the cursor |
| `:DocpClear` | remove every preview highlight, including the search hit |
| `:DocpState` | print the preview's page/line/highlight state as JSON |

Opt-in: no preview opens automatically and no autocmds exist until
`:DocpPreview`. Autocmds are buffer-local (`WinScrolled`, `CursorMoved`,
`CursorMovedI`, `BufWritePost`); the pane is closed on `VimLeavePre`.

## Options

```lua
require("docp").setup({
  docp_bin = "docp",   -- name on PATH or an absolute path (lazy: plugin.dir.."/target/release/docp")
  docp_args = {},      -- extra docp flags, before --ipc
  ratio = 50,          -- percent of the Rex split given to the preview
  debounce = 40,       -- ms between an editor scroll and its sync message
  takeover_ms = 120,   -- ms a preview-driven scroll suppresses editor echo
  highlight_color = "#f5c451", -- :DocpHighlight tint colour (#rgb or #rrggbb)
  highlight_alpha = 0.22,      -- wash opacity; docp caps it at 0.45
})
```

## How sync behaves

- Editor -> preview: the top visible line (`line("w0")`) is sent; the preview
  jumps to the block containing that line.
- Preview -> editor: scrolling the preview puts the top block's first line at
  the top of the window (`nvim_win_set_cursor` + `zt`).
- v1 sync is **block granular**; see
  [ARCHITECTURE §5.4](../../docs/ARCHITECTURE.md).
- Rendering still reloads on save. Saving resends the top line so the preview
  re-anchors.
- Anti-loop: a preview scroll sets `applying_until` (default 120 ms) so the
  editor does not echo it back; the preview never echoes editor-driven
  scrolls.

## Socket

`vim.fn.stdpath("run") .. "/docp-<bufnr>.sock"` (short enough for the 104-byte
Unix socket limit). The same socket accepts the native control commands, so an
agent can drive a preview opened from Neovim with
`docp ctl --socket <that path> state` (or `goto`/`highlight`/`clear`) while the
editor keeps its scroll sync. docp is the server: it unlinks a stale socket at
startup and removes it on exit; the plugin retries the connect for a few seconds while
docp starts.
