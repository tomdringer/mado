//! Offscreen screenshot of Mado's window chrome.
//!
//! Renders the real `MainWindow` from `ui/main.slint` with Slint's software
//! renderer and fixture data, then writes a PNG. It needs no display or GPU
//! and starts no shells, so the same flags always give the same picture.
//! Use it to look at a UI change before running the app.
//!
//!     cargo run --example ui_shot -- --theme slate --split h --out /tmp/shot.png
//!
//! Run with `--help` for every flag. Terminal panes show fake text drawn with
//! the bundled font; they're a stand-in, not the real terminal renderer.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use slint::platform::software_renderer::{
    MinimalSoftwareWindow, PremultipliedRgbaColor, RepaintBufferType,
};
use slint::platform::{Platform, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};

#[allow(dead_code)]
#[path = "../src/theme.rs"]
mod theme;
#[allow(dead_code)]
#[path = "../src/pane_tree.rs"]
mod pane_tree;

use pane_tree::{PaneTree, SplitDir};

slint::include_modules!();

const USAGE: &str = "\
ui_shot: render Mado's window offscreen to a PNG

  --theme NAME        bundled or user theme (default: slate)
  --size WxH          logical window size (default: 1400x900)
  --scale F           device pixel ratio (default: 2)
  --split MODE        none | h | v | grid (default: h)
  --focus N           index of the focused pane (default: 0)
  --sidebar MODE      open | icons (default: open)
  --right             show the right sidebar
  --top               show the top bar
  --bottom            show the bottom bar (task runner)
  --help-overlay      show the keyboard-shortcut overlay
  --hover X,Y         put the pointer at logical X,Y (shows hover states)
  --out PATH          output file (default: target/ui-shots/<theme>-<split>.png)
";

struct Args {
    theme: String,
    width: f32,
    height: f32,
    scale: f32,
    split: String,
    focus: usize,
    sidebar_icons: bool,
    right: bool,
    top: bool,
    bottom: bool,
    help_overlay: bool,
    hover: Option<(f32, f32)>,
    out: Option<PathBuf>,
}

fn parse_args() -> Args {
    let mut a = Args {
        theme: "slate".into(),
        width: 1400.0,
        height: 900.0,
        scale: 2.0,
        split: "h".into(),
        focus: 0,
        sidebar_icons: false,
        right: false,
        top: false,
        bottom: false,
        help_overlay: false,
        hover: None,
        out: None,
    };
    let mut it = std::env::args().skip(1);
    let fail = |msg: String| -> ! {
        eprintln!("ui_shot: {msg}\n\n{USAGE}");
        std::process::exit(2)
    };
    while let Some(flag) = it.next() {
        let mut value = |name: &str| it.next().unwrap_or_else(|| fail(format!("{name} needs a value")));
        match flag.as_str() {
            "--theme" => a.theme = value("--theme"),
            "--size" => {
                let v = value("--size");
                let (w, h) = v.split_once('x').unwrap_or_else(|| fail(format!("bad --size {v}")));
                a.width = w.parse().unwrap_or_else(|_| fail(format!("bad --size {v}")));
                a.height = h.parse().unwrap_or_else(|_| fail(format!("bad --size {v}")));
            }
            "--scale" => {
                let v = value("--scale");
                a.scale = v.parse().unwrap_or_else(|_| fail(format!("bad --scale {v}")));
            }
            "--split" => {
                a.split = value("--split");
                if !["none", "h", "v", "grid"].contains(&a.split.as_str()) {
                    fail(format!("bad --split {}", a.split));
                }
            }
            "--focus" => {
                let v = value("--focus");
                a.focus = v.parse().unwrap_or_else(|_| fail(format!("bad --focus {v}")));
            }
            "--sidebar" => match value("--sidebar").as_str() {
                "open" => a.sidebar_icons = false,
                "icons" => a.sidebar_icons = true,
                v => fail(format!("bad --sidebar {v}")),
            },
            "--right" => a.right = true,
            "--top" => a.top = true,
            "--bottom" => a.bottom = true,
            "--help-overlay" => a.help_overlay = true,
            "--hover" => {
                let v = value("--hover");
                let parsed = v.split_once(',').and_then(|(x, y)| Some((x.parse().ok()?, y.parse().ok()?)));
                a.hover = Some(parsed.unwrap_or_else(|| fail(format!("bad --hover {v}"))));
            }
            "--out" => a.out = Some(PathBuf::from(value("--out"))),
            "-h" | "--help" => {
                print!("{USAGE}");
                std::process::exit(0)
            }
            other => fail(format!("unknown flag {other}")),
        }
    }
    a
}

// ── Headless platform with a clock we control ────────────────────────────────

struct ShotPlatform {
    window: Rc<MinimalSoftwareWindow>,
    now: Rc<Cell<Duration>>,
}

impl Platform for ShotPlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.window.clone())
    }
    fn duration_since_start(&self) -> Duration {
        self.now.get()
    }
}

// ── Fixture content ──────────────────────────────────────────────────────────

const PANE_TEXT: [&[&str]; 4] = [
    &[
        "~/Projects/mado on  linux",
        "❯ cargo build --release",
        "   Compiling mado v0.0.4",
        "    Finished `release` profile [optimized] in 41.2s",
        "",
        "~/Projects/mado on  linux",
        "❯ ",
    ],
    &[
        "❯ git log --oneline -5",
        "34942e7 AI panel: modified navigation keys",
        "e248e47 AI panel: run Claude Code in a terminal",
        "e049034 AI panel: let apps own drag selection",
        "846f598 AI panel: forward the mouse wheel",
        "54656b4 Merge pull request #25",
        "❯ ",
    ],
    &["❯ htop", "  CPU [|||||||||       38.2%]", "  Mem [||||||      5.1G/32G]", "", "  PID USER   CPU% COMMAND", " 4182 tom    12.0 mado"],
    &["❯ ls", "assets  src  themes  ui  Cargo.toml  README.md", "❯ "],
];

/// Draws lines of monospace text into a transparent image, the way a terminal
/// pane's bitmap would look. Prompt lines (starting with ❯) use the accent.
fn fake_terminal(
    font: &fontdue::Font,
    lines: &[&str],
    w: u32,
    h: u32,
    scale: f32,
    fg: [u8; 3],
    accent: [u8; 3],
) -> Image {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(w.max(1), h.max(1));
    let px = 13.0 * scale;
    let metrics = font.horizontal_line_metrics(px).expect("font has horizontal metrics");
    let line_h = (metrics.new_line_size * 1.15).ceil();
    let cell_w = font.metrics('M', px).advance_width;
    let pixels = buf.make_mut_slice();
    for (row, line) in lines.iter().enumerate() {
        let baseline = (8.0 * scale + line_h * row as f32 + metrics.ascent) as i32;
        let color = if line.starts_with('❯') || line.starts_with('~') { accent } else { fg };
        for (col, ch) in line.chars().enumerate() {
            let (m, coverage) = font.rasterize(ch, px);
            let ox = (col as f32 * cell_w) as i32 + m.xmin;
            let oy = baseline - m.height as i32 - m.ymin;
            for gy in 0..m.height {
                for gx in 0..m.width {
                    let (x, y) = (ox + gx as i32, oy + gy as i32);
                    if x < 0 || y < 0 || x >= w as i32 || y >= h as i32 {
                        continue;
                    }
                    let a = coverage[gy * m.width + gx];
                    if a > 0 {
                        pixels[y as usize * w as usize + x as usize] =
                            Rgba8Pixel { r: color[0], g: color[1], b: color[2], a };
                    }
                }
            }
        }
    }
    Image::from_rgba8(buf)
}

fn rgb([r, g, b]: [u8; 3]) -> slint::Color {
    slint::Color::from_rgb_u8(r, g, b)
}

fn apply_theme(ui: &MainWindow, t: &theme::Theme) {
    ui.set_theme_window_bg(rgb(t.window_bg));
    ui.set_theme_terminal_area_bg(rgb(t.terminal_area_bg));
    ui.set_theme_pane_bg(rgb(t.pane_bg));
    ui.set_theme_pane_toolbar(rgb(t.pane_toolbar));
    ui.set_theme_focus_border(rgb(t.focus_border));
    ui.set_theme_active_dot(rgb(t.active_dot));
    ui.set_theme_card_bg(rgb(t.card_bg));
    ui.set_theme_card_border(rgb(t.card_border));
    ui.set_theme_divider_active(rgb(t.divider_active));
    ui.set_theme_divider_inactive(rgb(t.divider_inactive));
    ui.set_theme_text_primary(rgb(t.text_primary));
    ui.set_theme_text_muted(rgb(t.text_muted));

    // The same colours on the AppTheme global, which kit components read.
    let g = ui.global::<AppTheme>();
    g.set_window_bg(rgb(t.window_bg));
    g.set_terminal_area_bg(rgb(t.terminal_area_bg));
    g.set_pane_bg(rgb(t.pane_bg));
    g.set_pane_toolbar(rgb(t.pane_toolbar));
    g.set_focus_border(rgb(t.focus_border));
    g.set_active_dot(rgb(t.active_dot));
    g.set_card_bg(rgb(t.card_bg));
    g.set_card_border(rgb(t.card_border));
    g.set_divider_active(rgb(t.divider_active));
    g.set_divider_inactive(rgb(t.divider_inactive));
    g.set_text_primary(rgb(t.text_primary));
    g.set_text_muted(rgb(t.text_muted));
}

fn set_sidebar_fixtures(ui: &MainWindow) {
    let item = |id: &str, title: &str, subtitle: &str, icon: &str| PluginItem {
        id: id.into(),
        title: title.into(),
        subtitle: subtitle.into(),
        icon: icon.into(),
        plugin_index: -1,
    };
    ui.set_plugins(ModelRc::new(VecModel::from(vec![
        item("tasku", "TASKU", "~/.local/bin/tasku", "\u{F0AE}"),
        item("priorities", "PRIORITIES", "drag to rank", "\u{F005}"),
        item("workspaces", "WORKSPACES", "terminal layouts", "\u{EB20}"),
    ])));
    ui.set_tasku_status("ok".into());

    let projects = [
        ("MDO", "Mado", [0x3b, 0x82, 0xf6]),
        ("WEB", "Website", [0x22, 0xc5, 0x5e]),
        ("API", "Billing API", [0xf5, 0x9e, 0x0b]),
        ("OPS", "Infrastructure", [0xec, 0x48, 0x99]),
    ];
    ui.set_ws_projects(ModelRc::new(VecModel::from(
        projects
            .iter()
            .map(|(code, _, c)| WorkspaceProject {
                code: (*code).into(),
                color: rgb(*c),
                text_color: slint::Color::from_rgb_u8(255, 255, 255),
                icon: Default::default(),
            })
            .collect::<Vec<_>>(),
    )));
    ui.set_priority_projects(ModelRc::new(VecModel::from(
        projects
            .iter()
            .map(|(code, name, c)| PriorityProject {
                name: (*name).into(),
                code: (*code).into(),
                color: rgb(*c),
            })
            .collect::<Vec<_>>(),
    )));
    ui.set_active_project("MDO".into());
}

fn build_tree(split: &str) -> PaneTree {
    let mut tree = PaneTree::new();
    match split {
        "h" => {
            tree.split(tree.root, SplitDir::Horizontal);
        }
        "v" => {
            tree.split(tree.root, SplitDir::Vertical);
        }
        "grid" => {
            if let Some((left, right)) = tree.split(tree.root, SplitDir::Horizontal) {
                tree.split(left, SplitDir::Vertical);
                tree.split(right, SplitDir::Vertical);
            }
        }
        _ => {}
    }
    tree
}

fn main() {
    let args = parse_args();

    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let now = Rc::new(Cell::new(Duration::ZERO));
    slint::platform::set_platform(Box::new(ShotPlatform { window: window.clone(), now: now.clone() }))
        .expect("platform already set");

    let phys_w = (args.width * args.scale).round() as u32;
    let phys_h = (args.height * args.scale).round() as u32;
    window.dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: args.scale });
    window.set_size(slint::PhysicalSize::new(phys_w, phys_h));

    let ui = MainWindow::new().expect("MainWindow::new");
    let t = theme::Theme::load(&args.theme);
    apply_theme(&ui, &t);
    set_sidebar_fixtures(&ui);
    ui.set_sidebar_icon_only(args.sidebar_icons);
    ui.set_show_right_sidebar(args.right);
    ui.set_show_top_bar(args.top);
    ui.set_top_bar_expanded(args.top);
    ui.set_show_bottom_bar(args.bottom);
    ui.set_bottom_bar_expanded(args.bottom);
    ui.set_show_help(args.help_overlay);
    ui.show().expect("show");

    let mut frame = vec![PremultipliedRgbaColor::default(); (phys_w * phys_h) as usize];
    let mut render = |advance: Duration| {
        now.set(now.get() + advance);
        slint::platform::update_timers_and_animations();
        window.request_redraw();
        window.draw_if_needed(|r| {
            r.render(&mut frame, phys_w as usize);
        });
    };

    // First frame lays the window out, so the terminal area has a real size.
    render(Duration::from_millis(16));
    let (area_w, area_h) = (ui.get_window_w(), ui.get_window_h());

    let tree = build_tree(&args.split);
    let flat = tree.flatten(area_w, area_h);
    let font = fontdue::Font::from_bytes(
        include_bytes!("../assets/fonts/HackNerdFontMono-Regular.ttf") as &[u8],
        fontdue::FontSettings::default(),
    )
    .expect("bundled font parses");
    let focus = args.focus.min(flat.len().saturating_sub(1));
    let panes: Vec<FlatPane> = flat
        .iter()
        .enumerate()
        .map(|(i, p)| {
            // pane_view.slint draws the image at (20, 28) sized (w - 40) × (h - 28).
            let img_w = ((p.width - 40.0).max(1.0) * args.scale) as u32;
            let img_h = ((p.height - 28.0).max(1.0) * args.scale) as u32;
            FlatPane {
                id: p.id as i32,
                x: p.x,
                y: p.y,
                width: p.width,
                height: p.height,
                bg_color: rgb(t.pane_bg),
                is_closable: p.is_closable,
                terminal_image: fake_terminal(
                    &font,
                    PANE_TEXT[i % PANE_TEXT.len()],
                    img_w,
                    img_h,
                    args.scale,
                    t.text_primary,
                    t.focus_border,
                ),
                is_focused: i == focus,
                title: "~/Projects/mado".into(),
            }
        })
        .collect();
    let dividers: Vec<FlatDivider> = tree
        .flatten_dividers(area_w, area_h)
        .iter()
        .map(|d| FlatDivider {
            split_id: d.split_id as i32,
            is_vertical: d.dir == SplitDir::Vertical,
            x: d.x,
            y: d.y,
            width: d.width,
            height: d.height,
            active: false,
        })
        .collect();
    ui.set_panes(ModelRc::new(VecModel::from(panes)));
    ui.set_dividers(ModelRc::new(VecModel::from(dividers)));

    if let Some((x, y)) = args.hover {
        window.dispatch_event(WindowEvent::PointerMoved { position: slint::LogicalPosition::new(x, y) });
    }

    // Jump the clock past any animation, then draw the final frame.
    render(Duration::from_secs(5));
    render(Duration::from_millis(16));

    let out = args.out.unwrap_or_else(|| {
        PathBuf::from(format!("target/ui-shots/{}-{}.png", args.theme, args.split))
    });
    if let Some(dir) = out.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).expect("create output folder");
    }
    write_png(&out, &frame, phys_w, phys_h);
    println!("{}", out.display());
}

fn write_png(path: &std::path::Path, frame: &[PremultipliedRgbaColor], w: u32, h: u32) {
    let mut bytes = Vec::with_capacity(frame.len() * 4);
    for p in frame {
        // Undo premultiplication; the window background is opaque in practice.
        let un = |c: u8| if p.alpha == 0 { 0 } else { ((c as u32 * 255) / p.alpha as u32) as u8 };
        bytes.extend_from_slice(&[un(p.red), un(p.green), un(p.blue), p.alpha]);
    }
    let file = std::fs::File::create(path).expect("create PNG");
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().and_then(|mut wr| wr.write_image_data(&bytes)).expect("write PNG");
}
