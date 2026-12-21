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
use crate::{settings, updater};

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

/// What the user clicked in the update dialog.
enum UpdateAction {
    Update,
    Remind,
    Skip,
}

/// Messages from the update worker threads.
pub enum UpdateMsg {
    /// The release check finished (network or 6 h cache).
    Check(Result<updater::ReleaseInfo, String>),
    /// Download progress: (bytes done, total; total 0 = unknown).
    Progress(u64, u64),
    /// Download + verify + extract finished: exe bytes ready to apply.
    Installed(Result<Vec<u8>, String>),
}

fn epoch_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// GitHub Releases update state: one check per launch (the result is cached
/// 6 h in settings.json), a premium dialog with Update / Remind / Skip, and
/// a download with progress. All network work runs on worker threads; the UI
/// only drains the channel and repaints while something is in flight.
pub struct UpdateState {
    checking: bool,
    downloading: bool,
    /// Release shown in the dialog (`None` = no dialog).
    dialog: Option<updater::ReleaseInfo>,
    /// (done, total) while downloading.
    progress: Option<(u64, u64)>,
    error: Option<String>,
    rx: std::sync::mpsc::Receiver<UpdateMsg>,
    /// Kept alive so workers never see a disconnected channel.
    tx: std::sync::mpsc::Sender<UpdateMsg>,
    /// The automatic launch check has been started (once per launch).
    auto_started: bool,
}

impl UpdateState {
    pub fn new() -> Self {
        let (tx, rx) = std::sync::mpsc::channel();
        Self {
            checking: false,
            downloading: false,
            dialog: None,
            progress: None,
            error: None,
            rx,
            tx,
            auto_started: false,
        }
    }

    /// Startup: reuse the cached release when it is younger than 6 h (no
    /// request), otherwise run one silent check. Once per launch.
    pub fn maybe_auto_check(&mut self) {
        if self.auto_started {
            return;
        }
        self.auto_started = true;
        let s = settings::load();
        let fresh = s.update_cached.as_ref().is_some_and(|c| {
            epoch_now().saturating_sub(c.checked_at) < updater::CHECK_CACHE_SECS
        });
        if let Some(cached) = s.update_cached.filter(|_| fresh) {
            self.handle_check(Ok(updater::ReleaseInfo {
                version: cached.version,
                notes: cached.notes,
                zip_url: cached.zip_url,
                sha_url: cached.sha_url,
            }));
            return;
        }
        self.spawn_check();
    }

    /// Footer version click: check now, ignoring the 6 h cache.
    pub fn force_check(&mut self) {
        if self.checking || self.downloading {
            return;
        }
        self.error = None;
        self.spawn_check();
    }

    fn spawn_check(&mut self) {
        self.checking = true;
        let tx = self.tx.clone();
        crate::pool::spawn(move || {
            let result = crate::fetch::get(&updater::latest_api_url())
                .map_err(|e| e.to_string())
                .and_then(|json| {
                    updater::parse_latest_release(&json).ok_or_else(|| {
                        "the latest release has no usable windows asset".to_owned()
                    })
                });
            let _ = tx.send(UpdateMsg::Check(result));
        });
    }

    fn handle_check(&mut self, result: Result<updater::ReleaseInfo, String>) {
        self.checking = false;
        match result {
            Ok(info) => {
                // Cache the result 6 h so relaunches do not spam the API.
                let mut s = settings::load();
                s.update_check_at = epoch_now();
                s.update_cached = Some(updater::to_cached(&info, s.update_check_at));
                if let Err(e) = settings::save(&s) {
                    log::warn!("settings save failed: {e}");
                }
                if let updater::Decision::Show(release) = updater::decide(&s, &info) {
                    self.dialog = Some(release);
                }
            }
            // Failures are silent: log only, never a user-facing error.
            Err(e) => log::warn!("update check failed: {e}"),
        }
    }

    fn start_download(&mut self, info: &updater::ReleaseInfo) {
        if self.downloading {
            return;
        }
        self.downloading = true;
        self.error = None;
        self.progress = Some((0, 0));
        let tx = self.tx.clone();
        let zip_url = info.zip_url.clone();
        let sha_url = info.sha_url.clone();
        // Deliberately NOT on the pool: a multi-minute download with progress
        // reporting must never block the two pool workers that serve fetches.
        std::thread::spawn(move || {
            let result = updater::download_and_verify(&zip_url, &sha_url, |done, total| {
                let _ = tx.send(UpdateMsg::Progress(done, total));
            });
            let _ = tx.send(UpdateMsg::Installed(result));
        });
    }

    /// Drain worker messages; repaint while anything is in flight.
    pub fn drain(&mut self, ctx: &egui::Context) {
        let mut got = false;
        while let Ok(msg) = self.rx.try_recv() {
            got = true;
            match msg {
                UpdateMsg::Check(result) => self.handle_check(result),
                UpdateMsg::Progress(done, total) => self.progress = Some((done, total)),
                UpdateMsg::Installed(result) => {
                    self.downloading = false;
                    self.progress = None;
                    match result {
                        Ok(bytes) => self.apply_update(&bytes),
                        // Keep the old exe; readable error, retry possible.
                        Err(e) => self.error = Some(e),
                    }
                }
            }
        }
        if got || self.downloading {
            ctx.request_repaint();
        }
    }

    fn apply_update(&mut self, exe_bytes: &[u8]) {
        let Ok(exe) = std::env::current_exe() else {
            self.error = Some("cannot locate the running executable".to_owned());
            return;
        };
        match updater::replace_exe(&exe, exe_bytes).and_then(|()| updater::spawn_replacement(&exe))
        {
            Ok(()) => std::process::exit(0),
            Err(e) => self.error = Some(e),
        }
    }

    /// The update dialog: centred modal over a dimmed screen.
    pub fn draw(&mut self, ctx: &egui::Context) {
        let Some(info) = self.dialog.clone() else {
            return;
        };
        let current = updater::current_version();
        let modal = egui::Modal::new(egui::Id::new("update_dialog"))
            .backdrop_color(egui::Color32::from_black_alpha(170))
            .frame(
                egui::Frame::new()
                    .fill(theme::CARD)
                    .stroke(egui::Stroke::new(1.0, theme::BORDER))
                    .corner_radius(theme::R_CARD as f32)
                    .inner_margin(egui::Margin::same(20)),
            );
        let mut action: Option<UpdateAction> = None;
        modal.show(ctx, |ui| {
            ui.set_width(420.0);
            ui.vertical(|ui| {
                ui.label(
                    egui::RichText::new(format!("Version {} is available", info.version))
                        .size(16.0)
                        .strong()
                        .color(theme::TEXT),
                );
                ui.label(
                    egui::RichText::new(format!("you have v{current}"))
                        .size(12.0)
                        .color(theme::MUTED),
                );
                ui.add_space(10.0);
                if info.notes.is_empty() {
                    ui.label(
                        egui::RichText::new("No release notes.")
                            .size(12.0)
                            .color(theme::MUTED),
                    );
                } else {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&info.notes).size(12.0).color(theme::MUTED),
                        )
                        .wrap(),
                    );
                }
                ui.add_space(12.0);
                if self.downloading {
                    let (done, total) = self.progress.unwrap_or((0, 0));
                    let fraction = if total > 0 {
                        done as f32 / total as f32
                    } else {
                        0.0
                    };
                    ui.add(egui::ProgressBar::new(fraction).text(if total > 0 {
                        format!("Downloading… {:.0}%", fraction * 100.0)
                    } else {
                        "Downloading…".into()
                    }));
                    ui.label(
                        egui::RichText::new(format!(
                            "{:.1} MB of {:.1} MB",
                            done as f64 / 1_048_576.0,
                            total.max(done) as f64 / 1_048_576.0
                        ))
                        .size(11.0)
                        .color(theme::MUTED),
                    );
                } else {
                    if let Some(err) = &self.error {
                        ui.colored_label(theme::ERROR_TEXT, err.as_str());
                        ui.add_space(6.0);
                    }
                    ui.horizontal(|ui| {
                        if theme::hand(ui.button("Update now")).clicked() {
                            action = Some(UpdateAction::Update);
                        }
                        if theme::hand(ui.button("Remind me later")).clicked() {
                            action = Some(UpdateAction::Remind);
                        }
                        if theme::hand(ui.button("Skip this version")).clicked() {
                            action = Some(UpdateAction::Skip);
                        }
                    });
                }
            });
        });
        match action {
            Some(UpdateAction::Update) => self.start_download(&info),
            Some(UpdateAction::Remind) => {
                // Remind me later: ask again on the next launch.
                let mut s = settings::load();
                s.remind_later = true;
                if let Err(e) = settings::save(&s) {
                    log::warn!("settings save failed: {e}");
                }
                self.dialog = None;
            }
            Some(UpdateAction::Skip) => {
                // Skip: never ask again for this version.
                let mut s = settings::load();
                s.skip_version = info.version.clone();
                if let Err(e) = settings::save(&s) {
                    log::warn!("settings save failed: {e}");
                }
                self.dialog = None;
            }
            None => {}
        }
    }
}

pub struct App {
    tools: Vec<Box<dyn Tool>>,
    active: usize,
    themed: bool,
    footer_icons: Option<footer::FooterIcons>,
    twitch: footer::TwitchPoller,
    /// GitHub Releases update check/dialog/installer.
    update: UpdateState,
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
            update: UpdateState::new(),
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
            // One silent update check per launch (6 h cache in settings).
            self.update.maybe_auto_check();
        }
        self.twitch.drain(ctx);
        self.update.drain(ctx);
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
            // Measurement mode only: keep a low-rate tick alive so the
            // `now >= p.end` check above runs even after the app would
            // otherwise go idle (repaint-on-demand), letting it self-close.
            // Production builds never take this path, so idle CPU stays ~0.
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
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
                if footer::show(ui, &mut self.footer_icons, &mut self.twitch) {
                    // Version click: force an update check now.
                    self.update.force_check();
                }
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
                    if theme::hand(ui.selectable_label(self.active == i, *label)).clicked() {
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

        // Update dialog on top of everything (modal, dimmed backdrop).
        self.update.draw(ui.ctx());
    }
}
