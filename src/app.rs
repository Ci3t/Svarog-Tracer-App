//! Shell: black/crimson themed window with a sidebar listing the tools. Each
//! tool owns its state and UI (`src/tools/`); games/sources/cache stay
//! shared. Adding a tool = one module + one entry in `App::new`.
//! Every color, spacing and radius comes from `crate::theme`.

use eframe::egui;

use crate::footer;
use crate::format::Symbols;
use crate::model::Game;
use crate::theme;
use crate::tools::{Tool, warp::WarpTool};

/// `--screenshot <game> <id> [out.png]` (task 6): load from cache, render,
/// save one PNG, exit. `stage` drives the frame sequence: 0 load view,
/// 1 arm the capture command, 2 wait for the `Event::Screenshot` reply.
#[derive(Clone)]
pub struct ScreenshotReq {
    pub game: Game,
    pub id: String,
    pub out: std::path::PathBuf,
    pub stage: u8,
    /// `--wait-check`: hold the capture until the tool's silent startup
    /// banner check finishes, so proof shots show its toast.
    pub wait_check: bool,
    /// When the render began; bounds the wait (max 45 s).
    pub gate_start: Option<std::time::Instant>,
}

/// Save an egui frame as PNG (the `image` crate is already a dependency for
/// banner-image decoding).
fn save_png(path: &std::path::Path, img: &egui::ColorImage) -> Result<(), String> {
    let bytes: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_array()).collect();
    image::save_buffer_with_format(
        path,
        &bytes,
        img.size[0] as u32,
        img.size[1] as u32,
        image::ColorType::Rgba8,
        image::ImageFormat::Png,
    )
    .map_err(|e| format!("save {}: {e}", path.display()))
}


pub struct App {
    tools: Vec<Box<dyn Tool>>,
    active: usize,
    themed: bool,
    footer_icons: Option<footer::FooterIcons>,
    twitch: footer::TwitchPoller,
    /// One-shot `Tool::on_ready` dispatch (silent startup banner check).
    ready: bool,
    screenshot: Option<ScreenshotReq>,
    perf: Option<PerfState>,
}

/// `--perf <secs>` (verification): on the first frame, load one cached banner
/// per game through the same path as clicking a cached sidebar row, then log
/// `[perf]` stats every 2 s (frames per window = repaints per window) and
/// close after `secs`.
#[derive(Clone)]
pub struct PerfReq {
    pub secs: f64,
    pub queue: Vec<(Game, String)>,
}

struct PerfState {
    queue: Vec<(Game, String)>,
    end: std::time::Instant,
    last: std::time::Instant,
    window: std::time::Instant,
    frames: u32,
    accum: std::time::Duration,
}

impl App {
    pub fn with_screenshot(
        symbols: Symbols,
        screenshot: Option<ScreenshotReq>,
        perf: Option<PerfReq>,
        twitch: Option<footer::TwitchState>,
    ) -> Self {
        let now = std::time::Instant::now();
        Self {
            tools: vec![Box::new(WarpTool::new(symbols))],
            active: 0,
            themed: false,
            footer_icons: footer::FooterIcons::new(),
            twitch: footer::TwitchPoller::new(twitch),
            ready: false,
            screenshot,
            perf: perf.map(|req| PerfState {
                end: now + std::time::Duration::from_secs_f64(req.secs),
                last: now,
                window: now,
                frames: 0,
                accum: std::time::Duration::ZERO,
                queue: req.queue,
            }),
        }
    }
}

/// Black/crimson shell: surfaces, borders, selection and widget states all
/// come from `crate::theme`; nothing here hardcodes a color.
fn apply_theme(ctx: &egui::Context) {
    ctx.all_styles_mut(|style| {
        let mut v = egui::Visuals::dark();
        v.window_fill = theme::BG;
        v.panel_fill = theme::BG;
        v.faint_bg_color = theme::CARD;
        v.extreme_bg_color = theme::BG;
        v.window_corner_radius = egui::CornerRadius::same(theme::R_CARD);
        v.menu_corner_radius = egui::CornerRadius::same(theme::R_CHIP);
        v.window_stroke = egui::Stroke::new(1.0, theme::BORDER);
        v.hyperlink_color = theme::ACCENT;
        v.text_edit_bg_color = Some(theme::CARD);
        v.selection.bg_fill = theme::ACCENT_TINT;
        v.selection.stroke = egui::Stroke::new(1.0, theme::ACCENT_BORDER);
        v.override_text_color = Some(theme::TEXT);
        v.weak_text_color = Some(theme::MUTED);
        for state in [
            &mut v.widgets.inactive,
            &mut v.widgets.hovered,
            &mut v.widgets.active,
            &mut v.widgets.open,
        ] {
            state.bg_fill = theme::CARD;
            state.corner_radius = egui::CornerRadius::same(theme::R_CHIP);
            state.bg_stroke = egui::Stroke::new(1.0, theme::BORDER);
        }
        v.widgets.hovered.bg_fill = theme::CARD_HOVER;
        v.widgets.active.bg_fill = theme::ACCENT_TINT;
        v.widgets.active.bg_stroke = egui::Stroke::new(1.0, theme::ACCENT_BORDER);
        v.widgets.open.bg_fill = theme::ACCENT_TINT;
        v.widgets.open.bg_stroke = egui::Stroke::new(1.0, theme::ACCENT_BORDER);
        v.widgets.noninteractive.bg_fill = theme::CARD;
        v.widgets.noninteractive.corner_radius = egui::CornerRadius::same(theme::R_CHIP);
        v.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, theme::BORDER);
        style.visuals = v;
        // Single-axis scroll areas (the banner-card row) then answer the mouse
        // wheel on their only axis, so wheeling over the cards scrolls them
        // horizontally instead of falling through to the page scroll.
        style.always_scroll_the_only_direction = true;
        style.spacing.item_spacing = egui::vec2(theme::GAP, 7.0);
        style.spacing.window_margin = egui::Margin::same(14);
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
    });
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !self.themed {
            apply_theme(ctx);
            self.themed = true;
        }
        if !self.ready {
            self.ready = true;
            for tool in &mut self.tools {
                tool.on_ready(ctx);
            }
        }
        self.twitch.drain(ctx);
        let now = std::time::Instant::now();
        if let Some(p) = self.perf.as_mut() {
            p.frames += 1;
            p.accum += now.saturating_duration_since(p.last);
            p.last = now;
            let window = p.window.elapsed().as_secs_f64();
            if window >= 2.0 {
                let avg = if p.frames > 0 {
                    p.accum.as_secs_f64() * 1000.0 / f64::from(p.frames)
                } else {
                    0.0
                };
                let frames = p.frames;
                eprintln!(
                    "[perf] window={window:.1}s frames={frames} avg_frame={avg:.2}ms",
                );
                p.frames = 0;
                p.accum = std::time::Duration::ZERO;
                p.window = now;
            }
            if now >= p.end {
                eprintln!("[perf] done");
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            // First frame only: load one cached banner per game through the
            // same path as clicking a cached sidebar row.
            let queue = std::mem::take(&mut p.queue);
            for (game, id) in &queue {
                for tool in &mut self.tools {
                    tool.on_screenshot_request(*game, id);
                }
            }
        }
        // Frame 1: load the cached view synchronously, BEFORE the tools'
        // logic, so the silent startup check arms against the requested
        // game rather than the default one.
        if let Some(req) = self.screenshot.as_mut()
            && req.stage == 0
        {
            for tool in &mut self.tools {
                tool.on_screenshot_request(req.game, &req.id);
            }
            req.stage = 1;
            ctx.request_repaint();
        }
        for tool in &mut self.tools {
            tool.logic(ctx);
        }
        if let Some(req) = self.screenshot.as_mut() {
            match req.stage {
                1 => {
                    // `--wait-check`: hold frame 2 until the tool's silent
                    // startup banner check finishes (max 45 s), so the saved
                    // PNG shows the check's toast. In-flight image fetches
                    // also gate the capture (max 20 s) so proof shots show
                    // filled thumbnails instead of a race against the worker.
                    let gate = req.gate_start.get_or_insert_with(std::time::Instant::now);
                    let elapsed = gate.elapsed().as_secs();
                    let check_ready = !req.wait_check
                        || elapsed >= 45
                        || self.tools.iter().all(|t| t.startup_check_done());
                    let images_ready =
                        elapsed >= 20 || self.tools.iter().all(|t| !t.images_pending());
                    if !(check_ready && images_ready) {
                        ctx.request_repaint();
                        return;
                    }
                    // Frame 2 is on screen: ask for its capture.
                    ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::new(
                        req.out.to_string_lossy().to_string(),
                    )));
                    req.stage = 2;
                    ctx.request_repaint();
                }
                _ => {
                    let mut shot: Option<std::sync::Arc<egui::ColorImage>> = None;
                    ctx.input(|i| {
                        for event in &i.events {
                            if let egui::Event::Screenshot { image, .. } = event {
                                shot = Some(image.clone());
                            }
                        }
                    });
                    match shot {
                        Some(img) => {
                            if let Err(err) = save_png(&req.out, &img) {
                                eprintln!("{err}");
                                std::process::exit(1);
                            }
                            println!("saved {}", req.out.display());
                            std::process::exit(0);
                        }
                        None => ctx.request_repaint(),
                    }
                }
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // Fixed footer bar: a panel, so it can never overlap the page.
        egui::Panel::bottom("footer")
            .exact_size(footer::FOOTER_H)
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .stroke(egui::Stroke::new(1.0, theme::BORDER))
                    .inner_margin(egui::Margin::symmetric(theme::PAD as i8, 10)),
            )
            .show(ui, |ui| {
                footer::show(ui, &mut self.footer_icons, &mut self.twitch);
            });

        egui::Panel::left("tools_sidebar")
            .resizable(false)
            .default_size(232.0)
            .frame(
                egui::Frame::new()
                    .fill(theme::SIDEBAR)
                    .inner_margin(egui::Margin::same(14)),
            )
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new("Svarog Tracer")
                        .size(18.0)
                        .strong()
                        .color(theme::TEXT),
                );
                ui.add_space(10.0);
                ui.separator();
                ui.add_space(8.0);
                let labels: Vec<&'static str> = self.tools.iter().map(|t| t.label()).collect();
                for (i, label) in labels.iter().enumerate() {
                    if ui.selectable_label(self.active == i, *label).clicked() {
                        self.active = i;
                    }
                }
                ui.add_space(10.0);
                ui.separator();
                ui.add_space(8.0);
                self.tools[self.active].sidebar(ui);
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(egui::Margin::same(theme::PAD as i8)),
            )
            .show(ui, |ui| {
                // Scrollable so tall content (banner cards + stats + chart)
                // stays reachable on short windows.
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        self.tools[self.active].ui(ui);
                    });
            });
    }
}
