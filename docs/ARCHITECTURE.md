# docp 架构设计

> kitty 图形协议终端（macOS + Rex）上的 PDF / 图片 / Markdown / reStructuredText / Typst 预览器。
> Rust 实现，大量代码继承自 tkmp（MIT，同作者生态）。
> 因链接 mupdf（AGPL-3.0），本项目按 AGPL-3.0-or-later 开源（见根目录 LICENSE）；第三方组件清单见 THIRD_PARTY.md。

## 0. 目标与非目标

**目标**
- 在 Rex 分屏里跟随文件变化实时预览：`rex split -- docp plan.md`
- 一套引擎覆盖所有格式：PDF / 图片 / Markdown / reStructuredText / Typst 统一滚动 / 缩放 / 搜索 / 链接 / 复制体验
- 零外部依赖：无 Node、无浏览器、无 poppler CLI、无系统字体要求（内嵌字体 + 系统字体兜底）、无 typst CLI
- 性能预算：冷启动 < 100ms；翻页 < 50ms；纯滚动 < 8ms/帧；md 编辑到出帧 < 30ms

**非目标（现阶段）**
- tmux / Linux / Windows 支持（代码不主动排斥，但不投入）
- EPUB / DJVU / office 文档
- 编辑能力
- Typst 包网络下载（`@preview/...` 只读本地缓存，无 TLS/HTTP 客户端）

## 1. 总览

```
┌────────────────────────────────────────────────────────────────┐
│ docp (CLI/TUI)                                                 │
│  参数解析 → 终端能力探测 → 打开文档 → 事件循环 + 画笔           │
├────────────────────────────────────────────────────────────────┤
│ termui          raw mode / alt-screen / 输入解析(crossterm)     │
│                 cell 像素探测(ioctl → CSI 16t → 默认)           │
│                 SGR/OSC8/OSC52、BSU/ESU 同步更新                │
├────────────────────────────────────────────────────────────────┤
│ kgp (kitty graphics)                                           │
│                 能力查询(a=q+DA1, e=T,U=1 特性查询)             │
│                 传输(t=d 分块 base64；t=f 文件为可选优化)       │
│                 Unicode placeholder 编码(U+10EEEE+变音符)       │
│                 垂直分块(>280 行切多 placement)                 │
│                 a=p,U=1 终端侧缩放 / a=d 删除 / id 分配         │
├────────────────────────────────────────────────────────────────┤
│ view (引擎核心，不 touch 终端，可 headless bench)               │
│   FlowView(md) │ PagedView(pdf/typst/image)                      │
│   视口/滚动/缩放/锚定 · 行级 dirty diff · media 生命周期        │
├────────────────────────────────────────────────────────────────┤
│ docmodel       Row = Text(Line{cells,fill}) | Image{media_id}   │
│                 CJK 折行/禁则/中西文间距 · 主题                 │
├───────────────┬────────────────────┬───────────────────────────┤
│ render-md     │ render-img         │ render-pdf                │
│ pulldown-cmark│ image/SVG 解码+缩放│ mupdf 视口分块光栅化       │
│ + RST 解析    │ SVG→resvg          │ 文本层/大纲/链接/搜索      │
│ → 文本块(SGR) │ 动图帧             │ 高亮矩形合成进 tile        │
│ Mermaid(QuickJS+resvg) │                    │                           │
│ 大字标题光栅   │                    │ LRU+相邻页预取            │
│ 代码高亮(syntect+bat 语法) │ 公式(ratex)                       │
├───────────────┴────────────────────┴───────────────────────────┤
│ render-typst：typst 0.14.2 编译 → PagedDocument                 │
│   整页光栅 LRU + 带裁剪 + BandMark · 文本层/搜索/源码映射/大纲  │
└────────────────────────────────────────────────────────────────┘
```

关键原则：**像素只传一次，之后一切靠文本网格**。图片用 Unicode placeholder 挂在文本网格里，滚动/重绘/resize 由终端自己完成，我们只 diff 文本行。

## 2. Crate 划分与 tkmp 复用映射

```
kitty-doc-preview/
├─ Cargo.toml              # workspace
├─ crates/kgp/             # kitty graphics 协议库（可独立发布）
├─ crates/termui/          # 终端 UI 基础设施
├─ crates/docmodel/        # 统一文档模型 + 文本排版
├─ crates/render-md/       # markdown 混合渲染
├─ crates/render-pdf/      # PDF 后端（mupdf）
├─ crates/render-typst/    # Typst 后端（typst 0.14.2：world / raster / text）
├─ crates/render-img/      # 图片后端
└─ crates/docp/            # 前端：CLI/TUI/bench
```

| tkmp 源文件 | 去向 | 说明 |
|---|---|---|
| `src/kitty.rs` (110) | kgp | 原样迁移 + 扩展（能力查询、分块、t=f） |
| `src/term.rs` (163) | termui | 尺寸/cell 探测、raw mode |
| `src/text.rs` (444) | docmodel | Line/Cell/Attrs，加 CJK 折行 |
| `src/theme.rs` (124) | docmodel | 终端配色查询 + 主题 |
| `src/fonts.rs` (168) | render-md(共享) | 内嵌字体 + fontdb 系统字体 |
| `src/raster.rs` (205) | render-md | 大字标题、resvg 画布（cell 整数倍） |
| `src/pele.rs`+`svgflat.rs` (341) | render-md | Mermaid（QuickJS 内嵌 Pele） |
| `src/math.rs` (新增) | render-md | LaTeX：RaTeX 布局 → SVG（字形转路径）→ resvg；行内公式降级为 Unicode |
| `src/doc.rs` (452) | render-md | 解析 → 块模型 |
| `src/app.rs` (883) | docp | 事件循环/画笔/diff，改造支持 PagedView |
| `src/bench.rs` (151) | docp | headless 计时 |

约 3.0k 行里 ~2.5k 直接复用。

Typst 支持是纯新增代码（无 tkmp 对应）：`crates/render-typst` 的
`world`（自定义 `typst::World` + 编译会话）/ `raster`（整页与带光栅）/
`text`（文本层、搜索、源码映射），加上 `crates/docp` 里的 `PagedBackend`
抽象与 `typstview` 适配层，见 §5.3–§5.5。

## 3. 统一文档模型

一切格式最终产出同一种**显示列表**，view 和画笔对格式无感知：

```rust
enum Row {
    Text(Line),                            // styled cells + OSC8 链接 + 行填充色
    Image { media_id: u32, row: u16, cols: u16 },  // placeholder 行
}
struct Line { cells: Vec<Cell>, fill: Option<Rgb> }
struct Cell  { text: String, attrs: Attrs, url: Option<String> }

struct Media {
    id: u32,                 // 随机起点，原子递增（避免与其它程序冲突）
    key: Hash,               // 内容哈希：媒体去重与缓存键
    cols: u16, rows: u16,    // 占位尺寸（cell 单位）
    state: MediaState,       // Requested / Transmitting / OnScreen
    png: Option<Arc<Vec<u8>>>,
}
```

两种视图状态共享同一画笔：

- **FlowView**（markdown）：无限滚动的块流。`relayout(width)` 只重排受影响块（块级哈希 diff）。
- **PagedView**（PDF / Typst / 单图）：页序列 + 页分隔行 + 页码行。每页高度 = 视口宽下的 cell 行数，`scroll_y` 全文档连续，页码/行号双向换算。文档本身藏在 `PagedBackend` trait 后面（`docp/src/pagedview.rs`，契约见 `docs/paged-backend.md`），同一个引擎驱动 PDF 与 Typst。

## 4. 终端后端（kgp）

### 4.1 能力探测（启动时一次性）

```
1. ioctl TIOCGWINSZ → rows/cols/像素；ws_xpixel=0 时 fallback CSI 14t
2. CSI 16t → 单 cell 像素尺寸（失败用像素/cols 估算，再失败默认 8×16）
3. \x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\ + \x1b[c   → 图形协议是否支持
4. \x1b_Ga=q,i=32,e=T,U=1\x1b\                          → Unicode placeholder 支持
5. 探测 t=f：\x1b_Gi=33,a=q,t=f,f=100,S=..;<b64 缓存路径>\x1b\ → 文件传输可用性
```

Rex 的 `TERM=xterm-256color` 无信息量，**一律靠查询，不猜 TERM**（tkmp 已验证此路径）。

### 4.2 图片传输与放置

- 传输：`a=T,U=1,f=100,i=id,p=1,c=cols,r=rows,q=2,m=..` + base64 PNG 4096 分块（默认）；`t=f` 文件传输作为探测通过后的快路径（大 PDF tile 明显省 base64 开销）。
- 放置：placeholder 行 = `\e[38;2;r;g;bm` + `U+10EEEE` + 变音符(row,col) + 后续 cell 继承。图片 ID 走前景色（24bit）。
- **297 行上限**：变音符表长度限制单 placement 高度。> 280 行的图（长截图、放大后的 PDF 页）垂直切成多个 media，相邻摆放，对上层透明（`render-pdf`/`render-img` 负责 tile 化）。
- resize：先 `a=p,U=1,i=id,c,r` 让终端用已有像素立即重采样（零延迟），80ms 尺寸稳定后再按新像素密度重光栅重传（防抖，tkmp 已验证）。
- 删除：滚出视口 + LRU 淘汰的 media 发 `a=d,d=I,i=id`；帧内先删后传避免配额抖动（kitty 配额 320MB/缓冲）。
- 每帧输出包在 `ESC[?2026h … ESC[?2026l`（同步更新）里，Rex 支持（tkmp 在用）。

### 4.3 帧绘制流水

```
view.compute_visible(scroll, size)
  → 与上一帧行级 diff（只有变更行重写）
  → media 集合 diff：新增→传输作业；消失→删除
  → [BSU] 删除序列 + 传输序列 + 文本/placeholder 行 [ESU]
  → 单次 write 刷出
```

## 5. 格式后端

### 5.1 render-img（最简单，M0 先行）

PNG/JPEG/WebP/GIF/BMP/TIFF + SVG（resvg）。
- 解码 → 按视口宽度缩放（物理像素，cell 整数倍画布）→ PNG 编码（flate2/zlib）→ media
- GIF/WebP 动图：M3 用 `a=f` 帧协议做终端驱动播放（协议原生支持 gap 与循环，客户端不用留活）
- 单图 = 一页 PagedView；EXIF 方向修正；超大图 tile 化

### 5.2 render-md（混合渲染）

| 块类型 | 路径 | 可搜索/复制 |
|---|---|---|
| 正文/列表/引用/行内样式 | 文本 + SGR | ✅ |
| 代码块 | 文本 + syntect 高亮（bat 的 213 种语法，`two-face`；围栏名宽容解析：别名/扩展名/语法名/scope/shebang） | ✅ |
| GFM 表格 | 文本 + box-drawing（CJK 对齐） | ✅ |
| YAML frontmatter | 文本属性卡片（yaml-rust2 解析；嵌套键展平，坏 YAML 退回高亮代码块） | ✅ |
| 链接 | 文内 `#标题` 锚点跳转（GitHub slug，重复加 `-1`）；相对路径转绝对 `file:` OSC8，`.md` 在同窗打开并可回退；其余交给系统 | ✅ |
| H1/H2 大字标题 | 像素（内嵌 Inter/系统 CJK 字体光栅） | ❌（可切 `--flat-headings`） |
| 图片 | 像素（内容哈希缓存，宽度自适应） | ❌ |
| Mermaid | 像素：Pele(QuickJS 内嵌) 布局 → resvg 光栅 | ❌ |
| 数学公式 | 像素（行间 `$$…$$`/`.. math::`：RaTeX → SVG → resvg；行内 `$…$`/`:math:` 转 Unicode 文本） | 行内 ✅ / 行间 ❌ |

要点：**默认路径是文本**，只有"等宽网格表达不了的东西"才进像素。md 编辑时块级 xxhash diff 保证只重光栅变化的块（tkmp 实测 19ms）。

### 5.3 render-pdf（mupdf）

```rust
trait PdfBackend {          // 抽象留给未来 pdfium 备胎，先只写 mupdf
    fn page_count(&self) -> usize;
    fn page_size(&self, p: usize) -> (f32, f32);                  // pt
    fn render(&self, p: usize, clip: PxRect, zoom: f32, hl: &[HlRect]) -> Rgba;
    fn text(&self, p: usize) -> Arc<PageText>;                    // span+rect 缓存
    fn outline(&self) -> Vec<OutlineNode>;
    fn links(&self, p: usize) -> Vec<Link>;
}
```

> 实际落地的是 `docp/src/pagedview.rs` 里的 `PagedBackend`（契约见
> `docs/paged-backend.md`）：`open` / `meta` / `page_hash` / `render_band` /
> `search` / `reload` / `status`，页尺寸统一用 pt，命中/标记统一转成
> `render_pdf::{Hit, Mark, Meta}`。PDF（`render_pdf::Pdf`）和 Typst（`typstview`）
> 各实现一份，paged 引擎用 `pagedview::run_backend::<B>` 泛型驱动，见 §5.5。

**视口分块光栅化**（性能核心，M2 已实现）：
- 页宽 = 视口 cell 宽 → 物理像素宽；缩放 = 像素宽/页宽 pt（fit-width 默认，`z/Z` 缩放倍率）
- 只光栅化**可见矩形 ± 半屏预取**，输出 ≤280 行的 tile；缓存键 `(page, zoom, tile_idx, px_w)`
- 实现：`render-pdf` 只暴露 `render_band(page, scale, x0, y0, w, h)`，用 draw device 的
  pixmap 边界裁剪，不整页光栅化；tile 高 64 行 + 1 行裁剪余量，LRU 32 项并设 48M 像素
  预算，跨页 ±1 预取。实测 2170×2048 px tile（含 PNG 编码）约 10–15 ms。`z/Z` 改变
  scale 后按 x 中心锚定，水平用 `h/l` 平移（不放大旧位图）。
- **放置（平滑滚动）**：tile 用 `a=t` 只传输不显示，再用 `a=p` + `x/y/w/h` 源裁剪放到
  `c×r` cell 盒。滚动量拆成整数行 + `frac` 像素；`frac` 只改 placement 的源裁剪，
  不重传像素、不重绘文本 → **亚 cell 平滑滚动**。每帧只发 2–3 条 placement；tile 多
  光栅化底部一行作为 `frac` 余量。placement id 固定，同 `(image, placement)` 原位覆盖；
  离开视口时 `a=d,d=i,p=1` 删除 placement，图像留在缓存里。
- mupdf `Document` 非 Sync：**单一渲染线程持有文档**，主线程投递 job（channel），结果带 media id 回主线程。text/outline 提取在同线程做首次缓存。实测单 tile 10–20ms，足够；不够再开多文档副本分片
- **依赖坑**：`mupdf` crate 默认开 `js` feature，会把 MuPDF 自带 MuJS 编进来；
  它与 Mermaid 用的 rquickjs 同名 `js_malloc/js_free/...` 冲突，链出来的
  Mermaid 路径直接 bus error。`render-pdf` 必须
  `mupdf = { version = "0.8", default-features = false, features = ["base14-fonts"] }`。
- 相邻页 ±1 低优先级预取（rayon 不适用于 mupdf，用自建小线程池）

**文本层**：
- `PageText { spans: Vec<{text, rect, font, size}> }` 每页一次提取，全局缓存
- **搜索**：后台线程跨页子串匹配（忽略大小写 + 可选 CJK 空格折叠），结果 `(page, char_range, rect)`；`n/N` 跳转
- **高亮**：命中/选中矩形**画进 tile 光栅**（render 时叠加半透明矩形，PNG 编码前），不依赖终端叠加能力
- **链接**：鼠标点击 → cell 坐标 → 页坐标 → 命中 link rect → 内部跳页或 `open`（macOS）
- **复制**：SGR 1006 鼠标 + PageText 命中做字符级选择（选择高亮同样画进 tile），`y` → OSC52 剪贴板
- **大纲**：`t` 弹出目录浮层（文本行，回车跳转）

### 5.4 编辑器同步与 agent 控制（Neovim + Rex + docp ctl）

预览是 IPC 服务端，编辑器/agent 是客户端，双方用 Unix socket 上的行分隔 JSON。
两个 socket 共用同一套事件通道，用 `Role` 区分：

- `--ipc <socket>`（Editor）：Neovim 滚动同步，回发 `ready`/`top`；Markdown 专用。
- `--control <socket>`（Control）：agent 命令，两者都支持。可以只给 `--control`，
  也可以两个都给（主循环同时 select 两个 receiver）。

```jsonc
// 编辑器 -> 预览
{"v":1,"type":"sync","line":42}     // 视口顶部的源码行（1-based）
{"v":1,"type":"close"}
// 预览 -> 编辑器
{"v":1,"type":"ready","role":"editor"}
{"v":1,"type":"top","line":42,"block":7}

// agent -> 预览
{"v":1,"type":"goto","page":12}                     // PDF/Typst，1-based
{"v":1,"type":"goto","page":12,"pos":0.25}          // 再下移到页面 25% 处
{"v":1,"type":"goto","line":42}                     // Markdown/Typst 源码行
{"v":1,"type":"highlight","text":"foo"}             // 上色不跳转
{"v":1,"type":"highlight","text":"foo","jump":true}
{"v":1,"type":"highlight","marks":[
  {"text":"error","color":"#f7768e","case":"smart","alpha":0.22}
]}
{"v":1,"type":"clear"} | {"v":1,"type":"state"} | {"v":1,"type":"reload"}
// 预览 -> agent
{"v":1,"type":"ready","role":"control"}
{"v":1,"type":"ack","cmd":"goto","page":12,"pages":20}
{"v":1,"type":"state","kind":"pdf","page":12,"pages":20,"pos":0.0,
 "top_row":411,"zoom":1.0,"hits":3,"highlights":[…]}
{"v":1,"type":"error","message":"goto line is only supported for Markdown…"}
```

- **高亮是 tint，不是实心块**：agent 自选颜色，`alpha` 默认 0.22、上限 0.45
  （`ipc::DEFAULT_ALPHA/MAX_ALPHA`）。Markdown 把颜色混进 cell 背景
  （`bg.mix(color, alpha)`，见 `search::painted_line` 的 `marks` 参数）；
  PDF 在 `render-pdf::blend_marks` 里按 alpha 混进 tile 像素，Typst 在
  `render-typst::raster::BandMark` 里做同样的事。这样文字原本的
  前景色不被覆盖，页面也不会被糊成一块。搜索高亮始终叠在 tint 之上。
- **`highlight` 是整体替换**：一次调用给全量 `marks`，视图侧不维护增量协议；
  每个 mark 独立搜索（PDF 每次一个 `Req::Search`，seq 判定过期回复）。
- **`jump`**：Markdown 同步完成；PDF 等第一个 mark 的搜索结果回来后再跳，
  用 `jump_after = seq` 记录。
- `highlight` 立即回 ack（异步光栅化），命中数用 `state` 查询；`goto` ack
  带落点页码，`state` 带 page/pos 或 line/row 以及每个 mark 的命中数，
  `state.kind` 是 backend 名（`pdf` / `typst`）。
- **多客户端**：每个连接一个读线程，写端注册表加锁；`ready`/`top` 只发给
  Editor 角色，ack/state 只回请求方。socket 权限 0600。
- `docp ctl --socket PATH <cmd>` 是内置客户端：写一行，等待 ack/state/error，
  打印紧凑 JSON，超时/错误非零退出；`raw JSON` 透传新命令。

- `docp --ipc <socket> file.md`：仅 Markdown；每次解析保存 `line_starts`，
  `Block.src` 存 pulldown-cmark 的顶层字节范围（`render-md/src/doc.rs`）。
  `docp/src/srcmap.rs` 提供 byte ↔ line、`line -> block`（落在空隙时回退到前一块）
  与 `block -> line`。
- 映射只按**源码行**保存，不缓存块下标：重载会重建 `blocks`/`starts`。
- v1 是**块粒度**：编辑器的行落到包含它的块，预览跳到 `starts[block]`；
  预览上报的是视口顶部块的起始行。块内的富文本/列表会比编辑器略粗，
  这是已知近似（代码块一行一行的精确映射留到 v2）。
- 防回环：编辑器驱动的滚动置 `ipc_scroll`，不回发 `top`；插件应用 `top`
  后设 `applying_until`（默认 120ms），这段时间内的 `WinScrolled` 不再上报。
  本地按键/滚轮会清除 `ipc_scroll`，因此预览端操作总是"赢"。
- 发送节流 33ms 且按行去重；重载后不主动发 `top`（保存来自编辑器，
  插件在 `BufWritePost` 后重发当前行）。
- 线程：socket 读取在专属线程，事件经 channel 进主循环；终端写仍只在主线程。
  `close`/EOF 只丢弃客户端，预览继续运行，插件可以重连。
- socket 路径由插件生成（`stdpath("run") .. "/docp-<bufnr>.sock"`），预览启动时
  清理陈旧文件、退出时删除；agent 侧路径由 skill 的 `docp-pane.sh` 按文档绝对路径
  哈希到 `$XDG_CACHE_HOME/docp/ctl/ctl-<hash>.sock`。
- CLI：`--page N`/`--line N`/`--highlight TEXT` 是打开时的等价快捷方式；
  `--page + --control` 让 PDF 一开就在目标页并可直接接控制命令。

### 5.5 render-typst（Typst 0.14.2）

`.typ` 文件在进程内编译，不调用 `typst` CLI。`crates/render-typst` 分三个模块
（`lib.rs` 里声明）：`world`（world + 编译会话）、`raster`（整页/带光栅）、
`text`（文本层、搜索、源码映射）；`docp/src/typstview.rs` 把它们接进
`PagedView`（`PagedBackend` 适配器，`pagedview::run_backend::<TypstBackend>`）。

**world.rs —— 自定义 `typst::World` 与编译会话**
- 最小 `World`（7 个方法），**不用** tinymist-world：主源文件常驻内存
  （`Source::replace` 增量重解析，`set_main_text` / `set_overlay` 可注入未保存
  缓冲），其它源文件/二进制文件按 root 相对路径读盘并缓存，`refresh()` 清缓存
  重读主文件（之前先读盘，失败则保留旧状态）。`[typst] root` 未配时 root = 主
  源文件所在目录；越出 root 的路径被拒。
- 字体：`typst_kit::fonts::FontSearcher`，内嵌 17 个字体（Libertinus Serif、
  New Computer Modern / Math、DejaVu Sans Mono）总是加载，系统字体默认开
  （`WorldOptions::include_system_fonts`），`[typst] font_paths` 追加目录/文件。
  `Fonts`/`FontSlot` 与标准 `Library` 进程级缓存，重编译不重扫；配了
  `font_paths` 时改为 per-world 扫描（单个文件降级为其父目录，不存在的路径
  忽略，不展开 `~`），不走进程缓存。
  `docs/typst-spike.md` 实测：仅内嵌 1–5 ms，含 ~968 个系统字体 86–120 ms
  （release，一次）。
- 包：`typst-kit` 的 `packages` feature 关闭（不拉 TLS/HTTP），
  `[typst] package_paths` 按 `<root>/<namespace>/<name>/<version>` 本地解析，
  找不到返回 `PackageError::NotFound`。
- `dependencies()` 记录本次编译读到的真实文件，供 watcher 订阅。
- `TypstEngine`：world + 上一份成功的 `PagedDocument` + 每页 hash + 警告 +
  诊断摘要。`open()` 首次编译失败就直接报错；`reload()` 失败时保留上一份文档
  与 hash，`diagnostics()` 给出这次的一行摘要（完整诊断在
  `CompileFailure::diagnostics`）；`page_hash(page)` 供 tile 缓存用；
  `set_overlay`/`clear_overlays` 改内存源并重编译；`today()` 返回 `None`，
  编译结果可复现。

**raster.rs —— 整页光栅 + 带裁剪**
- `typst_render::render(page, pixel_per_pt)` 输出 premultiplied RGBA8 `Pixmap`；
  本模块统一拍平成不透明 straight-alpha RGBA（白底：默认页面填充原样，
  `#set page(fill: none)` 的透明页压到白）。
- `typst-render` 0.14.2 没有 band/clip 入口。`render_band` 走“整页光栅 + 裁剪”，
  而不是构造合成 band `Page`：后者快 1.8–3.8 倍，但字形子像素位置不同，与整页
  裁剪可差 1 个通道值；本实现保证 band 像素与整页裁剪**完全一致**。
- `Raster` 是 `(page hash, scale)` → 整页位图的 LRU（默认 8 页 / 64M 像素）：
  同一页的连续 band 只渲染一次，之后只做像素拷贝（`raster_bench` 实测，150 DPI：
  缓存命中 ~0.1 ms/band，冷启动 ~1.8 ms/页，整页稳态 ~0.4–1 ms/页）。
- 尺寸上限：整页单边 ≤ 32768 px / ≤ 64M 像素，band 单边 ≤ 16384 px / ≤ 64M 像素。
- `BandMark`（页坐标 pt，左上原点）在裁剪后混入 band 像素：搜索命中（当前/普通
  两种黄）或 agent 自定义 `(rgb, alpha)` tint，不是实心覆盖。

**text.rs —— 文本层 / 搜索 / 源码映射**
- `extract_page_text` / `extract_text` / `document_text`：递归走 `Frame` 的
  `FrameItem`（含 `Group` transform），产出带页坐标的 `TextRun`（附 `Span`、
  解析出的 `SourceRange`、所在链接目标）。坐标统一为页点（1/72 in）、左上原点
  y 向下，与 `render_pdf::Hit` 同语义。
- `search(doc, world, needle, case_sensitive)`：按行拼 run，一行内可跨 run
  命中；大小写不敏感时用带映射的小写化保留原字节区间（smartcase 由调用方决定）。
- `jump_from_cursor`（源码行/字节 → 页 + 点）与 `jump_from_click`
  （页点 → `Source{file, offset}` 或 `Url`）直接委托 `typst-ide`，与 Typst 自己
  的 span 处理一致；整行无文本时（空行、纯 `#let`）向后扫到第一个有映射的文本。
- `outline`（从 `introspector` 查 `HeadingElem`，带页号 + 源码行）与
  `page_links`（`FrameItem::Link` 的 URL 矩形）。

**与 docp 的接线**
- `typstview.rs`：`PagedBackend` 适配器（`KIND = "typst"`），把 Typst 结果转成
  `render_pdf::{Meta, Hit, Mark}`；打开时建 `TypstEngine` + `Raster`，
  `render_band` 调 `Raster::render_band`，`search` 调 `text::search`，
  `reload` 调 `TypstEngine::reload`，`page_hash` 用 `TypstEngine::page_hash`，
  `status()` 返回编译诊断摘要（`TypstEngine::diagnostics()`）。
- paged 引擎复用：fit-width、tile 缓存、平滑滚动、缩放、搜索高亮、
  `--page`/`--highlight`/`--control`。`--line N` 在打开时经 `jump_from_cursor`
  换成页位置；`--ipc` 复用同一映射做源码行 ↔ 页位置的同步（按行，不精确到字符）。
- watcher / 重载：主文件与 `dependencies()` 里的文件变化 → 15 ms 防抖 →
  render 线程 `reload`（`refresh` + `compile`）→ 保持页码 + 页内滚动比例 →
  `page_hashes` 更新后只重渲染哈希变了的页（见“缓存”）。
- **页哈希缓存失效**：`PagedBackend::page_hash` 返回 `Some` 时 `TileKey` 把
  `gen` 钉为 0、改以 `page_hash` 做版本（`pagedview::tile_version`），所以重载后
  没变页的 tile 继续命中，变了的页自动缺失重渲染；返回 `None`（PDF）则整份
  文档按 `gen` 全部失效。Typst 的页 hash 用 `xxh3` 算 `Page::hash()`（含 glyph
  span），在同一进程内跨重编译稳定，不是跨进程内容哈希。
- 编译与光栅都在 paged 的 `typst-render` 线程（backend 只活在该线程）；字体扫描
  在建 backend 时做一次，之后共享。
- `--cat`：`text::document_text` 输出纯文本（按页拼接，无 SGR、不进 alt screen）。

**当前限制（明确不做的）**
- 无 `@preview/...` 网络下载；包只能本地 vendored。
- Typst 版本钉死 `=0.14.2`；新语法用不了。
- 页面是整页光栅 + 裁剪，不是矢量分带（MuPDF 是带级裁剪）；透明页压白，主题色
  只作用于 chrome，不作用于页面。
- 交互只限 paged 引擎已有的：滚动 / 翻页 / 缩放 / 平移 / 搜索 / agent 高亮 /
  live reload / 控制 socket。`render-typst::text` 已有 click→源码、链接矩形、
  大纲 API，但 paged 视图还没接：无大纲面板、无点击跳链、无页面文字选择/复制
  （与 PDF 相同）。
- 内嵌字体只有拉丁/数学/等宽；CJK 需系统字体或 `font_paths`。
- 编译错误只显示一行摘要（完整诊断在 `CompileFailure::diagnostics`，摘要经
  `TypstEngine::diagnostics()` 可取，暂无错误面板）。

## 6. 并发模型

```
主线程          渲染线程(mupdf 专属)     raster 池(rayon)        watcher 线程
事件循环          PDF tile job            md: 标题/Mermaid/图      notify + 15ms 防抖
输入/resize      text/outline 提取       img: 解码/缩放/PNG      文件变更事件
滚动/缩放             ↑ job 队列(channel)      ↑ job 队列              ↓
画笔 diff ←───────────┴─────── 结果(channel, 携带 media_id) ←──── 重布局请求
```

- 所有终端写只在主线程（画笔独占 stdout）
- 编辑器同步的 socket 读线程只解析消息并通过 channel 唤醒主循环
- paged 视图（PDF / Typst）另起一个 `{KIND}-render` 线程持有 backend（MuPDF
  `Document` 与 Typst engine 都不是 `Sync`，也把编译/光栅从 UI 线程择出），
  请求/回复走 channel；tile 的 PNG 编码也在那个线程里做
- Engine 不持有终端句柄 → `docp bench` 与未来 `docp serve`（daemon，M4+）复用同一引擎

## 7. 缓存

| 缓存 | 键 | 容量 | 淘汰 |
|---|---|---|---|
| md 媒体 | xxhash(内容+主题+尺寸) | ~64 项 | LRU，删除终端侧数据 |
| PDF tile | (gen, page, tile, px_w, cell_h, x) | 32 tile / 48M px | LRU（可见 tile 不淘汰）；placement 离开视口即删，图像数据保留 |
| PDF 文本层 | page | 全书（纯文本很小） | 不淘汰 |
| Typst tile | (page_hash, page, tile, px_w, cell_h, x) | 32 tile / 48M px | 同 PDF；`page_hash` 取代 `gen`，未变页重载后保留 |
| Typst 整页光栅 | (page hash, scale) | 8 页 / 64M px | LRU（`render-typst::raster::Raster`）；band 从缓存整页裁剪 |
| 终端侧图片 | image id | kitty 配额内 | 主动 a=d |

磁盘缓存（mdv 式重开加速）M3 再议，不进首版。

## 8. 交互（tkmp 键位 + PDF / Typst 扩展）

Typst 页面使用与 PDF 完全相同的 paged 键位（下表 pdf: 开头的项）。

```
j/k ↑↓ 滚动          space/b 翻页/半页       d/u 半页
g/G 首/尾(G=跟随尾)   [/]  md:上/下标题  pdf:上/下页
n/p  pdf:下/上一页(无搜索时)  1-9  跳到 10%..90%    z/Z 缩放(pdf)
h/l  pdf:水平平移(缩放后)   option+j/k pdf:5 行瞬时跳转(不平滑)
/ ?  搜索(前/后, smartcase)  n/N 下一个/上一个匹配(循环)  t  目录(pdf)
y   复制选择(OSC52)    r  强制重载           ctrl-r 重绘
+/-  md: 内容宽度      o  打开指针下的链接    backspace md: 返回上一文档
q   退出               esc 取消提示/选择/搜索高亮
鼠标: 滚轮/拖选(松开即复制)/单击链接跳转
```

## 9. watch / 跟随

- **markdown**：notify(debounce 15ms) → 重解析 → 块哈希 diff → 仅变化的媒体重光栅；滚动锚定（上方行数不变则不动），`G` 开启 tail 跟随
- **PDF**：inode/mtime 变化（latex 重编译）→ 后台重开文档 → 保持 `页码+页高比例`（页数变化则夹紧，缩放和水平位置不变）→ 无感刷新；实现见 `pagedview.rs`，`gen` 世代号丢弃旧文档的在途 tile
- **Typst**：主 `.typ` 及其 `TypstWorld::dependencies()` 里的文件变化（同一 watcher，15ms 防抖）→ render 线程 `TypstEngine::reload`（`refresh` + 重新 `compile`）→ 保持页码 + 页高比例；`page_hash` 未变的页保留旧 tile，变了的页重渲染。编译失败时保留上一份文档，状态栏显示第一条诊断（失败不抛错、不清屏）
- **图片**：同 md 锚定策略

## 10. 降级链与 CLI

```
kitty graphics(U=1) → （无图形 → 纯文本模式）
md: SGR 富文本   pdf/typst: 文本层分页器   img: 半块字符(M2)
非 TTY stdout → plain cat 模式（md 纯文本 / typst 提取的纯文本 / img 跳过）
```

```
docp <file>                 # TUI
docp <file> --page 5        # PDF / Typst 起始页
docp <file> --line 42       # md / typst 源码行（typst 映到页位置）
docp <file> --cat           # 不占屏，直接输出（可接 less）
docp <file> --no-graphics   # 强制纯文本
docp bench <file>           # headless 计时
```

## 11. 关键时序

**启动**：探测(≤3ms) → alt-screen → 打开文档（首屏数据优先，其余后台）→ 首帧 → 事件循环。
**滚动**：输入 → 视口计算 → 行 diff → [BSU]文本/placeholder[ESU]（无像素传输，<8ms）。
**resize**：`a=p,U=1` 全部立即重采样 → 80ms 防抖后重光栅重传替换。
**md 保存**：notify → 15ms 防抖 → diff 布局 → rayon 光栅变化块 → 传输 → 锚定滚动（目标 <30ms）。
**PDF 翻页**：预取命中则 <8ms（placeholder 重排）；未命中 → tile job（10–20ms）。
**Typst 打开**：建 world（字体扫描 1–5ms 仅内嵌 / 85–120ms 含系统字体，release）→ 首次 `compile`（1 页 ~4ms，17 页 ~14ms，80 页 ~59ms，见 `docs/typst-spike.md`）→ 首次整页光栅含 glyph 位图加载（17 页 ~90ms，80 页 ~460ms）→ 首帧；之后整页稳态 ~0.4–1 ms/页，band 命中缓存 ~0.1 ms。
**Typst 保存**：notify → 15ms 防抖 → `refresh` + `compile`（小改动 ~0.1–5ms）→ `page_hash` 比对 → 仅变页重光栅（整页缓存按新 hash 重建）→ 保持页码+页高比例。

## 12. 风险与未决

| 风险 | 缓解 |
|---|---|
| Rex 对 `t=f` 文件传输、`a=f` 动画帧支持未知 | 启动特性探测，全部有 `t=d`/无动画 fallback |
| mupdf 单线程渲染成为瓶颈 | 先测（2170×2048 tile 10–15 ms，够用）；必要时多 Document 实例分片 |
| mupdf 自带 MuJS 与 rquickjs 符号冲突 | 关闭 `mupdf` 默认 feature（`js`），见 §5.3；Mermaid 回归验证 |
| 亚 cell 滚动依赖终端支持 placement 源裁剪/原位覆盖 | Rex（libghostty）实测 178×86、cell 14×32 可用；不支持时退回 cell 级滚动 |
| Rex 先给新 pane 一个 80×24 / 8×16 的占位尺寸，随后才布局成真实尺寸；cell 探测早于布局时，tile 像素纵横比与 placement 不一致，终端按比例缩放会 letterbox（页中间出现一条背景灰带） | `caps::settle()` 在进入界面前等 winsize 稳定并重探 `CSI 16t`；运行中 resize 防抖后由唯一的 tty 读线程 `input::Input::cell()` 重探（避免与键盘读取抢应答），imgview 在主线程直接重探 |
| 大页深缩放 tile 数量爆炸 | 固定 64 行 tile + 像素预算淘汰；只光栅化可见矩形 |
| CJK 在 SGR 文本路径的宽度歧义（emoji/组合字） | unicode-width + 实测校正表；文本路径可复制优先于完美对齐 |
| mupdf-sys 构建慢（首次 ~2min） | 接受；CI 缓存 |
| Typst 依赖图大（~320 crates）+ 内嵌字体，构建变慢、二进制变大；release 增量 LTO 链接 ~28s | 只在 `docp`/`render-typst` 链路上付一次；文档明确告知（README Install）；dev 构建快速 |
| Typst 编译/首渲在 debug 下慢 ~40x（大文档首编译 2.3s、首渲 5.5s） | 文档要求 `--release`；release 数字见 `docs/typst-spike.md`，不承诺固定 30ms |
| `typst-render` 无 band API，只能整页光栅后裁剪；大页高缩放下内存/耗时高于 PDF 带级裁剪 | `Raster` 按 `(page hash, scale)` LRU 8 页/64M px，尺寸硬上限；同一页连续 band 不重渲 |
| Typst 页 hash 依赖进程内 span/FileId，不是跳进程内容哈希 | 只用作进程内 tile 缓存键（跨重载/同进程重编译稳定）；跨进程缓存留待以后用像素 hash |
| `@preview/...` 包 import 无法解析（无网络） | 文档 + `FileError` 诊断（`PackageError::NotFound`）；`package_paths` 支持本地 vendored 包 |
| Typst 编译错误/警告只进状态栏一行 | 保留上一份可渲染文档；完整诊断由 `render-typst` 的 `CompileFailure::diagnostics`/`warnings()` 提供，错误面板留待以后 |
| 内嵌字体无 CJK | 默认扫系统字体（~100ms release）；`[typst] font_paths` 补充；缺字体时退回内嵌字体并可能有缺字警告 |

## 13. 里程碑

- **M0 spike**（先跑通 Rex）：workspace + kgp + termui + render-img 单图显示；验证 t=f 探测
- **M1**：render-md 全量（tkmp 迁移 + syntect + 表格 CJK）+ watch + cat 模式
- **M2**（已完成）：render-pdf：fit-width 视口 tile + 翻页 + 预取 + z/Z + 水平平移；
  像素级平滑滚动；watch 重开；`--page`（图片动图顺延到 M3）
- **M3a**（已完成）：Neovim 插件 `nvim/` + `--ipc` 双向滚动同步（Rex 分屏）
- **M3**：PDF 文本层：搜索/高亮/链接/大纲/OSC52 选择
- **Typst 支持**（分支 `typst-support`）：`render-typst`（`world`/`raster`/`text`）+ `PagedBackend` 抽象 + `typstview` 接入；`.typ` 分页预览、live reload、搜索/高亮、控制 socket；限制见 §5.5（无 `@preview` 网络包、整页光栅+裁剪、无大纲/跳链/选中文面板）
- **M4**：纯文本降级打磨、bench、发布（cargo-brew / install.sh）
