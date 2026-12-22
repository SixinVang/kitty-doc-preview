mod caps;
mod cat;
mod clipboard;
mod config;
mod ctl;
mod docparse;
mod imgview;
mod input;
mod ipc;
mod links;
mod mdview;
mod pagedview;
mod screen;
mod search;
mod srcmap;
mod typstview;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use config::{CliOverrides, Config};
use docmodel::Theme;
use std::io::IsTerminal;
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "docp",
    version,
    about = "Preview PDFs, images, Markdown, reStructuredText and Typst in kitty-graphics terminals (Rex)"
)]
struct Cli {
    /// File to preview
    file: Option<PathBuf>,
    /// Config file (default: ~/.config/docp/config.toml)
    #[arg(long, value_name = "PATH")]
    config: Option<PathBuf>,
    /// Color theme: terminal, dark or light
    #[arg(long, value_name = "NAME")]
    theme: Option<String>,
    /// Family for headings and pixel text
    #[arg(long, value_name = "FAMILY")]
    font_sans: Option<String>,
    /// Family for code and diagram labels
    #[arg(long, value_name = "FAMILY")]
    font_mono: Option<String>,
    /// Font file to use for sans text
    #[arg(long, value_name = "PATH")]
    font_sans_file: Option<String>,
    /// Font file to use for monospace text
    #[arg(long, value_name = "PATH")]
    font_mono_file: Option<String>,
    /// Emoji family for pixel text (defaults to the best installed one).
    #[arg(long, env = "DOCP_FONT_EMOJI")]
    font_emoji: Option<String>,
    /// Font file backing `--font-emoji`.
    #[arg(long, env = "DOCP_FONT_EMOJI_FILE")]
    font_emoji_file: Option<String>,
    /// Text column width cap, in cells (0 or omitted = fill panel)
    #[arg(long, value_name = "CELLS")]
    max_width: Option<usize>,
    /// Print detected capabilities and the effective config, then exit
    #[arg(short, long)]
    info: bool,
    /// Render to stdout instead of the alternate screen (no interactivity)
    #[arg(long)]
    cat: bool,
    /// PDF or Typst page to start on (1-based)
    #[arg(long, value_name = "N")]
    page: Option<usize>,
    /// Source line to scroll to (1-based; Markdown/reStructuredText and Typst)
    #[arg(long, value_name = "N")]
    line: Option<usize>,
    /// Tint every match of TEXT on open (PDF, Markdown and Typst)
    #[arg(long, value_name = "TEXT")]
    highlight: Option<String>,
    /// Unix socket for editor scroll sync (Markdown/reStructuredText and Typst)
    #[arg(long, value_name = "PATH")]
    ipc: Option<PathBuf>,
    /// Unix socket for agent control (goto/highlight/state, PDF, flow documents and Typst)
    #[arg(long, value_name = "PATH")]
    control: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
enum CaseChoice {
    Smart,
    Sensitive,
    Insensitive,
}

impl CaseChoice {
    fn ipc(self) -> ipc::Case {
        match self {
            CaseChoice::Smart => ipc::Case::Smart,
            CaseChoice::Sensitive => ipc::Case::Sensitive,
            CaseChoice::Insensitive => ipc::Case::Insensitive,
        }
    }
}

#[derive(Subcommand)]
enum CtlCmd {
    /// Put a PDF page, or a flow-document source line, at the top
    Goto {
        /// 1-based PDF page
        #[arg(long, value_name = "N")]
        page: Option<usize>,
        /// Fraction of the page height to land on (0.0–1.0)
        #[arg(long, value_name = "FRAC")]
        pos: Option<f32>,
        /// 1-based flow-document source line
        #[arg(long, value_name = "N")]
        line: Option<usize>,
    },
    /// Tint every match of TEXT (repeat --mark for several phrases)
    Highlight {
        /// Text to highlight; shorthand for one --mark
        text: Option<String>,
        /// TEXT=#rrggbb, repeatable
        #[arg(long, value_name = "TEXT=COLOR", action = clap::ArgAction::Append)]
        mark: Vec<String>,
        /// Colour for the positional TEXT
        #[arg(long, default_value = "#f5c451", value_name = "HEX")]
        color: String,
        /// Wash opacity, 0.05–0.45 (capped so text stays readable)
        #[arg(long, default_value_t = ipc::DEFAULT_ALPHA, value_name = "FRAC")]
        alpha: f32,
        #[arg(long, value_enum, default_value_t = CaseChoice::Smart)]
        case: CaseChoice,
        /// Do not move the viewport to the first match
        #[arg(long)]
        no_jump: bool,
    },
    /// Remove every highlight (agent tints and the search highlight)
    Clear,
    /// Print the current page/line and highlight counts as JSON
    State,
    /// Reopen the file in place
    Reload,
    /// Send a raw JSON message (for protocol features without a flag)
    Raw { json: String },
}

#[derive(Copy, Clone, PartialEq, Eq, ValueEnum)]
enum ThemeChoice {
    Terminal,
    Dark,
    Light,
}

#[derive(Subcommand)]
enum Command {
    /// Generate a test image
    GenTest {
        path: PathBuf,
        /// Generate a tall image (exercises vertical tiling)
        #[arg(long)]
        tall: bool,
    },
    /// Send a command to a running preview's control socket
    Ctl {
        /// Control socket the preview was started with (`--control`)
        #[arg(long, value_name = "PATH")]
        socket: PathBuf,
        /// Milliseconds to wait for a reply
        #[arg(long, default_value_t = 1000, value_name = "MS")]
        timeout: u64,
        /// Print nothing; the exit status still reports success
        #[arg(long)]
        quiet: bool,
        #[command(subcommand)]
        cmd: CtlCmd,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Some(Command::GenTest { path, tall }) => return gen_test(&path, tall),
        Some(Command::Ctl {
            socket,
            timeout,
            quiet,
            cmd,
        }) => {
            return run_ctl(
                &socket,
                &cmd,
                std::time::Duration::from_millis(timeout),
                quiet,
            )
        }
        None => {}
    }

    let mut config = Config::load(cli.config.as_deref())?;
    config.apply_cli(&CliOverrides {
        theme: cli.theme.clone(),
        font_sans: cli.font_sans.clone(),
        font_mono: cli.font_mono.clone(),
        font_sans_file: cli.font_sans_file.clone(),
        font_mono_file: cli.font_mono_file.clone(),
        font_emoji: cli.font_emoji.clone(),
        font_emoji_file: cli.font_emoji_file.clone(),
        max_width: cli.max_width,
    });
    // Fonts must be configured before the first render loads them.
    render_md::fonts::configure(config.font_spec());

    let caps = caps::detect(300).context("probing terminal capabilities")?;
    if cli.info {
        println!("{caps:#?}");
        println!("{config:#?}");
        match config::Config::source(cli.config.as_deref()) {
            Some((path, true)) => println!("config: {} (loaded)", path.display()),
            Some((path, false)) => {
                println!("config: {} (not found: using defaults)", path.display())
            }
            None => println!("config: none (using defaults)"),
        }
        println!(
            "fonts: sans={} display={} mono={}",
            render_md::fonts::sans_family(),
            render_md::fonts::display_family(),
            render_md::fonts::mono_family()
        );
        println!(
            "fonts: emoji={}",
            render_md::fonts::emoji_family().unwrap_or("(none)")
        );
        let n = render_md::highlight::syntax_count();
        println!(
            "highlight: {} syntaxes{}",
            n,
            if n == 0 {
                " (built without the `syntaxes` feature)"
            } else {
                ""
            }
        );
        return Ok(());
    }

    let Some(file) = cli.file else {
        bail!("no file given; try `docp image.png`, `docp --info` or `docp gen-test out.png`")
    };
    if !file.exists() {
        bail!("no such file: {}", file.display());
    }

    let theme = resolve_theme(config.theme.name.as_deref(), &caps)?;
    let kind = caps::kind(&file);
    // Markdown/reStructuredText are the flow documents: line-addressed.
    // Typst is line-addressed too, and also has pages.
    let flow = matches!(kind, caps::Kind::Markdown | caps::Kind::Typst);
    let paged = matches!(kind, caps::Kind::Pdf | caps::Kind::Typst);
    if cli.ipc.is_some() && !flow {
        bail!(
            "--ipc (editor scroll sync) is only supported for Markdown/reStructuredText and Typst previews"
        );
    }
    if cli.line.is_some() && !flow {
        bail!(
            "--line is only supported for Markdown/reStructuredText and Typst previews; use --page for PDFs"
        );
    }
    if cli.page.is_some() && !paged {
        bail!("--page is only supported for PDF and Typst previews; use --line for Markdown");
    }
    if cli.highlight.is_some() && kind == caps::Kind::Image {
        bail!("--highlight is only supported for flow-document, PDF and Typst previews");
    }
    if cli.control.is_some() && kind == caps::Kind::Image {
        bail!("--control is only supported for flow-document, PDF and Typst previews");
    }
    if cli.cat || !std::io::stdout().is_terminal() {
        if cli.ipc.is_some() || cli.control.is_some() || cli.highlight.is_some() {
            bail!("--ipc, --control and --highlight need an interactive preview; drop --cat");
        }
        return cat::run(
            &file,
            kind,
            &caps,
            &theme,
            config.layout.max_width,
            &config.typst,
        );
    }
    if !caps.graphics {
        bail!("terminal does not support the kitty graphics protocol");
    }

    match kind {
        caps::Kind::Image => imgview::run(&file, caps),
        caps::Kind::Markdown => mdview::run(
            &file,
            caps,
            theme,
            mdview::Options {
                max_width: config.layout.max_width,
                line: cli.line,
                highlight: cli.highlight.as_deref(),
                ipc: cli.ipc.as_deref(),
                control: cli.control.as_deref(),
            },
        ),
        caps::Kind::Pdf => pagedview::run(
            &file,
            caps,
            theme,
            pagedview::Options {
                page: cli.page,
                pos: None,
                highlight: cli.highlight.as_deref(),
                ipc: cli.ipc.as_deref(),
                control: cli.control.as_deref(),
                max_width: config.layout.max_width,
            },
        ),
        caps::Kind::Typst => typstview::run(
            &file,
            caps,
            theme,
            typstview::Options {
                page: cli.page,
                line: cli.line,
                highlight: cli.highlight.clone(),
                ipc: cli.ipc.clone(),
                control: cli.control.clone(),
                typst: config.typst,
                max_width: config.layout.max_width,
            },
        ),
    }
}

/// Build an IPC command from the `docp ctl` CLI and send it.
fn run_ctl(
    socket: &std::path::Path,
    cmd: &CtlCmd,
    timeout: std::time::Duration,
    quiet: bool,
) -> Result<()> {
    use ipc::{Command as IpcCommand, Goto, Mark};
    let command = match cmd {
        CtlCmd::Goto { page, pos, line } => match (page, line) {
            (Some(page), None) => IpcCommand::Goto(Goto::Page {
                page: *page,
                pos: *pos,
            }),
            (None, Some(line)) => IpcCommand::Goto(Goto::Line { line: *line }),
            _ => bail!("goto needs exactly one of --page or --line"),
        },
        CtlCmd::Highlight {
            text,
            mark,
            color,
            alpha,
            case,
            no_jump,
        } => {
            let mut marks = Vec::new();
            if let Some(text) = text {
                marks.push(Mark {
                    text: text.clone(),
                    case: case.ipc(),
                    color: Some(
                        docmodel::Rgb::parse(color)
                            .with_context(|| format!("bad colour {color:?}"))?,
                    ),
                    alpha: alpha.clamp(0.05, ipc::MAX_ALPHA),
                });
            }
            for spec in mark {
                let (text, color) = spec
                    .rsplit_once('=')
                    .with_context(|| format!("expected TEXT=#rrggbb, got {spec:?}"))?;
                if text.is_empty() {
                    bail!("empty text in --mark {spec:?}");
                }
                marks.push(Mark {
                    text: text.to_string(),
                    case: case.ipc(),
                    color: Some(
                        docmodel::Rgb::parse(color)
                            .with_context(|| format!("bad colour {color:?}"))?,
                    ),
                    alpha: alpha.clamp(0.05, ipc::MAX_ALPHA),
                });
            }
            if marks.is_empty() {
                bail!("highlight needs TEXT or at least one --mark TEXT=COLOR");
            }
            IpcCommand::Highlight {
                marks,
                jump: !no_jump,
            }
        }
        CtlCmd::Clear => IpcCommand::Clear,
        CtlCmd::State => IpcCommand::State,
        CtlCmd::Reload => IpcCommand::Reload,
        CtlCmd::Raw { json } => {
            // Parse first so a typo fails before touching the socket.
            let _: serde_json::Value =
                serde_json::from_str(json).with_context(|| format!("bad JSON: {json:?}"))?;
            return ctl::send_raw(socket, json, timeout, quiet);
        }
    };
    ctl::run(socket, &command, timeout, quiet)
}

fn resolve_theme(name: Option<&str>, caps: &caps::Caps) -> Result<Theme> {
    match name.unwrap_or("terminal") {
        "terminal" => Ok(caps.terminal_theme.clone()),
        "dark" => Ok(Theme::dark_default()),
        "light" => Ok(Theme::light_default()),
        other => bail!("unknown theme {other:?}; expected terminal, dark or light"),
    }
}

fn gen_test(path: &std::path::Path, tall: bool) -> Result<()> {
    let (w, h) = if tall { (600u32, 9000u32) } else { (1280, 800) };
    let mut img = image::RgbaImage::new(w, h);
    for y in 0..h {
        for x in 0..w {
            let r = (x * 255 / w) as u8;
            let g = (y * 255 / h) as u8;
            let b = ((x + y) % 256) as u8;
            img.put_pixel(x, y, image::Rgba([r, g, b, 255]));
        }
    }
    // white grid + dark bars so tiling seams and scaling are easy to see
    for y in (0..h).step_by(100) {
        for x in 0..w {
            img.put_pixel(x, y, image::Rgba([255, 255, 255, 255]));
        }
    }
    for x in (0..w).step_by(100) {
        for y in 0..h {
            img.put_pixel(x, y, image::Rgba([255, 255, 255, 255]));
        }
    }
    for k in 0..10 {
        let y0 = 40 + k * 90;
        for y in y0..(y0 + 40).min(h) {
            for x in 40..w.saturating_sub(40) {
                img.put_pixel(x, y, image::Rgba([32, 32, 32, 255]));
            }
        }
    }
    img.save(path)
        .with_context(|| format!("save {}", path.display()))?;
    println!("wrote {} ({w}x{h})", path.display());
    Ok(())
}

#[allow(dead_code)]
fn _theme_choice(_c: ThemeChoice) {}
