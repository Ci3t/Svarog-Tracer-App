// Prevent a console window on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

// Modules live in the library crate (`src/lib.rs`) so the `svarog-notify`
// bot binary shares one discovery/maths code path. Re-exported here at the
// crate root so every existing `crate::x` path keeps working unchanged.
use svarog_tracer::{
    app, cache, discovery, fetch, footer, format, model, source, tools, updater,
};

/// `--screenshot <hsr|genshin|wuwa> <banner-id> [out.png] [WxH]` (task 6):
/// load from cache, render one frame, save a PNG, exit. Anything else is
/// normal interactive mode. Returns the request plus the render size.
fn parse_screenshot_args() -> Option<(app::ScreenshotReq, (f32, f32))> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) != Some("--screenshot") {
        return None;
    }
    let usage = "usage: --screenshot <hsr|genshin|wuwa> <banner-id> [out.png] [WxH] [--wait-check] [--filter all|characters|weapons|collab]";
    // Positional args only: flags (`--wait-check`) and `--filter <value>`
    // never occupy a positional slot.
    let mut positional: Vec<String> = Vec::new();
    let mut filter_arg: Option<String> = None;
    let mut skip_next = false;
    for arg in args.iter().skip(1) {
        if skip_next {
            filter_arg = Some(arg.clone());
            skip_next = false;
            continue;
        }
        match arg.as_str() {
            "--filter" => skip_next = true,
            "--wait-check" => {}
            other => positional.push(other.to_string()),
        }
    }
    let filter = filter_arg.and_then(|v| match v.to_ascii_lowercase().as_str() {
        "all" => Some(tools::warp::BannerFilter::All),
        "characters" => Some(tools::warp::BannerFilter::Characters),
        "weapons" => Some(tools::warp::BannerFilter::Weapons),
        "collab" => Some(tools::warp::BannerFilter::Collab),
        _ => None,
    });
    let game = positional
        .first()
        .and_then(|s| match s.to_ascii_lowercase().as_str() {
            "hsr" => Some(model::Game::Hsr),
            "genshin" => Some(model::Game::Genshin),
            "wuwa" => Some(model::Game::WuWa),
            _ => None,
        })
        .unwrap_or_else(|| {
            eprintln!("{usage}");
            std::process::exit(2);
        });
    let id = positional.get(1).cloned().unwrap_or_else(|| {
        eprintln!("{usage}");
        std::process::exit(2);
    });
    let out = positional
        .get(2)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::PathBuf::from(format!(
                "screenshot_{}_{}.png",
                game.label().to_ascii_lowercase(),
                id
            ))
        });
    // Optional 4th positional: render size `WxH` (default 1600x900).
    let size = positional.get(3).and_then(|s| s.split_once('x')).and_then(|(w, h)| {
        let (w, h) = (w.parse().ok()?, h.parse().ok()?);
        Some((w, h))
    });
    // `--wait-check`: hold the capture until the tool's silent startup banner
    // check finishes (max 45 s), so proof shots show the check's toast.
    let wait_check = args.iter().any(|a| a == "--wait-check");
    Some((
        app::ScreenshotReq {
            game,
            id,
            out,
            stage: 0,
            wait_check,
            filter,
            gate_start: if wait_check {
                Some(std::time::Instant::now())
            } else {
                None
            },
        },
        size.unwrap_or((1600.0, 900.0)),
    ))
}

/// `--twitch live|offline` (verification): force the footer Twitch status and
/// skip all status polling.
fn parse_twitch_override() -> Option<footer::TwitchState> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let pos = args.iter().position(|a| a == "--twitch")?;
    match args.get(pos + 1).map(String::as_str) {
        Some("live") => Some(footer::TwitchState::Live),
        Some("offline") => Some(footer::TwitchState::Offline),
        _ => {
            eprintln!("usage: --twitch live|offline");
            std::process::exit(2);
        }
    }
}

/// `--perf <secs>` (verification): run normally, load one cached banner per
/// game on the first frame, log `[perf]` stats every 2 s, close after `secs`.
fn parse_perf_args() -> Option<app::PerfReq> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) != Some("--perf") {
        return None;
    }
    let secs = args.get(1).and_then(|s| s.parse::<f64>().ok()).unwrap_or_else(|| {
        eprintln!("usage: --perf <seconds>");
        std::process::exit(2);
    });
    // One cached banner per game, through the same load path as clicking a
    // cached sidebar row; games without a cache entry are skipped.
    let mut queue: Vec<(model::Game, String)> = Vec::new();
    for game in [model::Game::Hsr, model::Game::Genshin, model::Game::WuWa] {
        if let Some((_, id)) = cache::list().into_iter().find(|(g, _)| *g == game) {
            queue.push((game, id));
        }
    }
    if queue.is_empty() {
        eprintln!("--perf: no cached banners found; fetch one first");
        std::process::exit(2);
    }
    Some(app::PerfReq { secs, queue })
}

/// Task 1: every panic (UI thread or worker) is appended to
/// `svarog-tracer/crash.log` in the local app-data dir before the default
/// handler prints it, so crashes survive a closed console.
fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown location>".to_string());
        let payload = info
            .payload_as_str()
            .unwrap_or("<non-string panic payload>")
            .to_string();
        let backtrace = std::backtrace::Backtrace::capture();
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs().to_string())
            .unwrap_or_else(|_| "?".to_string());
        let entry = format!(
            "\n=== panic at {location} (epoch {stamp}) ===\n{payload}\n{backtrace}\n"
        );
        eprint!("{entry}");
        if let Some(dir) = cache::app_data_dir() {
            let path = dir.join("crash.log");
            use std::io::Write;
            if let Ok(mut file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
            {
                let _ = file.write_all(entry.as_bytes());
            }
        }
    }));
}

/// Warnings (e.g. clamped out-of-range chart chances) are appended to
/// `svarog-tracer/warnings.log` in the local app-data dir, so they survive
/// a closed console just like crash.log.
struct FileLogger;

impl log::Log for FileLogger {
    fn enabled(&self, _metadata: &log::Metadata) -> bool {
        true
    }

    fn log(&self, record: &log::Record) {
        let Some(dir) = cache::app_data_dir() else {
            return;
        };
        let path = dir.join("warnings.log");
        use std::io::Write;
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = writeln!(file, "{} {}", record.level(), record.args());
        }
    }

    fn flush(&self) {}
}

fn install_logger() {
    let _ = log::set_boxed_logger(Box::new(FileLogger));
    log::set_max_level(log::LevelFilter::Warn);
}

/// The app icon bytes, compiled in so the title bar / taskbar icon works no
/// matter what the working directory is at runtime. Generated at build time
/// from assets/svarog.webp (see build.rs).
const ICON_PNG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/icon.png"));

/// `--live-check`: for every current banner of every game, print game, id,
/// strategy used, total pulls, histogram length, partial/full and cache age.
/// Real network, no UI. Live data is fetched first, so a stale cache never
/// hides fresher data; the cache is only a fallback when the fetch fails.
fn live_check() {
    for game in model::Game::ALL {
        let saved = cache::banners_file(game)
            .and_then(|p| discovery::SavedList::load(&p))
            .unwrap_or_else(|| discovery::SavedList::seed(game));
        println!("== {} ==", game.as_str());
        for entry in &saved.entries {
            let age = cache::age(game, &entry.id);
            // Live first: a stale cache must never hide fresher data.
            let live = fetch::get(&source::url_for(game, &entry.id)).ok();
            let raw = match live {
                Some(r) => Some(r),
                None => cache::load(game, &entry.id),
            };
            let raw = match raw {
                Some(r) => r,
                None => {
                    println!(
                        "  #{}  FETCH FAILED (cache age: {})",
                        entry.id,
                        fmt_age(age)
                    );
                    continue;
                }
            };
            let (result, strategy) = source::parse_with_strategy(game, &entry.id, &raw);
            match result {
                Ok(stats) => {
                    let mode = if stats.histogram_available && !stats.pulls.is_empty() {
                        "full"
                    } else if stats.total_pulls_5 > 0 || stats.users > 0 || !stats.extra_totals.is_empty() {
                        "partial"
                    } else {
                        "none"
                    };
                    println!(
                        "  #{}  strategy={}  pulls_5={}  hist_len={}  mode={}  cache_age={}",
                        entry.id,
                        strategy.unwrap_or("source-json"),
                        stats.total_pulls_5,
                        stats.pulls.len(),
                        mode,
                        fmt_age(age),
                    );
                }
                Err(err) => println!("  #{}  PARSE FAILED: {}", entry.id, err),
            }
            // Same rate limit as the app: at most one request per second.
            std::thread::sleep(std::time::Duration::from_millis(1100));
        }
    }
}

fn fmt_age(age: Option<std::time::Duration>) -> String {
    match age {
        None => "no cache".to_string(),
        Some(a) => format!("{}m", a.as_secs() / 60),
    }
}

/// Decode the embedded icon into egui's `IconData` (RGBA). Returns `None` on
/// decode failure instead of panicking, so a bad asset can never break startup.
fn app_icon() -> Option<egui::IconData> {
    let rgba = image::load_from_memory(ICON_PNG).ok()?.to_rgba8();
    let (width, height) = rgba.dimensions();
    Some(egui::IconData {
        rgba: rgba.into_raw(),
        width,
        height,
    })
}

fn main() -> eframe::Result {
    install_panic_hook();
    install_logger();
    // One-time migration: app data moved from warp-analyzer/ to
    // svarog-tracer/; the old folder is carried over when the new one is
    // absent. Then the legacy image-bytes folder (memory-only now) goes.
    cache::migrate_legacy_dir();
    cache::purge_legacy_image_cache();
    // Delete the `.old` exe left by a completed auto-update (if any).
    if let Ok(exe) = std::env::current_exe() {
        updater::cleanup_old(&exe);
    }
    // Headless live-data check: no UI, real network, prints per-banner status.
    if std::env::args().any(|a| a == "--live-check") {
        live_check();
        return Ok(());
    }
    let perf = parse_perf_args();
    let twitch = parse_twitch_override();
    let (screenshot, (width, height)) = match parse_screenshot_args() {
        Some((req, size)) => (Some(req), size),
        None => (None, (1280.0, 800.0)),
    };
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([width, height])
        // Spec: minimum window 1100x700.
        .with_min_inner_size([1100.0, 700.0]);
    // Title bar + taskbar icon (built from assets/svarog.webp); skipped if it
    // fails to decode.
    if let Some(icon) = app_icon() {
        viewport = viewport.with_icon(std::sync::Arc::new(icon));
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "Svarog Tracer",
        options,
        Box::new(move |cc| {
            setup_fonts(cc);
            Ok(Box::new(app::App::with_screenshot(
                format::Symbols::detect(),
                screenshot.clone(),
                perf.clone(),
                twitch,
            )))
        }),
    )
}

/// Inter (OFL, `assets/InterVariable.ttf`) becomes the primary proportional
/// font; Segoe UI Symbol is appended as a trailing fallback so glyphs like
/// the star render. `format::Symbols::detect()` still falls back to ASCII
/// "*" when neither font is available.
fn setup_fonts(cc: &eframe::CreationContext<'_>) {
    let mut fonts = egui::FontDefinitions::default();
    let mut changed = false;
    // Inter: project folder first, then next to the executable.
    let mut candidates: Vec<std::path::PathBuf> =
        vec![std::path::PathBuf::from("assets/InterVariable.ttf")];
    if let Ok(exe) = std::env::current_exe() {
        // target/<profile>/exe -> project root assets when run in place.
        for dir in exe.ancestors().take(4) {
            candidates.push(dir.join("assets/InterVariable.ttf"));
        }
    }
    let inter = candidates.iter().find_map(|p| std::fs::read(p).ok());
    if let Some(bytes) = inter {
        fonts.font_data.insert(
            "inter".to_owned(),
            std::sync::Arc::new(egui::FontData::from_owned(bytes)),
        );
        for family in [
            egui::FontFamily::Proportional,
            egui::FontFamily::Monospace,
        ] {
            if let Some(list) = fonts.families.get_mut(&family) {
                list.insert(0, "inter".to_owned());
            }
        }
        changed = true;
    }
    if let Ok(bytes) = std::fs::read("C:\\Windows\\Fonts\\seguisym.ttf") {
        fonts.font_data.insert(
            "seguisym".to_owned(),
            std::sync::Arc::new(egui::FontData::from_owned(bytes)),
        );
        if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
            family.push("seguisym".to_owned());
        }
        changed = true;
    }
    if changed {
        cc.egui_ctx.set_fonts(fonts);
    }
}
