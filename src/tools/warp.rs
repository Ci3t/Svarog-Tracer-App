//! Warp Analyzer tool: game selector, banner ID input, cached list, current
//! banner cards, stat cards + copy, and the custom Painter chart.
//! Fetching runs in background threads; results arrive over mpsc channels.
//!
//! State rules (see STATUS.md, task 1):
//! - every parsed result is kept per `(game, banner id)` in `store`;
//! - the visible view (`loaded`) only ever holds data for the current
//!   selection, and is cleared/restored from the store on game switch;
//! - each fetch request carries a monotonically increasing `seq`; replies
//!   from older requests are ignored, so a slow Genshin reply can never
//!   paint over a later HSR selection.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc;
use std::time::Duration;

use eframe::egui;

use crate::banners;
use crate::cache;
use crate::chart;
use crate::codes::{self, CodeEntry};
use crate::config;
use crate::discovery::{self, CheckAction, CheckDeps, Entry, SavedList};
use crate::image_source::{self, ResolvedStore};
use crate::fetch;
use crate::format::{self, Symbols};
use crate::model::{self, BannerStats, Game};
use crate::pool;
use crate::settings;
use crate::trace;
use crate::source;
use crate::{own_data, strategy, theme};
use crate::tools::Tool;

/// One background fetch reply. `seq` ties it to the request that spawned it.
enum FetchMsg {
    Ok {
        seq: u64,
        game: Game,
        id: String,
        stats: Box<BannerStats>,
        /// When the cached entry shown instead of a histogram-less fresh
        /// response was last written (cache-protection path): drives the
        /// "last updated Xm ago" note. `None` for a fresh response.
        cache_age: Option<std::time::Duration>,
    },
    Err {
        seq: u64,
        err: String,
    },
}

/// One "check for new banners" reply, tagged with its game so a reply from
/// an older check can never paint over a newer selection.
enum CheckMsg {
    /// Probing finished; `found` may be empty (nothing new). `store` carries
    /// the worker's resolved-image records (URLs only), merged on arrival.
    /// `stamp` fingerprints the saved list the probe saw, so the gate is
    /// only updated for the state actually checked.
    Found {
        game: Game,
        found: Vec<Entry>,
        store: ResolvedStore,
        stamp: u64,
    },
    /// 429/403 or transport failure: keep the saved list, back off, toast.
    Blocked {
        game: Game,
        err: String,
        stamp: u64,
    },
}

/// State of the "Check for new banners" button: one check at a time. The
/// cache verdict is per game (bug #1: a shared `last_check` let one game's
/// check answer "latest" for another) and invalidated by list/version stamps.
struct CheckState {
    running: bool,
    rx: Option<mpsc::Receiver<CheckMsg>>,
    /// When the running check started: the watchdog ends a check whose
    /// worker never replies, so the spinner can never run forever (bug A).
    started: Option<std::time::Instant>,
    /// Per-game gate: last completed check, list stamp it saw, backoff.
    gates: HashMap<Game, discovery::CheckGate>,
    /// True while the running check is the silent periodic one: an empty
    /// result then shows no toast (task 4: "nothing new: no toast").
    auto: bool,
}

/// Bounded in-memory texture cache bookkeeping: keys in most-recently-used
/// order; when the cap is exceeded the oldest keys are evicted. Replaces the
/// old "clear everything at 32" rule, which blanked every card mid-refetch
/// (the sidebar thumbnails bug).
struct TextureLru {
    keys: Vec<String>,
    cap: usize,
}

impl TextureLru {
    fn new(cap: usize) -> Self {
        Self {
            keys: Vec::new(),
            cap,
        }
    }

    /// Mark `key` as most recently used and return the keys to evict so the
    /// cache stays within `cap` (empty while under the cap).
    fn touch(&mut self, key: &str) -> Vec<String> {
        if let Some(pos) = self.keys.iter().position(|k| k == key) {
            self.keys.remove(pos);
        }
        self.keys.push(key.to_string());
        let mut evicted = Vec::new();
        while self.keys.len() > self.cap {
            match self.keys.first().cloned() {
                Some(old) => {
                    self.keys.remove(0);
                    evicted.push(old);
                }
                None => break,
            }
        }
        evicted
    }
}

#[test]
fn texture_lru_evicts_oldest_and_keeps_cap() {
    let mut lru = TextureLru::new(2);
    assert!(lru.touch("a").is_empty());
    assert!(lru.touch("b").is_empty());
    // c arrives: only the oldest (a) is evicted, not everything.
    assert_eq!(lru.touch("c"), vec!["a".to_string()]);
    // Touching b makes it most recent, so d evicts c, not b.
    assert!(lru.touch("b").is_empty());
    assert_eq!(lru.touch("d"), vec!["c".to_string()]);
}

/// One background banner-image reply (task 3). Keyed, not sequenced: image
/// results are per-banner and stay valid across game switches.
enum ImageMsg {
    Ok {
        key: String,
        color: egui::ColorImage,
    },
    /// A fetch failed. `game`/`id` mark the resolved record stale so the next
    /// banner check re-resolves the URL once (rule 1b).
    Err {
        key: String,
        game: Game,
        id: String,
    },
    /// A custom (user-typed) ID's background image lookup finished (task 5):
    /// `url` may be empty when nothing resolved. `store` carries the
    /// worker's resolved-image records, merged on arrival (URLs only).
    Resolved {
        game: Game,
        id: String,
        url: String,
        store: ResolvedStore,
    },
}

/// Decode PNG/WebP bytes into an RGBA `ColorImage` (egui 0.35 has no built-in
/// decoder; the `image` crate does the work, webp feature enabled).
///
/// Large images are downscaled to `MAX_TEX_PX` on the worker thread: the
/// biggest surface a banner image draws on is the ~110 px card box, so a
/// full-size splash texture would waste memory and upload time for nothing.
/// Aspect ratio is kept (the cover-crop UVs handle the rest).
const MAX_TEX_PX: u32 = 256;

fn decode_rgba(bytes: &[u8]) -> Option<egui::ColorImage> {
    let img = image::load_from_memory(bytes).ok()?;
    let img = if img.width().max(img.height()) > MAX_TEX_PX {
        let scale = MAX_TEX_PX as f64 / img.width().max(img.height()) as f64;
        let w = ((img.width() as f64 * scale).round() as u32).max(1);
        let h = ((img.height() as f64 * scale).round() as u32).max(1);
        img.resize(w, h, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let rgba = img.to_rgba8();
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        rgba.as_raw(),
    ))
}

/// Wrap `text` at `width` keeping at most `max_lines` lines, ending with an
/// ellipsis when truncated (card titles: 3 lines, full text in the tooltip).
fn ellipsis_lines(
    ctx: &egui::Context,
    text: &str,
    width: f32,
    size: f32,
    max_lines: usize,
) -> String {
    let rows = |s: &str| {
        ctx.fonts_mut(|f| {
            f.layout(s.to_string(), egui::FontId::proportional(size), egui::Color32::WHITE, width)
                .rows
                .len()
        })
    };
    if rows(text) <= max_lines {
        return text.to_string();
    }
    let mut out = String::new();
    for word in text.split_whitespace() {
        let cand = if out.is_empty() {
            word.to_string()
        } else {
            format!("{out} {word}")
        };
        if rows(&format!("{cand}…")) > max_lines {
            break;
        }
        out = format!("{cand}…");
    }
    if out.is_empty() {
        "…".to_string()
    } else {
        out
    }
}

/// UV sub-rect of a texture that fills `target` with a centered crop
/// (cover, never stretch): the longer texture axis gets cropped.
fn cover_uv(tex: egui::Vec2, target: egui::Vec2) -> egui::Rect {
    if tex.x <= 0.0 || tex.y <= 0.0 || target.x <= 0.0 || target.y <= 0.0 {
        return egui::Rect::from_two_pos(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
    }
    let ta = tex.x / tex.y;
    let aa = target.x / target.y;
    if ta > aa {
        // Texture wider than the box: crop left/right.
        let w = aa / ta;
        egui::Rect::from_center_size(egui::pos2(0.5, 0.5), egui::vec2(w, 1.0))
    } else {
        // Texture taller than the box: crop top/bottom.
        let h = ta / aa;
        egui::Rect::from_center_size(egui::pos2(0.5, 0.5), egui::vec2(1.0, h))
    }
}

/// Vertical gradient drawn as horizontal bands (egui 0.35 has no gradient
/// rect primitive); used for image placeholders.
fn gradient_bands(
    painter: &egui::Painter,
    rect: egui::Rect,
    top: egui::Color32,
    bottom: egui::Color32,
) {
    const BANDS: usize = 24;
    let h = rect.height() / BANDS as f32;
    for i in 0..BANDS {
        let t = i as f32 / (BANDS - 1) as f32;
        let lerp = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t) as u8;
        painter.rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(rect.left(), rect.top() + i as f32 * h),
                egui::pos2(rect.right(), rect.top() + (i as f32 + 1.0) * h),
            ),
            0.0,
            egui::Color32::from_rgb(lerp(top.r(), bottom.r()), lerp(top.g(), bottom.g()), lerp(top.b(), bottom.b())),
        );
    }
}

/// Readable text for a panicked worker thread, so a crash deep in fetch or
/// parse becomes an error reply instead of a dead channel.
fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        format!("internal fetch error: {s}")
    } else if let Some(s) = payload.downcast_ref::<String>() {
        format!("internal fetch error: {s}")
    } else {
        "internal fetch error".to_string()
    }
}

/// Unix seconds now (0 if the clock is before the epoch).
fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Parsed result for one `(game, id)` key, ready to display.
#[derive(Clone)]
struct Loaded {
    game: Game,
    id: String,
    stats: BannerStats,
    /// Chart geometry, precomputed when the data lands (task 6) so frames
    /// never rebuild it.
    series: Vec<chart::ChartPoint>,
    /// Rolls flagged as lucky peaks: yellow bars + tooltip marker.
    peaks: Vec<u32>,
    /// When the cached entry shown instead of a histogram-less fresh response
    /// was last written (cache-protection path): drives the "last updated
    /// Xm ago" note under the header. `None` for a fresh response.
    cache_age: Option<std::time::Duration>,
}

/// Placeholder for a stat the source does not report (never invent a value).
const DASH: &str = "—";

/// One stat card in the wrapping grid: a counting number or plain lines.
enum Card {
    Num {
        title: String,
        value: f64,
        decimals: u8,
        suffix: String,
    },
    Lines {
        title: String,
        lines: Vec<String>,
    },
}

impl Card {
    fn title(&self) -> &str {
        match self {
            Card::Num { title, .. } | Card::Lines { title, .. } => title,
        }
    }
    fn lines(&self) -> Vec<String> {
        match self {
            Card::Num { value, decimals, suffix, .. } => vec![format!(
                "{:.*}{}",
                *decimals as usize, value, suffix
            )],
            Card::Lines { lines, .. } => lines.clone(),
        }
    }
}

pub struct WarpTool {
    pub symbols: Symbols,
    selected_game: Game,
    banner_id: String,
    /// Per-(game, banner id) state: switching back restores without refetch.
    store: HashMap<(Game, String), Loaded>,
    /// What is on screen right now. Always matches the latest request's
    /// `(game, id)` or is `None` (view cleared).
    loaded: Option<Loaded>,
    error: Option<String>,
    loading: bool,
    cached: Vec<(Game, String)>,
    fetch_rx: Option<mpsc::Receiver<FetchMsg>>,
    /// `seq` of the most recent request; replies with any other `seq` are
    /// stale and dropped. Bumped on every new request AND on game switch,
    /// which invalidates in-flight replies.
    fetch_seq: u64,
    /// Banner-image channel (task 3): one shared channel for all image
    /// threads; replies are keyed by cache key, never stale-dropped.
    image_tx: mpsc::Sender<ImageMsg>,
    image_rx: mpsc::Receiver<ImageMsg>,
    /// Loaded textures per cache key (handle kept alive: Drop frees it).
    img_textures: HashMap<String, egui::TextureHandle>,
    /// LRU order for `img_textures`; eviction drops only the oldest keys.
    img_lru: TextureLru,
    /// Source pixel size per cache key, for cover-crop UVs.
    img_sizes: HashMap<String, egui::Vec2>,
    /// Keys whose image fetch failed: placeholder shown, no retry this run.
    img_failed: HashSet<String>,
    /// Keys with a fetch in flight.
    img_pending: HashSet<String>,
    /// Keys whose background URL resolve is in flight (sidebar/custom
    /// lookup): one worker per key per session, placeholder meanwhile.
    img_resolving: HashSet<String>,
    /// When the current view's entry animation started (cards fade in,
    /// numbers count up, chart grows). `None` once finished or never set.
    anim_start: Option<std::time::Instant>,
    /// Precomputed chart pixel geometry; rebuilt only on rect/data change.
    chart_cache: chart::Cache,
    /// Per-widget hover highlight animation (key -> state), eased over
    /// `theme::HOVER_MS`; repaints only while a transition is in flight.
    hover_anims: HashMap<String, theme::HoverAnim>,
    /// User pity state for the currently viewed `(game, pool)`
    /// (`pity.json`); reloaded whenever the viewed pool changes.
    own_pity: Option<own_data::PityState>,
    /// Manual pity editor; `Some` while the editor is open. Initialised
    /// once on open so typing and the checkbox survive repaints (bug B).
    pity_edit: Option<PityEditor>,
    /// `"<game>:<pool>"` whose pity is shown; guards stale updates.
    pity_view_key: Option<String>,
    /// Cached strategy chip widths/height per step signature.
    strategy_measure: Option<(String, Vec<f32>, f32)>,
    /// Saved banner lists per game (disk-backed; seeded from the static TS
    /// config on first use, grown by discovery). The banner row shows every
    /// entry of the saved list, not the static config.
    banner_lists: HashMap<Game, SavedList>,
    /// Resolved image URLs per (game, id) with 24h/1h TTL rules, filled by
    /// the check worker and merged on arrival (URLs only, never bytes).
    resolved: ResolvedStore,
    /// `--no-manifest`: skip the manifest image steps, scrape the sites only.
    no_manifest: bool,
    /// Session-only dynamic cards ("Viewing"): IDs fetched that are not in
    /// the banner row, per game.
    custom: HashMap<Game, Vec<Entry>>,
    /// Display names resolved per "{game}:{id}", persisted to
    /// banners/names.json so a viewed banner keeps its name across restarts
    /// without a new request.
    name_cache: HashMap<String, String>,
    /// "Check for new banners" state.
    check: CheckState,
    /// Armed by `on_ready`, started from `logic()` once the selected game
    /// is final (the `--screenshot` request lands after `on_ready`).
    startup_armed: bool,
    /// Toast after a check: (message, is_error). Dismissible with ×.
    check_toast: Option<(String, bool)>,
    /// A check toast failed: its [Retry] button re-runs the check.
    check_retry: bool,
    /// True while a long toast is expanded via its "Details" button.
    toast_expanded: bool,
    /// Unix seconds of the next silent periodic check; `u64::MAX` means not
    /// scheduled yet (only scheduled once a check has completed).
    auto_check_at: u64,
    /// Kind filter for the banner row, remembered per game (default All).
    banner_filter: HashMap<Game, BannerFilter>,
    /// Redeem-codes strip (Genshin/HSR): active list, background fetch,
    /// marquee offset and "Copied" timestamps. Empty for games without a
    /// codes source (WuWa), which keeps the strip hidden.
    codes: Vec<CodeEntry>,
    codes_rx: Option<mpsc::Receiver<Result<Vec<CodeEntry>, String>>>,
    codes_loading: bool,
    /// Marquee offset (px) and the instant of the last auto-scroll step.
    codes_scroll: f32,
    codes_scroll_last: Option<std::time::Instant>,
    /// code -> when [Copy] was pressed; shows "Copied" for 1.5 s.
    codes_copied: HashMap<String, std::time::Instant>,
    /// User pause for the marquee (pause/play button), persisted in settings.
    codes_paused: bool,
    /// Settings read once per session for `codes_paused`.
    codes_settings_read: bool,
    /// Epoch seconds before which a failed codes fetch is not retried.
    codes_retry_at: u64,
}

/// Kind filter above the banner row: All | Characters | Weapons | Collab
/// (the Collab tab shows only for games whose current set has collabs).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum BannerFilter {
    #[default]
    All,
    Characters,
    Weapons,
    /// Only banners marked collab in `config::is_collab` (explicit source
    /// data). Collab banners still show under All/Characters/Weapons.
    Collab,
}

impl BannerFilter {
    const ALL: [(BannerFilter, &'static str); 3] = [
        (BannerFilter::All, "All"),
        (BannerFilter::Characters, "Characters"),
        (BannerFilter::Weapons, "Weapons"),
    ];

    fn keeps(&self, kind: banners::BannerKind) -> bool {
        match self {
            BannerFilter::All => true,
            BannerFilter::Characters => kind == banners::BannerKind::Character,
            BannerFilter::Weapons => {
                matches!(kind, banners::BannerKind::Weapon | banners::BannerKind::LightCone)
            }
            BannerFilter::Collab => true,
        }
    }

    /// `keeps` plus the collab check: the Collab tab keeps only banners
    /// marked collab in the config table; every other tab is unaffected, so
    /// collabs still appear under All/Characters/Weapons.
    fn keeps_entry(&self, game: Game, kind: banners::BannerKind, id: &str) -> bool {
        match self {
            BannerFilter::Collab => config::is_collab(game, id),
            other => other.keeps(kind),
        }
    }
}

/// Manual pity editor state (bug B): lives in the tool so the text buffer
/// and the checkbox are initialised once when the editor opens and are
/// never re-derived from the saved state every frame.
struct PityEditor {
    /// Raw text of the 5★ pity field; parsed on Save.
    text: String,
    /// "5★ guaranteed (next 5★ is the featured one)" checkbox.
    guaranteed: bool,
}

impl WarpTool {
    pub fn new(symbols: Symbols) -> Self {
        let (image_tx, image_rx) = mpsc::channel();
        let mut tool = Self {
            symbols,
            selected_game: Game::Hsr,
            banner_id: String::new(),
            store: HashMap::new(),
            loaded: None,
            error: None,
            loading: false,
            cached: cache::list(),
            fetch_rx: None,
            fetch_seq: 0,
            image_tx,
            image_rx,
            img_sizes: HashMap::new(),
            img_textures: HashMap::new(),
            img_lru: TextureLru::new(32),
            img_failed: HashSet::new(),
            img_pending: HashSet::new(),
            img_resolving: HashSet::new(),
            anim_start: None,
            chart_cache: chart::Cache::new(),
            hover_anims: HashMap::new(),
            own_pity: None,
            pity_edit: None,
            pity_view_key: None,
            strategy_measure: None,
        banner_lists: HashMap::new(),
        resolved: ResolvedStore::load(),
        no_manifest: std::env::args().any(|a| a == "--no-manifest"),
        custom: HashMap::new(),
        name_cache: cache::load_names(),
        banner_filter: HashMap::new(),
        codes: Vec::new(),
        codes_rx: None,
        codes_loading: false,
        codes_scroll: 0.0,
        codes_scroll_last: None,
        codes_copied: HashMap::new(),
        codes_paused: false,
        codes_settings_read: false,
        codes_retry_at: 0,
        startup_armed: false,
            check: CheckState {
                running: false,
                rx: None,
                started: None,
                gates: HashMap::new(),
                auto: false,
            },
            check_toast: None,
            check_retry: false,
            toast_expanded: false,
            auto_check_at: u64::MAX,
        };
        // Names for cached banners from earlier sessions, filled in from the
        // cached raw responses (local reads, no network).
        tool.backfill_names();
        tool
    }

    /// Restart the entry animation (called whenever the view changes).
    fn reset_anim(&mut self) {
        self.anim_start = Some(std::time::Instant::now());
        // New data: the cached pixel geometry is stale by definition.
        self.chart_cache.invalidate();
    }

    /// Lucky-peak rolls for the chart (yellow bars), same detector as the
    /// Lucky peaks stat card.
    fn peak_rolls(stats: &BannerStats) -> Vec<u32> {
        model::detect_lucky_peaks(stats)
            .iter()
            .map(|p| p.roll)
            .collect()
    }

    /// Milliseconds since the entry animation started (`f32::MAX` = done).
    fn anim_elapsed_ms(&self) -> f32 {
        self.anim_start
            .map(|t| t.elapsed().as_secs_f32() * 1000.0)
            .unwrap_or(f32::MAX)
    }

    /// Eased 0..=1 hover highlight for widget `key`; repaints while the
    /// transition is in flight so idle frames stay free.
    fn hover_t(&mut self, ui: &egui::Ui, key: &str, hovered: bool) -> f32 {
        let now = std::time::Instant::now();
        let entry = self
            .hover_anims
            .entry(key.to_owned())
            .or_insert_with(|| theme::HoverAnim::new(now));
        let t = theme::step_hover(entry, hovered, now);
        if entry.t > 0.0 && entry.t < 1.0 {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(16));
        }
        t
    }

    /// True while any entry animation is still running; the frame loop only
    /// repaints while this is true (plus fetch/image activity).
    fn anim_running(&self) -> bool {
        self.anim_elapsed_ms() < theme::ANIM_MS + 12.0 * theme::STAGGER_MS
    }

    /// Invalidate any in-flight fetch: its reply will carry an older `seq`
    /// and be ignored by `apply_msg`.
    fn invalidate_fetch(&mut self) {
        self.fetch_seq += 1;
        self.fetch_rx = None;
        self.loading = false;
    }

    fn start_fetch(&mut self, ctx: &egui::Context) {
        let id = self.banner_id.trim().to_string();
        if id.is_empty() {
            return;
        }
        // A new request supersedes any in-flight one: the old reply carries
        // an older `seq` and `apply_msg` drops it, so re-fetching (or clicking
        // another banner) while loading can never paint stale data.
        let game = self.selected_game;
        self.fetch_seq += 1;
        let seq = self.fetch_seq;
        let (tx, rx) = mpsc::channel();
        self.loading = true;
        self.error = None;
        self.fetch_rx = Some(rx);
        pool::spawn(move || {
            let t0 = trace::timer();
            trace::log(&format!("fetch start game={game:?} id={id} seq={seq}"));
            // catch_unwind: a worker panic becomes a readable error reply
            // instead of a dead thread the UI would have to guess about.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                (|| -> Result<(BannerStats, Option<std::time::Duration>), String> {
                    let url = source::url_for(game, &id);
                    let raw = fetch::get(&url).map_err(|err| {
                        if err.is_block() {
                            format!("rate limited by the server - {err}")
                        } else {
                            err.to_string()
                        }
                    })?;
                    if game != Game::WuWa {
                        // Cache first: a parse failure still leaves the raw
                        // response.
                        let _ = cache::save(game, &id, &raw);
                        return source::parse(game, &id, &raw).map(|stats| (stats, None));
                    }
                    // WuWa: named strategies + cache protection. The site
                    // stopped server-rendering the pity histogram (Dec-2026):
                    // a fresh response without a histogram - or one that fails
                    // to parse - must never replace a cached entry that has
                    // one.
                    let (parsed, strategy) = source::parse_with_strategy(game, &id, &raw);
                    source::note_wuwa_strategy(strategy, &id);
                    let fresh_histogram =
                        matches!(&parsed, Ok(stats) if stats.histogram_available);
                    let cached_stats = cache::load(game, &id)
                        .and_then(|old_raw| source::parse(game, &id, &old_raw).ok());
                    let cached_histogram =
                        cached_stats.as_ref().is_some_and(|s| s.histogram_available);
                    if wuwa_show_cached(fresh_histogram, cached_histogram)
                        && let Some(old_stats) = cached_stats
                    {
                        log::warn!(
                            "wuwa: histogram gone from fresh response for #{id}; showing cached data"
                        );
                        return Ok((old_stats, cache::age(game, &id)));
                    }
                    let _ = cache::save(game, &id, &raw);
                    parsed.map(|stats| (stats, None))
                })()
            }))
            .unwrap_or_else(|payload| Err(panic_text(&payload)));
            let msg = match result {
                Ok((stats, cache_age)) => FetchMsg::Ok {
                    seq,
                    game,
                    id: id.clone(),
                    stats: Box::new(stats),
                    cache_age,
                },
                Err(err) => FetchMsg::Err { seq, err },
            };
            trace::log(&format!(
                "fetch end game={game:?} id={id} seq={seq} result={} dur={}ms",
                if matches!(msg, FetchMsg::Ok { .. }) { "ok" } else { "err" },
                t0.elapsed_ms()
            ));
            // Receiver may be dropped (window closed): ignore the send error.
            let _ = tx.send(msg);
        });
        ctx.request_repaint_after(Duration::from_millis(60));
    }

    /// Apply one reply. Replies whose `seq` is not the latest are stale and
    /// ignored entirely (no store write, no view change, no loading reset).
    fn apply_msg(&mut self, msg: FetchMsg) {
        let (seq, game, id) = match &msg {
            FetchMsg::Ok { seq, game, id, .. } => (*seq, *game, id.clone()),
            FetchMsg::Err { seq, .. } => (*seq, self.selected_game, String::new()),
        };
        if seq != self.fetch_seq {
            return; // stale reply from an older request or a previous game
        }
        match msg {
            FetchMsg::Ok {
                stats, cache_age, ..
            } => {
                for warning in chart::chance_sanity_warnings(&stats) {
                    log::warn!("{warning}");
                }
                let loaded = Loaded {
                    game,
                    id: id.clone(),
                    stats: (*stats).clone(),
                    series: chart::series(&stats),
                    peaks: Self::peak_rolls(&stats),
                    cache_age,
                };
                // Dynamic card (task C): an ID not in the banner row gets a
                // temporary card at the front.
                self.note_custom(game, &id);
                self.store.insert((game, id), loaded.clone());
                self.loaded = Some(loaded);
                self.loading = false;
                self.cached = cache::list();
                self.reset_anim();
            }
            FetchMsg::Err { err, .. } => {
                // Never erase existing cached data when a fetch fails.
                self.error = Some(err);
                self.loading = false;
            }
        }
    }

    /// True when the game's saved list holds at least one collab banner:
    /// the Collab tab only shows for such games.
    fn list_has_collab(&self, game: Game) -> bool {
        self.banner_lists
            .get(&game)
            .is_some_and(|list| list.entries.iter().any(|e| config::is_collab(game, &e.id)))
    }

    /// Stored filter, falling back to All when the game has no collab
    /// banners (the tab is hidden there).
    fn effective_filter(&self, game: Game) -> BannerFilter {
        let filter = self.banner_filter.get(&game).copied().unwrap_or_default();
        if filter == BannerFilter::Collab && !self.list_has_collab(game) {
            BannerFilter::All
        } else {
            filter
        }
    }

    /// The saved list for `game`, loaded from disk or seeded from the static
    /// TS config on first use. Never overwrites an existing file.
    fn ensure_banner_list(&mut self, game: Game) {
        if self.banner_lists.contains_key(&game) {
            return;
        }
        let list = cache::banners_file(game)
            .and_then(|path| SavedList::load(&path))
            .unwrap_or_else(|| SavedList::seed(game));
        self.banner_lists.insert(game, list);
    }

    /// The banner row for `game`: dynamic "Viewing" cards first, then every
    /// entry of the saved list that passes the per-game kind filter. Nothing
    /// is dropped for a fixed count — a banner leaves the row only when the
    /// saved list no longer holds it. A character banner is followed by its
    /// exclusive weapon banner where `GameConfig::pair` says they belong
    /// together (HSR `2148` <-> `3148`, WuWa `100046` <-> `200046`).
    fn row_entries(&self, game: Game) -> Vec<(Entry, Option<&'static str>)> {
        let mut out: Vec<(Entry, Option<&'static str>)> = Vec::new();
        let Some(list) = self.banner_lists.get(&game) else {
            return out;
        };
        let filter = self
            .banner_filter
            .get(&game)
            .copied()
            .unwrap_or_default();
        // Dynamic cards (task C): fetched IDs that are not in the row.
        // Once a check merges the same ID into the saved list, the "New"
        // card replaces the "Viewing" one — never both.
        if let Some(entries) = self.custom.get(&game) {
            for entry in entries {
                if filter.keeps_entry(game, entry.kind, &entry.id) && !list.has(&entry.id) {
                    out.push((entry.clone(), Some("Viewing")));
                }
            }
        }
        let mut pushed: Vec<String> = Vec::new();
        for entry in &list.entries {
            if !filter.keeps_entry(game, entry.kind, &entry.id)
                || pushed.iter().any(|id| id == entry.id.as_str())
            {
                continue;
            }
            pushed.push(entry.id.clone());
            out.push((entry.clone(), entry.is_new.then_some("New")));
            let paired_weapon = if entry.kind == banners::BannerKind::Character {
                config::paired_id(game, &entry.id)
                    .and_then(|wid| list.entries.iter().find(|e| e.id == wid).cloned())
            } else {
                None
            };
            if let Some(weapon) = paired_weapon.filter(|w| {
                filter.keeps_entry(game, w.kind, &w.id) && !pushed.iter().any(|id| id == &w.id)
            }) {
                let tag = weapon.is_new.then_some("New");
                pushed.push(weapon.id.clone());
                out.push((weapon, tag));
            }
        }
        out
    }

    /// Dynamic card (task C): an ID fetched that is not in the banner row
    /// gets a temporary card at the front. The title is the real name lifted
    /// from the cached source page (`og:title` for WuWa); when the source
    /// carries no name a tidy type-based label is used - never a bare "#id"
    /// and never an invented title. The image stays a placeholder until the
    /// image lookup resolves a URL.
    fn note_custom(&mut self, game: Game, id: &str) {
        self.ensure_banner_list(game);
        let known = self
            .banner_lists
            .get(&game)
            .map(|list| list.has(id))
            .unwrap_or(false);
        if known || self.custom.get(&game).is_some_and(|v| v.iter().any(|e| e.id == id)) {
            return;
        }
        // One-time cache read per new ID: the fetch worker saves raw before
        // replying, and screenshot mode loads from cache first.
        let kind = discovery::kind_for_id(game, id);
        let name = cache::load(game, id)
            .and_then(|raw| source::display_name(game, &raw))
            .unwrap_or_else(|| discovery::fallback_label(kind).to_string());
        // Persist the resolved name so it shows immediately next session
        // without a new request (banners/names.json).
        self.name_cache
            .insert(Self::name_key(game, id), name.clone());
        let _ = cache::save_names(&self.name_cache);
        self.custom.entry(game).or_default().insert(
            0,
            Entry {
                id: id.to_string(),
                name,
                kind,
                image_url: String::new(),
                is_new: false,
                re_resolved: false,
            },
        );
        // Task 5: the Viewing card shows right away; the image lookup runs in
        // the background through the same chain the banner check uses
        // (manifest -> page pattern -> scanner) and the card updates when the
        // reply arrives. The early-return above means one spawn per ID.
        self.resolve_custom_image(game, id, kind);
    }

    /// Background image lookup for a custom (user-typed) ID: resolves the
    /// image URL through the same `image_source` chain the banner check uses
    /// (manifest -> page pattern -> generic scanner), reading the raw page the
    /// fetch worker already saved. Runs on a worker thread; the reply arrives
    /// as `ImageMsg::Resolved` and updates the Viewing card. URLs only — bytes
    /// stay in memory. The resolved store's TTL rules prevent hammering: a
    /// fresh URL or a recent failure both skip the network.
    fn resolve_custom_image(&self, game: Game, id: &str, kind: banners::BannerKind) {
        let no_manifest = self.no_manifest;
        let mut store = self.resolved.clone();
        let tx = self.image_tx.clone();
        // Own the id so the worker thread satisfies the 'static bound.
        let id = id.to_string();
        let t0 = trace::timer();
        pool::spawn(move || {
            trace::log(&format!("imgresolve start game={game:?} id={id}"));
            let resolved = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let raw = cache::load(game, &id);
                // Score candidate URLs by the banner's real name when the page
                // carries one, otherwise the bare ID.
                let lookup = raw
                    .as_deref()
                    .and_then(|raw| source::display_name(game, raw))
                    .unwrap_or_else(|| format!("#{}", id));
                let manifest = if no_manifest {
                    None
                } else {
                    fetch::get(image_source::MANIFEST_URL)
                        .ok()
                        .and_then(|json| image_source::Manifest::parse(&json))
                };
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                image_source::resolve(
                    &image_source::ResolveTarget {
                        game,
                        id: &id,
                        name: &lookup,
                        kind,
                        page_html: raw.as_deref(),
                        manifest: manifest.as_ref(),
                    },
                    &mut store,
                    now,
                    &|url: &str| image_source::verify_url(url, image_source::origin(game)),
                    no_manifest,
                )
            }));
            let url = resolved
                .ok()
                .and_then(|r| r.map(|(url, _)| url))
                .unwrap_or_default();
            trace::log(&format!(
                "imgresolve end game={game:?} id={id} url={} dur={}ms",
                if url.is_empty() { "none" } else { "found" },
                t0.elapsed_ms()
            ));
            let _ = tx.send(ImageMsg::Resolved {
                game,
                id: id.to_string(),
                url,
                store,
            });
        });
    }

    /// Kick off background image fetches for every banner-row entry that has
    /// an image URL and no texture, no failure, and no fetch in flight.
    /// Entries without a URL (newly discovered banners, custom IDs) get the
    /// placeholder and are never fetched — no retry loop, nothing invented.
    /// Disk cache is consulted first; cache hits and misses both decode on a
    /// worker thread and arrive as `ImageMsg::Ok`.
    fn ensure_row_images(&mut self) {
        let game = self.selected_game;
        let now = now_unix();
        let entries = self.row_entries(game);
        for (entry, _) in entries {
            if entry.image_url.is_empty() {
                // A later resolve (sidebar/custom lookup) may have found a
                // URL the saved entry does not carry.
                if let Some(url) = self.resolved.fresh_url(game, &entry.id, now) {
                    let mut synthetic = entry.clone();
                    synthetic.image_url = url.to_string();
                    self.ensure_one_image(game, &synthetic);
                    continue;
                }
            }
            self.ensure_one_image(game, &entry);
        }
    }

    /// Sidebar thumbnails use the same pipeline as the row: the URL comes
    /// from the saved banner list (seeded from the TS config or discovered),
    /// entries without one keep the gradient placeholder.
    fn ensure_sidebar_images(&mut self) {
        let now = now_unix();
        for (game, id) in self.cached.clone() {
            self.ensure_banner_list(game);
            // URL: saved list first, then the resolved store — a cached
            // banner the check never saved still shows its real image
            // (bug: #100046 kept a sidebar placeholder while
            // resolved-images.json already carried the URL).
            let url = self
                .banner_lists
                .get(&game)
                .and_then(|list| list.entries.iter().find(|e| e.id == id))
                .and_then(|e| (!e.image_url.is_empty()).then(|| e.image_url.clone()))
                .or_else(|| self.resolved.fresh_url(game, &id, now).map(str::to_string));
            let Some(url) = url else {
                // No URL anywhere: one background resolve per session (the
                // resolved store's TTL rules guard repeats), placeholder
                // meanwhile, never a retry loop.
                let key = banners::cache_key(&id);
                if !self.img_resolving.contains(&key)
                    && !self.img_pending.contains(&key)
                    && !self.img_failed.contains(&key)
                    && !self.resolved.recent_failure(game, &id, now)
                {
                    self.img_resolving.insert(key);
                    let kind = discovery::kind_for_id(game, &id);
                    self.resolve_custom_image(game, &id, kind);
                }
                continue;
            };
            let entry = Entry {
                id: id.clone(),
                name: String::new(),
                kind: discovery::kind_for_id(game, &id),
                image_url: url,
                is_new: false,
                re_resolved: false,
            };
            self.ensure_one_image(game, &entry);
        }
    }

    /// Fetch + decode one banner image into the in-memory texture cache.
    /// Entries without a URL are skipped (placeholder), failed ones never
    /// retry within the session. Bytes go to memory only — never to disk.
    /// The source site's own origin is sent as Referer so hotlink protection
    /// does not block the request (rule 1b).
    fn ensure_one_image(&mut self, game: Game, entry: &discovery::Entry) {
        if entry.image_url.is_empty() {
            return;
        }
        {
            // Static banners carry the TS fallbackImage; discovered ones do not.
            let statics: Vec<banners::CurrentBanner> = banners::current_banners(game);
            let key = banners::cache_key(&entry.id);
            if self.img_textures.contains_key(&key)
                || self.img_failed.contains(&key)
                || self.img_pending.contains(&key)
            {
                return;
            }
            // Background fetch: primary image, then the TS fallbackImage
            // (only static banners have one).
            self.img_pending.insert(key.clone());
            let id = entry.id.clone();
            let fallback = statics
                .iter()
                .find(|b| b.banner_id == entry.id)
                .map(|b| b.fallback_image_url.clone());
            let mut urls = vec![entry.image_url.clone()];
            urls.extend(fallback.flatten());
            let referer = image_source::origin(game);
            let tx = self.image_tx.clone();
            let t0 = trace::timer();
            pool::spawn(move || {
                trace::log(&format!("img start game={game:?} id={id} urls={}", urls.len()));
                for url in &urls {
                    if let Ok(body) = fetch::get_image(url, Some(referer))
                        && let Some(color) = decode_rgba(&body.bytes)
                    {
                        trace::log(&format!(
                            "img end game={game:?} id={id} result=ok url={url} dur={}ms",
                            t0.elapsed_ms()
                        ));
                        let _ = tx.send(ImageMsg::Ok {
                            key: key.clone(),
                            color,
                        });
                        return;
                    }
                }
                trace::log(&format!(
                    "img end game={game:?} id={id} result=err dur={}ms",
                    t0.elapsed_ms()
                ));
                let _ = tx.send(ImageMsg::Err {
                    key,
                    game,
                    id,
                });
            });
        }
    }

    /// Drain finished image messages into textures; keep repainting while
    /// any fetch is still in flight.
    fn drain_images(&mut self, ctx: &egui::Context) {
        loop {
            match self.image_rx.try_recv() {
                Ok(ImageMsg::Ok { key, color }) => {
                    self.img_pending.remove(&key);
                    // Bounded in-memory texture cache: only the oldest keys
                    // are evicted past the cap, never the whole cache.
                    for old in self.img_lru.touch(&key) {
                        self.img_textures.remove(&old);
                        self.img_sizes.remove(&old);
                    }
                    let size = egui::vec2(color.size[0] as f32, color.size[1] as f32);
                    let tex = ctx.load_texture(&key, color, egui::TextureOptions::LINEAR);
                    self.img_sizes.insert(key.clone(), size);
                    self.img_textures.insert(key, tex);
                }
                Ok(ImageMsg::Err { key, game, id }) => {
                    self.img_pending.remove(&key);
                    self.img_failed.insert(key.clone());
                    // The saved URL is gone upstream: mark the record stale so
                    // the next check re-resolves once. No retry loop — the
                    // failed key stays until a re-resolved URL replaces it.
                    self.resolved.mark_stale(game, &id);
                    self.resolved.save_if_dirty();
                }
                Ok(ImageMsg::Resolved { game, id, url, store }) => {
                    // Task 5: the custom ID's background lookup finished. Merge
                    // the worker's records, then update the Viewing card and
                    // start its texture fetch when a URL was found.
                    self.resolved.absorb(store);
                    self.resolved.save_if_dirty();
                    self.img_resolving.remove(&banners::cache_key(&id));
                    let updated: Option<Entry> = if url.is_empty() {
                        log::warn!("no banner image URL for {game:?} #{id}");
                        None
                    } else {
                        let mut updated = None;
                        if let Some(entries) = self.custom.get_mut(&game) {
                            for card in entries.iter_mut().filter(|c| c.id == id) {
                                card.image_url = url.clone();
                                updated = Some(card.clone());
                            }
                        }
                        updated
                    };
                    if let Some(entry) = updated {
                        self.ensure_one_image(game, &entry);
                    }
                    ctx.request_repaint();
                }
                Err(mpsc::TryRecvError::Empty) | Err(mpsc::TryRecvError::Disconnected) => break,
            }
        }
        if !self.img_pending.is_empty() {
            ctx.request_repaint_after(Duration::from_millis(150));
        }
    }

    /// Banner row: the full current set of the selected game (every entry of
    /// the saved list), dynamic "Viewing" cards at the front, uniform
    /// 260x110 cards,
    /// thin border, hover lift + glow, crimson border on the selected card.
    /// One row, horizontal scroll (wheel works on the row) — no wrapping,
    /// no uneven heights. The "Check for new banners" button sits above.
    fn show_banner_cards(&mut self, ui: &mut egui::Ui) {
        self.ensure_banner_list(self.selected_game);
        self.ensure_row_images();
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("Current banners")
                    .size(16.0)
                    .strong()
                    .color(theme::TEXT),
            );
            if !self.img_pending.is_empty() {
                ui.add(egui::Spinner::new().color(theme::ACCENT));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                self.check_button(ui);
            });
        });
        ui.add_space(6.0);
        // Kind filter, remembered per game (default All). The Collab tab
        // shows only while the game's current set has a collab banner.
        let filter = self.effective_filter(self.selected_game);
        let mut options: Vec<(BannerFilter, &'static str)> = BannerFilter::ALL.to_vec();
        if self.list_has_collab(self.selected_game) {
            options.push((BannerFilter::Collab, "Collab"));
        }
        ui.horizontal(|ui| {
            for (option, label) in &options {
                let resp = theme::hand(ui.selectable_label(filter == *option, *label));
                if resp.clicked() {
                    self.banner_filter.insert(self.selected_game, *option);
                }
                ui.add_space(6.0);
            }
        });
        let entries = self.row_entries(self.selected_game);
        egui::ScrollArea::horizontal()
            .id_salt("banner_row")
            .show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    for (i, (entry, tag)) in entries.iter().enumerate() {
                        self.banner_card(ui, entry, *tag, i);
                    }
                });
            });
    }

    /// One banner card; `index` staggers the entry fade, `tag` ("New",
    /// "Viewing") is a small chip at the top-right corner.
    fn banner_card(
        &mut self,
        ui: &mut egui::Ui,
        entry: &Entry,
        tag: Option<&'static str>,
        index: usize,
    ) {
        let (rect, response) = ui.allocate_exact_size(
            egui::vec2(theme::BANNER_CARD_W, theme::BANNER_CARD_H),
            egui::Sense::click(),
        );
        let response = theme::hand(response);
        let key = banners::cache_key(&entry.id);
        let selected = self.banner_id == entry.id;
        let hovered = response.hovered();
        let fade = theme::fade_progress(self.anim_elapsed_ms(), index);
        let ht = self.hover_t(ui, &format!("card:{key}"), hovered);
        let lift = theme::LIFT * ht;
        let r = egui::Rect::from_min_max(
            rect.min - egui::vec2(0.0, lift),
            rect.max - egui::vec2(0.0, lift),
        );
        let painter = ui.painter();
        let radius = egui::CornerRadius::same(theme::R_CARD);
        if selected || ht > 0.0 {
            // Soft glow behind the card, hover/selection only.
            let glow = if selected { 70 } else { (40.0 * ht) as u8 };
            if glow > 0 && fade > 0.5 {
                painter.rect_filled(
                    r.expand(3.0),
                    egui::CornerRadius::same(theme::R_CARD + 3),
                    theme::tint(theme::ACCENT, glow),
                );
            }
        }
        let fill = theme::CARD.lerp_to_gamma(theme::CARD_HOVER, ht);
        painter.rect_filled(r, radius, theme::with_fade(fill, fade));
        painter.rect_stroke(
            r,
            radius,
            egui::Stroke::new(1.0, if selected { theme::ACCENT } else { theme::BORDER }),
            egui::epaint::StrokeKind::Middle,
        );
        if selected {
            // Small crimson "Selected" badge, bottom-right inside the border.
            let dot = egui::pos2(r.max.x - 10.0, r.max.y - 10.0);
            painter.circle_filled(dot, 4.0, theme::ACCENT);
            painter.circle_stroke(dot, 4.0, egui::Stroke::new(1.5, theme::BG));
        }
        let inner = r.shrink(theme::CARD_PAD);
        let text_w = inner.width() - theme::BANNER_IMG - 8.0;
        // Left: title (max 3 lines, ellipsis; full text on hover) over
        // muted #id.
        let title = ellipsis_lines(ui.ctx(), &entry.name, text_w, 13.0, 3);
        let gal_title = ui.ctx().fonts_mut(|f| {
            f.layout(
                title,
                egui::FontId::proportional(13.0),
                theme::TEXT,
                text_w,
            )
        });
        painter.galley(inner.min, gal_title, theme::with_fade(theme::TEXT, fade));
        let gal_id = ui.ctx().fonts_mut(|f| {
            f.layout(
                format!("#{}", entry.id),
                egui::FontId::proportional(11.0),
                theme::MUTED,
                text_w,
            )
        });
        painter.galley(
            egui::pos2(inner.left(), inner.max.y - gal_id.size().y),
            gal_id,
            theme::with_fade(theme::MUTED, fade),
        );
        // Right: cover-cropped image, or dark gradient placeholder.
        let img = egui::Rect::from_min_max(
            egui::pos2(inner.max.x - theme::BANNER_IMG, inner.min.y),
            egui::pos2(inner.max.x, inner.max.y),
        );
        match self.img_textures.get(&key) {
            Some(tex) => {
                // Opaque backing: portrait PNGs with transparent margins
                // would otherwise show black bands inside the box.
                painter.rect_filled(img, egui::CornerRadius::same(theme::R_CHIP), theme::CARD);
                let tex_size = self
                    .img_sizes
                    .get(&key)
                    .copied()
                    .unwrap_or_else(|| egui::vec2(1.0, 1.0));
                let uv = cover_uv(tex_size, egui::vec2(img.width(), img.height()));
                painter.image(tex.id(), img, uv, egui::Color32::WHITE);
            }
            None => {
                gradient_bands(
                    painter,
                    img,
                    theme::with_fade(theme::CARD_HOVER, fade),
                    theme::with_fade(theme::BG, fade),
                );
                // Missing image: explicit tag on the placeholder; the card
                // still works. One tag, no retry loop.
                let gal = ui.ctx().fonts_mut(|f| {
                    f.layout(
                        "Image unavailable".to_string(),
                        egui::FontId::proportional(9.0),
                        theme::MUTED,
                        82.0,
                    )
                });
                let chip_size = gal.size() + egui::vec2(8.0, 5.0);
                let chip = egui::Rect::from_min_size(
                    egui::pos2(
                        inner.max.x - chip_size.x - 2.0,
                        inner.max.y - chip_size.y - 4.0,
                    ),
                    chip_size,
                );
                painter.rect_filled(
                    chip,
                    egui::CornerRadius::same(theme::R_CHIP),
                    theme::with_fade(theme::BG, fade),
                );
                painter.galley(
                    chip.min + egui::vec2(4.0, 2.5),
                    gal,
                    theme::with_fade(theme::MUTED, fade),
                );
            }
        }
        // Tag chip ("New" / "Viewing") at the top-right corner.
        if let Some(tag) = tag {
            let gal = ui.ctx().fonts_mut(|f| {
                f.layout(
                    tag.to_string(),
                    egui::FontId::proportional(10.0),
                    theme::TEXT,
                    64.0,
                )
            });
            let pad = egui::vec2(5.0, 2.5);
            let size = gal.size() + pad * 2.0;
            let top_right =
                egui::pos2(r.max.x - theme::CARD_PAD - size.x, r.min.y + theme::CARD_PAD);
            let chip = egui::Rect::from_min_size(top_right, size);
            painter.rect_filled(
                chip,
                egui::CornerRadius::same(theme::R_CHIP),
                theme::with_fade(theme::ACCENT, fade),
            );
            painter.galley(chip.min + pad, gal, theme::with_fade(theme::TEXT, fade));
        }
        let clicked = response.clicked();
        response.on_hover_text(&entry.name);
        if clicked {
            let ctx = ui.ctx().clone();
            self.banner_id = entry.id.clone();
            self.start_fetch(&ctx);
        }
    }

    /// The "Check for new banners" button: spinner + disabled while a check
    /// runs, "Backed off (Ns)" during the 429/403 backoff, otherwise the
    /// primary crimson button.
    fn check_button(&mut self, ui: &mut egui::Ui) {
        let now = now_unix();
        if self.check.running {
            ui.add_enabled(false, egui::Button::new("Checking..."));
            ui.add(egui::Spinner::new().color(theme::ACCENT));
            return;
        }
        let gate = self
            .check
            .gates
            .get(&self.selected_game)
            .copied()
            .unwrap_or_default();
        if now < gate.backoff_until {
            ui.add_enabled(
                false,
                egui::Button::new(format!("Backed off ({}s)", gate.backoff_until - now)),
            );
            return;
        }
        let button = egui::Button::new(
            egui::RichText::new("Check for new banners").color(egui::Color32::WHITE),
        )
        .corner_radius(egui::CornerRadius::same(theme::R_CHIP))
        .fill(theme::ACCENT);
        if theme::hand(ui.add(button)).clicked() {
            let ctx = ui.ctx().clone();
            self.on_check_click(&ctx);
        }
    }

    /// Button click: rule 5/6 decisions live in the unit-tested
    /// `discovery::check_action`; the UI only maps them to toast + start.
    fn on_check_click(&mut self, ctx: &egui::Context) {
        if self.check.running {
            return;
        }
        let now = now_unix();
        let game = self.selected_game;
        let stamp = discovery::list_stamp(&self.merged_list(game));
        let gate = self.check.gates.get(&game).copied().unwrap_or_default();
        // Button window: 2 minutes (bug #1) — a "latest" verdict older than
        // that re-probes instead of toasting from a stale cache.
        match discovery::check_action(now, &gate, stamp, discovery::CHECK_BYPASS_SECS) {
            CheckAction::Run => self.start_check(ctx, game, false),
            CheckAction::Cached(msg) => self.check_toast = Some((msg, false)),
            CheckAction::Paused(msg) => self.check_toast = Some((msg, true)),
        }
    }

    /// The saved list for `game`, with known-but-unsaved IDs merged in: raw
    /// cache entries newer than the list's per-series max were fetched
    /// successfully in an earlier session but the check never saved them
    /// (bug #1: the WuWa row stayed on the TS seed). Merging keeps the probe
    /// base — the max of saved list, cache and TS defaults — and the row
    /// complete. They are not discoveries, so they carry no "New" tag; older
    /// cached banners are not current and never reappear.
    fn merged_list(&mut self, game: Game) -> SavedList {
        self.ensure_banner_list(game);
        let mut list = self.banner_lists.get(&game).cloned().unwrap_or_default();
        let now = now_unix();
        // Candidates: cached IDs the saved list does not hold and that are
        // newer than the list's newest in their series. Collab and unknown
        // shapes have no series rule and never qualify.
        let mut additions: Vec<(String, u32, String)> = Vec::new();
        for (g, id) in cache::list() {
            if g != game || list.has(&id) {
                continue;
            }
            let Some(rule) = config::series_of(game, &id) else {
                continue;
            };
            let Some(tail) = rule.tail(&id) else {
                continue;
            };
            if list.highest(rule).is_some_and(|h| tail <= h) {
                continue;
            }
            additions.push((rule.prefix.to_string(), tail, id));
        }
        // Ascending by series then ID: characters before their weapons,
        // oldest of the new batch first.
        additions.sort();
        let mut batch: Vec<Entry> = Vec::new();
        for (_, _, id) in additions {
            let Some(rule) = config::series_of(game, &id) else {
                continue;
            };
            let name = self
                .name_cache
                .get(&Self::name_key(game, &id))
                .cloned()
                .unwrap_or_else(|| discovery::fallback_label(rule.kind).to_string());
            let image_url = self
                .resolved
                .fresh_url(game, &id, now)
                .unwrap_or("")
                .to_string();
            batch.push(Entry {
                id,
                name,
                kind: rule.kind,
                image_url,
                is_new: false,
                re_resolved: false,
            });
        }
        if !batch.is_empty() {
            // Newest first: the banners the user is waiting for lead the
            // row instead of hiding behind a horizontal scroll (bug #1).
            let mut merged = batch;
            merged.append(&mut list.entries);
            list.entries = merged;
            list.updated_at = now;
            if let Some(path) = cache::banners_file(game)
                && let Err(err) = list.save(&path)
            {
                log::warn!("{err}");
            }
            // Same session too: the row must show the merged banners at
            // once, not only after a restart (bug #1).
            self.banner_lists.insert(game, list.clone());
        }
        list
    }

    /// Start one background check for `game`. The worker does all network
    /// work (fetch + parse) and sleeps between probes; the UI only drains
    /// the reply.
    fn start_check(&mut self, ctx: &egui::Context, game: Game, auto: bool) {
        if self.check.running {
            return;
        }
        // Known-but-unsaved IDs join the list first (bug #1): the probe base
        // is the max of saved list, cache and TS defaults, and the stamp the
        // reply carries matches the list the probe actually saw.
        let list = self.merged_list(game);
        let stamp = discovery::list_stamp(&list);
        let (tx, rx) = mpsc::channel();
        self.check.running = true;
        self.check.auto = auto;
        self.check.rx = Some(rx);
        self.check.started = Some(std::time::Instant::now());
        self.check_retry = false;
        let mut store = self.resolved.clone();
        let no_manifest = self.no_manifest;
        pool::spawn(move || {
            let t0 = trace::timer();
            trace::log(&format!("check start game={game:?} auto={auto}"));
            // catch_unwind: a worker panic becomes a Blocked reply, never a
            // dead thread the UI would have to guess about.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let verify =
                    |url: &str| image_source::verify_url(url, image_source::origin(game));
                let deps = CheckDeps {
                    fetch: &fetch::get,
                    parse: &|g: Game, id: &str, raw: &str| source::parse(g, id, raw),
                    wait: &std::thread::sleep,
                    verify: &verify,
                    no_manifest,
                    // Overall budget: bounded spinner even on a slow site.
                    deadline: std::time::Instant::now()
                        + std::time::Duration::from_secs(CHECK_DEADLINE_SECS),
                };
                discovery::run_check(game, &list, &deps, &mut store)
            }))
            .unwrap_or_else(|_| Err("the banner check panicked".to_string()));
            let msg = match result {
                Ok(found) => CheckMsg::Found {
                    game,
                    found,
                    store,
                    stamp,
                },
                Err(err) => CheckMsg::Blocked { game, err, stamp },
            };
            trace::log(&format!(
                "check end game={game:?} auto={auto} result={} dur={}ms",
                if matches!(msg, CheckMsg::Found { .. }) { "found" } else { "blocked" },
                t0.elapsed_ms()
            ));
            let _ = tx.send(msg);
        });
        ctx.request_repaint_after(Duration::from_millis(200));
    }

    /// Schedule the next silent periodic check 15-20 minutes out (random
    /// jitter from the clock; no `rand` dependency needed).
    fn schedule_auto_check(&mut self) {
        let jitter = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as u64 % 300)
            .unwrap_or(0);
        self.auto_check_at = now_unix() + 900 + jitter;
    }

    /// Drain finished check messages; keep repainting while a check runs.
    fn drain_check(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.check.rx.take() else {
            return;
        };
        let mut received = false;
        let mut waiting = false;
        loop {
            match rx.try_recv() {
                Ok(msg) => {
                    received = true;
                    self.apply_check(msg);
                }
                Err(mpsc::TryRecvError::Empty) => {
                    waiting = true;
                    break;
                }
                Err(mpsc::TryRecvError::Disconnected) => break,
            }
        }
        if waiting {
            // Watchdog (bug A): a worker that never replies - hung request,
            // starved pool - must not keep the spinner and the 5 Hz repaint
            // alive forever. End the check honestly; a late reply, if it
            // ever arrives, still merges through `apply_check`.
            let hung = self
                .check
                .started
                .is_some_and(|t| t.elapsed() > Duration::from_secs(CHECK_WATCHDOG_SECS));
            if hung {
                self.check.rx = None;
                self.check.running = false;
                self.check.started = None;
                trace::log("check watchdog: worker never replied");
                self.check_toast = Some((
                    "The banner check stopped responding".to_string(),
                    true,
                ));
                self.check_retry = true;
                return;
            }
            self.check.rx = Some(rx);
            ctx.request_repaint_after(Duration::from_millis(200));
            return;
        }
        self.check.running = false;
        self.check.started = None;
        if !received {
            trace::log("check drain: channel disconnected with no reply");
            // Worker died before replying: honest wording, no backoff.
            self.check_retry = true;
            self.check_toast = Some((
                "The banner check stopped before finishing".to_string(),
                true,
            ));
        }
    }

    /// Apply one check result (rule 4/5/6).
    fn apply_check(&mut self, msg: CheckMsg) {
        let now = now_unix();
        match msg {
            CheckMsg::Found {
                game,
                found,
                store,
                stamp,
            } => {
                self.resolved.absorb(store);
                self.resolved.save_if_dirty();
                self.ensure_banner_list(game);
                // Re-resolved entries update an existing saved URL instead of
                // merging as new (rule 1b: a 404 re-resolves once).
                let (re_resolved, fresh_found): (Vec<_>, Vec<_>) =
                    found.into_iter().partition(|e| e.re_resolved);
                for entry in &re_resolved {
                    let key = banners::cache_key(&entry.id);
                    self.img_failed.remove(&key);
                    self.img_textures.remove(&key);
                    self.img_sizes.remove(&key);
                    self.img_pending.remove(&key);
                    if let Some(list) = self.banner_lists.get_mut(&game)
                        && let Some(saved) = list.entries.iter_mut().find(|e| e.id == entry.id)
                    {
                        saved.image_url = entry.image_url.clone();
                        if let Some(path) = cache::banners_file(game)
                            && let Err(err) = list.save(&path)
                        {
                            log::warn!("{err}");
                        }
                    }
                    if let Some(custom) = self.custom.get_mut(&game) {
                        for card in custom.iter_mut().filter(|c| c.id == entry.id) {
                            card.image_url = entry.image_url.clone();
                        }
                    }
                }
                let found = fresh_found;
                // Task rule 3: checks apply automatically. New entries join
                // the row; in a latest-only series the superseded IDs leave
                // it and fall back to history (the sidebar's Cached list
                // keeps them whenever a raw fetch exists). A failed or empty
                // check keeps the saved list untouched.
                let (added, pruned) = match self.banner_lists.get_mut(&game) {
                    Some(list) => {
                        let added = discovery::merge_new(list, found, now);
                        let pruned =
                            discovery::prune_superseded(list, config::for_game(game), now);
                        if added + pruned.len() > 0
                            && let Some(path) = cache::banners_file(game)
                            && let Err(err) = list.save(&path)
                        {
                            log::warn!("{err}");
                        }
                        (added, pruned)
                    }
                    None => (0, Vec::new()),
                };
                let gate = self.check.gates.entry(game).or_default();
                gate.last_check = now;
                gate.stamp = stamp;
                self.schedule_auto_check();
                if added + pruned.len() > 0 {
                    self.check_toast = Some(("Banners updated".to_string(), false));
                } else if !self.check.auto {
                    // Manual check with nothing new keeps the old toast;
                    // the silent periodic one stays silent.
                    self.check_toast =
                        Some(("You have the latest banners".to_string(), false));
                }
            }
            CheckMsg::Blocked { game, err, stamp } => {
                // Rule 6: keep the saved list, back off 60 s, never loop.
                // `last_check` stays: a blocked check is not a "latest"
                // verdict, so after the backoff the next click re-probes.
                let gate = self.check.gates.entry(game).or_default();
                gate.backoff_until = now + discovery::BACKOFF_SECS;
                gate.stamp = stamp;
                self.check_retry = true;
                self.check_toast = Some((format!("Banner check: {err}"), true));
            }
        }
    }

    /// Drain finished fetch messages. Runs in `WarpTool::logic`, before each
    /// `ui` pass, so state changes land before rendering reads them.
    ///
    /// The worker drops its sender as it finishes, so `Disconnected` right
    /// after a reply is the NORMAL end of a fetch and must never be shown.
    /// Only a disconnect with no reply at all (worker died before sending)
    /// surfaces, and with honest wording.
    fn drain_fetch(&mut self) {
        let Some(rx) = self.fetch_rx.take() else {
            return;
        };
        let mut waiting = false;
        let mut received = false;
        loop {
            match rx.try_recv() {
                Ok(msg) => {
                    received = true;
                    self.apply_msg(msg);
                }
                Err(mpsc::TryRecvError::Empty) => {
                    // Still running: keep the receiver and repaint soon.
                    waiting = true;
                    break;
                }
                Err(mpsc::TryRecvError::Disconnected) => break,
            }
        }
        if waiting {
            self.fetch_rx = Some(rx);
            return;
        }
        self.loading = false;
        if !received {
            trace::log("fetch drain: channel disconnected with no reply");
            self.error = Some("the fetch stopped before returning a result".to_string());
        }
    }

    /// Game selector change: clear the view, restore per-key state for the
    /// new selection, and ignore whatever the old game's fetch was doing.
    fn set_game(&mut self, game: Game) {
        if game == self.selected_game {
            return;
        }
        self.selected_game = game;
        self.invalidate_fetch();
        // The Collab tab only exists for games whose current set has a
        // collab banner; switching to a game without one falls back to All.
        self.ensure_banner_list(game);
        if self.banner_filter.get(&game) == Some(&BannerFilter::Collab)
            && !self.list_has_collab(game)
        {
            self.banner_filter.insert(game, BannerFilter::All);
        }
        self.error = None;
        let id = self.banner_id.trim().to_string();
        self.loaded = self.store.get(&(game, id)).cloned();
        self.reset_anim();
        // Codes belong to the game: drop the old list, keep nothing stale.
        self.codes.clear();
        self.codes_rx = None;
        self.codes_loading = false;
        self.codes_scroll = 0.0;
        self.codes_scroll_last = None;
        self.codes_copied.clear();
    }

    fn load_cached(&mut self, game: Game, id: &str) {
        self.selected_game = game;
        self.banner_id = id.to_string();
        self.invalidate_fetch();
        match cache::load(game, id) {
            Some(raw) => match source::parse(game, id, &raw) {
                Ok(stats) => {
                    for warning in chart::chance_sanity_warnings(&stats) {
                        log::warn!("{warning}");
                    }
                    let series = chart::series(&stats);
                    let peaks = Self::peak_rolls(&stats);
                    let loaded = Loaded {
                        game,
                        id: id.to_string(),
                        stats,
                        series,
                        peaks,
                        cache_age: None,
                    };
                    self.store.insert((game, id.to_string()), loaded.clone());
                    self.loaded = Some(loaded);
                    self.error = None;
                    self.reset_anim();
                }
                Err(err) => {
                    self.loaded = None;
                    self.error = Some(err);
                }
            },
            None => {
                self.loaded = None;
                self.error = Some(format!("no cached response for {} #{id}", game.label()));
            }
        }
    }

    /// Persistence key for a resolved display name: "{game}:{id}".
    fn name_key(game: Game, id: &str) -> String {
        format!("{}:{}", game.as_str(), id)
    }

    /// Fill in names for cached banners that only carry an ID: lift the name
    /// from the cached raw response (local file read, no network). Runs once
    /// at startup so the sidebar and header show real names for banners seen
    /// in an earlier session, without extra requests.
    fn backfill_names(&mut self) {
        let cached = cache::list();
        let mut changed = false;
        for (game, id) in cached {
            self.ensure_banner_list(game);
            let named_in_list = self
                .banner_lists
                .get(&game)
                .is_some_and(|l| {
                    l.entries
                        .iter()
                        .any(|e| e.id == id && !e.name.starts_with('#'))
                });
            let named_in_cache = self
                .name_cache
                .get(&Self::name_key(game, &id))
                .is_some_and(|n| !n.starts_with('#'));
            if named_in_list || named_in_cache {
                continue;
            }
            if let Some(raw) = cache::load(game, &id)
                && let Some(name) = source::display_name(game, &raw)
                && !name.starts_with('#')
            {
                self.name_cache.insert(Self::name_key(game, &id), name);
                changed = true;
            }
        }
        if changed {
            let _ = cache::save_names(&self.name_cache);
        }
    }

    /// Best real name for a banner ID, used by the page header: the saved
    /// list first, then the dynamic "Viewing" cards, then names persisted
    /// from earlier sessions. A bare `#id` placeholder is not a name, so it
    /// resolves to `None` and the header keeps its fallback — never a bare
    /// "#id" title.
    fn name_for(&self, game: Game, id: &str) -> Option<String> {
        let real = |entries: &[Entry]| {
            entries
                .iter()
                .find(|e| e.id == id)
                .map(|e| e.name.as_str())
                .filter(|n| !n.starts_with('#'))
                .map(|n| n.to_string())
        };
        if let Some(list) = self.banner_lists.get(&game)
            && let Some(name) = real(&list.entries)
        {
            return Some(name);
        }
        if let Some(name) = self.custom.get(&game).and_then(|v| real(v)) {
            return Some(name);
        }
        // Names persisted from previous sessions (banners/names.json).
        self.name_cache
            .get(&Self::name_key(game, id))
            .filter(|n| !n.starts_with('#'))
            .cloned()
    }

    /// Keeps the redeem-codes strip fed: cached list when fresh, otherwise a
    /// single background fetch. 30-minute cache window, 5-minute backoff
    /// after a failure, never a retry loop. Games without a codes source
    /// (WuWa) do nothing and keep the strip hidden.
    fn ensure_codes(&mut self) {
        let Some(src) = config::for_game(self.selected_game).codes else {
            return;
        };
        if !self.codes.is_empty() || self.codes_loading || self.codes_rx.is_some() {
            return;
        }
        if !self.codes_settings_read {
            self.codes_paused = settings::load().codes_scroll_paused;
            self.codes_settings_read = true;
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if now < self.codes_retry_at {
            return;
        }
        let Some(root) = cache::app_data_dir() else {
            return;
        };
        if let Some(cached) = codes::load_cached(&root, self.selected_game, codes::TTL_SECS) {
            self.codes = cached;
            return;
        }
        self.codes_loading = true;
        let (tx, rx) = mpsc::channel();
        let url = src.api_url.to_string();
        let game = self.selected_game;
        pool::spawn(move || {
            let t0 = trace::timer();
            let result = codes::fetch(&url);
            trace::log(&format!(
                "codes end game={game:?} result={} dur={}ms",
                if result.is_ok() { "ok" } else { "err" },
                t0.elapsed_ms()
            ));
            let _ = tx.send(result);
        });
        self.codes_rx = Some(rx);
    }

    fn drain_codes(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.codes_rx.take() else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(entries)) => {
                self.codes_loading = false;
                if !entries.is_empty() {
                    self.codes = entries;
                }
                if let Some(root) = cache::app_data_dir() {
                    let _ = codes::save(&root, self.selected_game, &self.codes);
                }
                ctx.request_repaint();
            }
            Ok(Err(_reason)) => {
                // Failed: keep the previous list, back off 5 minutes instead
                // of retrying in a loop.
                self.codes_loading = false;
                self.codes_retry_at = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs() + 300)
                    .unwrap_or(0);
            }
            Err(mpsc::TryRecvError::Empty) => self.codes_rx = Some(rx),
            Err(mpsc::TryRecvError::Disconnected) => self.codes_loading = false,
        }
    }

    /// "Redeem codes" marquee strip under the banner row (Genshin and HSR
    /// only). Manual wheel and drag always scroll; the slow left auto-scroll
    /// pauses on hover, drag, an unfocused window, an off-screen strip or
    /// the pause button, and repaints at most 30 fps while it runs. Cards
    /// are custom painted inside a clip so nothing leaks over neighbours.
    fn codes_strip_ui(&mut self, ui: &mut egui::Ui) {
        let Some(src) = config::for_game(self.selected_game).codes else {
            return;
        };
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new("REDEEM CODES")
                    .size(11.0)
                    .strong()
                    .color(theme::MUTED),
            );
            let status = if self.codes_loading {
                "checking…".to_string()
            } else if self.codes.is_empty() {
                "no active codes right now".to_string()
            } else {
                format!("{} active", self.codes.len())
            };
            ui.label(egui::RichText::new(status).size(11.0).color(theme::MUTED));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let label = if self.codes_paused { "Play" } else { "Pause" };
                if theme::hand(ui.small_button(label)).clicked() {
                    self.codes_paused = !self.codes_paused;
                    let mut s = settings::load();
                    s.codes_scroll_paused = self.codes_paused;
                    let _ = settings::save(&s);
                }
            });
        });
        if self.codes.is_empty() {
            return;
        }
        const CARD_W: f32 = 250.0;
        const GAP_X: f32 = 12.0;
        const HEIGHT: f32 = 96.0;
        let n = self.codes.len() as f32;
        let total = n * CARD_W + (n - 1.0) * GAP_X;
        let (strip_rect, strip_resp) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), HEIGHT),
            egui::Sense::drag(),
        );
        let mut offset = self.codes_scroll;
        let wheel = ui.input(|i| i.smooth_scroll_delta.x);
        if strip_resp.hovered() && wheel != 0.0 {
            offset -= wheel;
        }
        if strip_resp.dragged() {
            offset -= strip_resp.drag_delta().x;
        }
        let span = (total - strip_rect.width()).max(0.0);
        let focused = ui.input(|i| i.raw.focused);
        let on_strip = strip_resp.hovered() || strip_resp.dragged();
        let auto = !self.codes_paused
            && focused
            && ui.clip_rect().intersects(strip_rect)
            && !on_strip
            && span > 0.0;
        if auto {
            let now = std::time::Instant::now();
            let dt = self
                .codes_scroll_last
                .map(|t| now.duration_since(t).as_secs_f32())
                .unwrap_or(0.0)
                .min(0.1);
            offset = codes::scroll_step(offset, total, strip_rect.width(), dt, 20.0);
            self.codes_scroll_last = Some(now);
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(33));
        } else {
            self.codes_scroll_last = None;
        }
        let offset = offset.clamp(0.0, span);
        self.codes_scroll = offset;
        // "Copied" labels live 1.5 s; repaint only while one is showing.
        let now = std::time::Instant::now();
        self.codes_copied
            .retain(|_, t| now.duration_since(*t).as_secs_f32() < 1.5);
        if !self.codes_copied.is_empty() {
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
        }
        let prev_clip = ui.clip_rect();
        ui.set_clip_rect(strip_rect);
        let mut copy_click: Option<String> = None;
        let mut redeem: Option<(String, String)> = None;
        for (i, entry) in self.codes.iter().enumerate() {
            let x = strip_rect.min.x + i as f32 * (CARD_W + GAP_X) - offset;
            if x + CARD_W < strip_rect.min.x || x > strip_rect.max.x {
                continue;
            }
            let r = egui::Rect::from_min_max(
                egui::pos2(x, strip_rect.min.y),
                egui::pos2(x + CARD_W, strip_rect.max.y),
            );
            let painter = ui.painter();
            painter.rect_filled(r, egui::CornerRadius::same(theme::R_CARD), theme::CARD);
            painter.rect_stroke(
                r,
                egui::CornerRadius::same(theme::R_CARD),
                egui::Stroke::new(1.0, theme::BORDER),
                egui::epaint::StrokeKind::Middle,
            );
            let gal_code = ui.fonts_mut(|f| {
                f.layout(
                    entry.code.clone(),
                    egui::FontId::proportional(14.0),
                    theme::TEXT,
                    CARD_W - 24.0,
                )
            });
            painter.galley(
                egui::pos2(r.min.x + 12.0, r.min.y + 10.0),
                gal_code,
                egui::Color32::WHITE,
            );
            let mut rewards = entry.rewards.clone();
            if rewards.chars().count() > 44 {
                rewards = rewards.chars().take(43).collect::<String>() + "…";
            }
            let gal_rew = ui.fonts_mut(|f| {
                f.layout(
                    rewards,
                    egui::FontId::proportional(11.0),
                    theme::MUTED,
                    CARD_W - 24.0,
                )
            });
            painter.galley(
                egui::pos2(r.min.x + 12.0, r.min.y + 32.0),
                gal_rew,
                egui::Color32::WHITE,
            );
            // Buttons only while the card is fully inside the strip, so a
            // half-scrolled card never shows a clipped control.
            if r.min.x >= strip_rect.min.x && r.max.x <= strip_rect.max.x {
                let by = r.max.y - 32.0;
                let copied = self.codes_copied.contains_key(&entry.code);
                let copy_rect =
                    egui::Rect::from_min_size(egui::pos2(r.min.x + 12.0, by), egui::vec2(64.0, 22.0));
                let copy_resp = theme::hand(ui.interact(
                    copy_rect,
                    egui::Id::new(("codes_copy", self.selected_game, i)),
                    egui::Sense::click(),
                ));
                self.paint_chip_button(
                    ui,
                    copy_rect,
                    if copied { "Copied" } else { "Copy" },
                    copy_resp.hovered(),
                    copied,
                );
                if copy_resp.clicked() {
                    copy_click = Some(entry.code.clone());
                }
                let redeem_rect =
                    egui::Rect::from_min_size(egui::pos2(r.min.x + 84.0, by), egui::vec2(72.0, 22.0));
                let redeem_resp = theme::hand(ui.interact(
                    redeem_rect,
                    egui::Id::new(("codes_redeem", self.selected_game, i)),
                    egui::Sense::click(),
                ));
                self.paint_chip_button(ui, redeem_rect, "Redeem", redeem_resp.hovered(), false);
                if redeem_resp.clicked() {
                    redeem = Some((
                        entry.code.clone(),
                        src.redeem_url.replace("{code}", entry.code.trim()),
                    ));
                }
            }
        }
        ui.set_clip_rect(prev_clip);
        if let Some(code) = copy_click {
            ui.ctx().copy_text(code.clone());
            self.codes_copied.insert(code, std::time::Instant::now());
        }
        if let Some((code, url)) = redeem {
            ui.ctx().copy_text(code);
            ui.ctx().open_url(egui::OpenUrl::same_tab(url));
        }
    }

    /// One flat chip button inside the codes strip, custom painted so the
    /// marquee clip covers it completely.
    fn paint_chip_button(
        &self,
        ui: &egui::Ui,
        rect: egui::Rect,
        text: &str,
        hovered: bool,
        accent: bool,
    ) {
        let painter = ui.painter();
        let fill = if accent {
            theme::ACCENT_TINT
        } else if hovered {
            theme::CARD_HOVER
        } else {
            theme::CARD
        };
        painter.rect_filled(rect, egui::CornerRadius::same(theme::R_CHIP), fill);
        painter.rect_stroke(
            rect,
            egui::CornerRadius::same(theme::R_CHIP),
            egui::Stroke::new(
                1.0,
                if accent { theme::ACCENT_BORDER } else { theme::BORDER },
            ),
            egui::epaint::StrokeKind::Middle,
        );
        let color = if accent { theme::ACCENT } else { theme::TEXT };
        let galley = ui.fonts_mut(|f| {
            f.layout(
                text.to_string(),
                egui::FontId::proportional(11.0),
                color,
                rect.width(),
            )
        });
        painter.galley(
            egui::pos2(
                rect.center().x - galley.size().x / 2.0,
                rect.center().y - galley.size().y / 2.0,
            ),
            galley,
            egui::Color32::WHITE,
        );
    }

    /// Header: the banner title ("<name> · #id") plus the cache-protection
    /// age note. The old [Copy summary] button was removed with the summary
    /// string itself.
    fn show_header(&self, ui: &mut egui::Ui) {
        let Some(loaded) = self.loaded.as_ref() else {
            ui.label(
                egui::RichText::new("No data yet — fetch a banner or pick a cached entry.")
                    .color(theme::MUTED),
            );
            return;
        };
        ui.horizontal(|ui| {
            let title = match self.name_for(loaded.game, &loaded.id) {
                Some(name) => format!("{} · #{}", name, loaded.id),
                None => format!("Banner #{} · {}", loaded.id, loaded.game.label()),
            };
            ui.label(
                egui::RichText::new(title)
                    .size(17.0)
                    .strong()
                    .color(theme::TEXT),
            );
        });
        // Cache-protection path: the fresh response lost its histogram and
        // the cached one is shown instead. Say when it was updated.
        if let Some(age) = loaded.cache_age {
            ui.label(
                egui::RichText::new(format!("last updated {} ago", ago(age)))
                    .size(12.0)
                    .color(theme::MUTED),
            );
        }
    }

    /// Stat cards in display order. Users and 50/50 win appear ONLY when the
    /// source reports real data; every other card is always present.
    fn card_specs(&self, loaded: &Loaded) -> Vec<Card> {
        let stats = &loaded.stats;
        // Site-change fallback (WuWa Dec-2026): no histogram, only the totals
        // the page still reports. Median, soft pity rate, lucky peaks,
        // shortcut and sweep all need the histogram, so they stay hidden.
        if !stats.histogram_available {
            let mut cards = Vec::new();
            if stats.total_pulls_5 > 0 {
                cards.push(Card::Num {
                    title: format!("Total 5{}", self.symbols.star),
                    value: stats.total_pulls_5 as f64,
                    decimals: 0,
                    suffix: String::new(),
                });
            }
            if stats.users > 0 {
                cards.push(Card::Num {
                    title: "Users".to_string(),
                    value: stats.users as f64,
                    decimals: 0,
                    suffix: String::new(),
                });
            }
            for (label, value) in &stats.extra_totals {
                cards.push(Card::Num {
                    title: label.clone(),
                    value: *value as f64,
                    decimals: 0,
                    suffix: String::new(),
                });
            }
            return cards;
        }
        // Same cutoff rule as NOTES.md: WuWa peaks are
        // measured against hard pity, everything else against soft pity.
        let window = stats.pity_window();
        let cutoff = if stats.game == Game::WuWa {
            window.hard_pity
        } else {
            window.soft_pity_start
        };
        let peaks = model::detect_lucky_peaks(stats);
        let shortcut = format::shortcut_string(&peaks, cutoff);
        let steps = format::sweep_path(&peaks, cutoff);

        let mut cards = vec![Card::Num {
            title: format!("Total 5{}", self.symbols.star),
            value: stats.total_pulls_5 as f64,
            decimals: 0,
            suffix: String::new(),
        }];
        if stats.users > 0 {
            cards.push(Card::Num {
                title: "Users".to_string(),
                value: stats.users as f64,
                decimals: 0,
                suffix: String::new(),
            });
        }
        let median = stats.median_roll();
        if median > 0 {
            cards.push(Card::Num {
                title: "Median roll".to_string(),
                value: median as f64,
                decimals: 0,
                suffix: String::new(),
            });
        }
        // Card label shows the banner's real soft-pity window from the
        // GameConfig table; the copied summary string keeps its fixed format.
        cards.push(Card::Num {
            title: format!(
                "Soft pity rate ({}-{})",
                window.soft_pity_start, window.soft_pity_end
            ),
            value: stats.soft_pity_rate(),
            decimals: 2,
            suffix: "%".to_string(),
        });
        if let Some(rate) = stats.win_rate() {
            cards.push(Card::Num {
                title: "50/50 win".to_string(),
                value: rate as f64,
                decimals: 0,
                suffix: "%".to_string(),
            });
        }
        let peak_lines: Vec<String> = if peaks.is_empty() {
            vec![DASH.to_string()]
        } else {
            peaks
                .iter()
                .map(|p| format!("#{} · {:.2}%", p.roll, p.chance * 100.0))
                .collect()
        };
        cards.push(Card::Lines {
            title: "Lucky peaks".to_string(),
            lines: peak_lines,
        });
        cards.push(Card::Lines {
            title: "Shortcut".to_string(),
            lines: vec![if shortcut.is_empty() {
                DASH.to_string()
            } else {
                shortcut
            }],
        });
        let sweep_lines: Vec<String> = if steps.is_empty() {
            vec![DASH.to_string()]
        } else {
            steps
                .iter()
                .map(|s| {
                    format!(
                        "{}x1 → {}x10 → #{} ({:.1}%)",
                        s.singles,
                        s.x10s,
                        s.lands_on,
                        s.chance * 100.0
                    )
                })
                .collect()
        };
        cards.push(Card::Lines {
            title: "Sweep".to_string(),
            lines: sweep_lines,
        });
        cards
    }

    /// Stat card grid: rows wrap and stretch to fill the width exactly, so
    /// hidden cards leave no gap and nothing clips. Numbers count up and
    /// cards fade in staggered while the entry animation runs.
    fn show_cards(&self, ui: &mut egui::Ui, cards: &[Card]) {
        if cards.is_empty() {
            return;
        }
        let elapsed = self.anim_elapsed_ms();
        let avail = ui.available_width();
        let per_row = (((avail + theme::GAP) / (theme::CARD_MIN_W + theme::GAP)).floor() as usize)
            .clamp(1, cards.len());
        let spacing = ui.spacing_mut().item_spacing;
        ui.spacing_mut().item_spacing = egui::vec2(theme::GAP, theme::GAP);
        let mut index = 0usize;
        for row in cards.chunks(per_row) {
            let n = row.len() as f32;
            let card_w = (avail - theme::GAP * (n - 1.0)) / n;
            let max_lines = row.iter().map(|c| c.lines().len()).max().unwrap_or(1);
            let row_h = 14.0 + 6.0 + max_lines as f32 * 18.0 + 2.0 * theme::CARD_PAD;
            let row_rect = egui::Rect::from_min_size(
                ui.next_widget_position(),
                egui::vec2(avail, row_h),
            );
            for (i, card) in row.iter().enumerate() {
                let rect = egui::Rect::from_min_size(
                    egui::pos2(row_rect.left() + i as f32 * (card_w + theme::GAP), row_rect.top()),
                    egui::vec2(card_w, row_h),
                );
                let hovered = ui
                    .interact(rect, ui.id().with(index), egui::Sense::hover())
                    .hovered();
                draw_card(ui, card, index, rect, hovered, elapsed);
                index += 1;
            }
            ui.advance_cursor_after_rect(row_rect);
        }
        ui.spacing_mut().item_spacing = spacing;
    }

    /// Measure one chip's pixel width and the shared chip height with a
    /// detached probe UI. `Frame` scopes inside `horizontal_wrapped` never
    /// wrap and report their full desired width, so rows are packed by hand;
    /// widths are cached per step signature (they only change with data).
    fn measure_chips(
        &mut self,
        ctx: &egui::Context,
        steps: &[strategy::Step],
    ) -> (Vec<f32>, f32) {
        let sig: String = steps
            .iter()
            .map(|s| {
                format!(
                    "{}|{}|{}",
                    s.kind.label(s.count),
                    s.range(),
                    s.chance
                )
            })
            .collect::<Vec<_>>()
            .join(";");
        if let Some((cached, widths, h)) = self.strategy_measure.as_ref()
            && *cached == sig
        {
            return (widths.clone(), *h);
        }
        let mut widths = Vec::with_capacity(steps.len());
        let mut h = 0.0f32;
        let probe_rect =
            egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(8192.0, 8192.0));
        let mut probe = egui::Ui::new(
            ctx.clone(),
            egui::Id::new("chip_probe"),
            egui::UiBuilder::new().max_rect(probe_rect),
        );
        for s in steps {
            let r = probe.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(s.kind.label(s.count))
                        .size(12.0)
                        .strong()
                        .color(theme::TEXT),
                );
                ui.add_space(10.0);
                ui.label(
                    egui::RichText::new(s.range()).size(10.0).color(theme::MUTED),
                );
                ui.add_space(10.0);
                ui.label(
                    egui::RichText::new(format!("{}%", s.chance))
                        .size(10.0)
                        .color(theme::ACCENT),
                );
            });
            let rect = r.response.rect;
            widths.push(rect.width() + 20.0); // chip side margins
            h = h.max(rect.height());
        }
        self.strategy_measure = Some((sig, widths.clone(), h + 12.0)); // 6px top/bottom padding
        (widths, h + 12.0)
    }

    /// User pity card, directly above PULL STRATEGY: manual entry only
    /// (bug B: no log scanning, no import). Saved per `(game, pool)`, so
    /// the value survives switching between banners of the same type.
    fn show_own_pity(&mut self, ui: &mut egui::Ui, steps: &[strategy::Step]) {
        let Some(loaded) = self.loaded.as_ref() else {
            return;
        };
        let game = loaded.stats.game;
        let id = loaded.id.clone();
        let hard5 = loaded.stats.pity_window().hard_pity;
        let pool = own_data::pool_for(game, &id);
        let key = own_data::pity_key(game, pool);
        if self.pity_view_key.as_deref() != Some(key.as_str()) {
            self.pity_view_key = Some(key);
            self.own_pity = own_data::get_pity(game, pool);
            self.pity_edit = None;
        }
        egui::Frame::new()
            .fill(theme::CARD)
            .stroke(egui::Stroke::new(1.0, theme::BORDER))
            .corner_radius(theme::R_CARD)
            .inner_margin(theme::CARD_PAD)
            .show(ui, |ui| {
                // Without a saved value the card shows only "Set your pity".
                if self.own_pity.is_some() {
                    ui.horizontal(|ui| {
                        ui.label(egui::RichText::new("Your pity").strong().color(theme::TEXT));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let edit_open = self.pity_edit.is_some();
                            let label = if edit_open { "Close editor" } else { "Edit" };
                            if theme::hand(ui.small_button(label)).clicked() {
                                self.open_pity_editor();
                            }
                        });
                    });
                }
                match self.own_pity.clone() {
                    Some(state) => {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(own_data::pity_line(&state))
                                    .strong()
                                    .size(18.0)
                                    .color(theme::TEXT),
                            );
                            for tag in own_data::guarantee_tags(&state) {
                                ui.label(egui::RichText::new(tag).color(theme::ACCENT));
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        egui::RichText::new(own_data::updated_ago(&state))
                                            .color(theme::MUTED),
                                    );
                                },
                            );
                        });
                        ui.add_space(4.0);
                        self.pity_progress_bar(ui, game, pool, &state);
                        ui.add_space(6.0);
                        // Two plain lines computed from the strategy steps'
                        // real from/to values (never the chip text).
                        let (now, then) =
                            own_data::advisor(state.pity_5, state.hard_pity_5, steps);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(format!("Now: {now}")).color(theme::TEXT),
                            )
                            .wrap(),
                        );
                        if let Some(then) = then {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(format!("Then: {then}"))
                                        .color(theme::MUTED),
                                )
                                .wrap(),
                            );
                        }
                    }
                    None => {
                        // A `right_to_left` scope placed directly in a top-down
                        // ui swallows the whole remaining scroll height; bound it
                        // to one button row so later sections stay on-screen.
                        let size =
                            egui::vec2(ui.available_width(), ui.spacing().interact_size.y);
                        ui.allocate_ui_with_layout(
                            size,
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                if theme::hand(ui.button("Set your pity")).clicked() {
                                    self.open_pity_editor();
                                }
                            },
                        );
                    }
                }
                self.own_pity_editor(ui, game, pool, hard5);
            });
    }

    /// Pity progress bar: full width = hard pity, the soft-pity zone tinted
    /// accent, the filled part solid accent.
    fn pity_progress_bar(&self, ui: &mut egui::Ui, game: Game, pool: &str, state: &own_data::PityState) {
        let cfg = config::for_game(game);
        let range = if pool == "weapon" { &cfg.weapon } else { &cfg.character };
        let hard = state.hard_pity_5.max(1);
        let (rect, _) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 8.0), egui::Sense::hover());
        let painter = ui.painter();
        painter.rect_filled(rect, egui::CornerRadius::same(4), theme::CARD_HOVER);
        let x = |roll: u32| {
            rect.left() + (roll as f32 / hard as f32).clamp(0.0, 1.0) * rect.width()
        };
        let soft = range.soft_start.min(hard);
        if soft < hard {
            painter.rect_filled(
                egui::Rect::from_two_pos(
                    egui::pos2(x(soft), rect.top()),
                    egui::pos2(x(hard), rect.bottom()),
                ),
                egui::CornerRadius::same(4),
                theme::tint(theme::ACCENT, 48),
            );
        }
        let filled = state.pity_5.min(hard);
        if filled > 0 {
            painter.rect_filled(
                egui::Rect::from_two_pos(
                    egui::pos2(rect.left(), rect.top()),
                    egui::pos2(x(filled), rect.bottom()),
                ),
                egui::CornerRadius::same(4),
                theme::ACCENT,
            );
        }
    }

    /// Opens the manual editor, seeded from the saved state exactly once
    /// (bug B: re-seeding from the saved state every frame is what made
    /// typed values reset to 0).
    fn open_pity_editor(&mut self) {
        self.pity_edit = if self.pity_edit.is_some() {
            None
        } else {
            Some(PityEditor {
                text: self
                    .own_pity
                    .as_ref()
                    .map(|s| s.pity_5.to_string())
                    .unwrap_or_default(),
                guaranteed: self.own_pity.as_ref().and_then(|s| s.guaranteed_5) == Some(true),
            })
        };
    }

    /// Manual pity editor: numeric field (Enter saves, Esc cancels), one
    /// "5★ guaranteed" checkbox, and Save disabled until the value is a
    /// plain number in `0..=(hard - 1)`.
    fn own_pity_editor(&mut self, ui: &mut egui::Ui, game: Game, pool: &str, hard5: u32) {
        let mut save_value: Option<u32> = None;
        let mut guaranteed_saved = false;
        let mut close = false;
        if let Some(ed) = self.pity_edit.as_mut() {
            ui.add_space(6.0);
            let parsed = own_data::parse_pity_input(&ed.text, hard5);
            let mut enter = false;
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("5★ pity").color(theme::MUTED));
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut ed.text)
                        .desired_width(48.0)
                        .hint_text(format!("0-{}", hard5.saturating_sub(1))),
                );
                if resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    enter = true;
                }
            });
            let invalid = own_data::parse_pity_input(&ed.text, hard5)
                .err()
                .filter(|_| !ed.text.trim().is_empty());
            if let Some(msg) = invalid {
                ui.label(egui::RichText::new(msg).color(theme::MUTED));
            }
            let mut guaranteed = ed.guaranteed;
            if ui
                .checkbox(&mut guaranteed, "5★ guaranteed (next 5★ is the featured one)")
                .changed()
            {
                ed.guaranteed = guaranteed;
            }
            guaranteed_saved = ed.guaranteed;
            let mut save_clicked = false;
            let mut cancel_clicked = false;
            ui.horizontal(|ui| {
                let save = if parsed.is_ok() {
                    theme::hand(ui.button("Save"))
                } else {
                    ui.add_enabled(false, egui::Button::new("Save"))
                };
                let cancel = theme::hand(ui.button("Cancel"));
                save_clicked = save.clicked();
                cancel_clicked = cancel.clicked();
            });
            if cancel_clicked || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                close = true;
            }
            if (enter || save_clicked) && parsed.is_ok() {
                save_value = parsed.ok();
            }
        }
        if close {
            self.pity_edit = None;
            return;
        }
        let Some(value) = save_value else {
            return;
        };
        let state = own_data::PityState {
            pity_5: value,
            hard_pity_5: hard5,
            guaranteed_5: Some(guaranteed_saved),
            updated_at: 0,
            source: "manual".to_string(),
        };
        match own_data::set_pity(game, pool, state.clone()) {
            Ok(()) => {
                self.own_pity = Some(state);
                self.pity_edit = None;
            }
            Err(e) => self.error = Some(e),
        }
    }

    /// PULL STRATEGY card, ported from the TS `pullStrategy` useMemo
    /// (WarpAnalyzer.tsx:476-521). Hidden entirely when there are no steps.
    /// Card and chips are allocated manually: a `Frame` scope reports its
    /// full desired width, which would widen the page's scroll content and
    /// push every later widget (including the chart) past the viewport.
    fn show_strategy(&mut self, ui: &mut egui::Ui, steps: &[strategy::Step], you: Option<u32>) {
        if steps.is_empty() {
            return;
        }
        let elapsed = self.anim_elapsed_ms();
        let avail = ui.available_width();
        let inner = avail - 2.0 * theme::PAD;
        let (widths, chip_h) = self.measure_chips(ui.ctx(), steps);
        // Greedy wrap of chips into rows at the available width.
        let mut rows: Vec<Vec<usize>> = Vec::new();
        let mut row: Vec<usize> = Vec::new();
        let mut x = 0.0;
        for (i, w) in widths.iter().enumerate() {
            if !row.is_empty() && x + w > inner {
                rows.push(std::mem::take(&mut row));
                x = 0.0;
            }
            row.push(i);
            x += w + 8.0;
        }
        if !row.is_empty() {
            rows.push(row);
        }
        let header_h = 20.0;
        let rows_h =
            rows.len() as f32 * chip_h + (rows.len() as f32 - 1.0) * 8.0;
        let card_h = 2.0 * theme::PAD + header_h + 10.0 + rows_h;
        let (card_rect, _) =
            ui.allocate_exact_size(egui::vec2(avail, card_h), egui::Sense::hover());
        ui.painter().rect(
            card_rect,
            egui::CornerRadius::same(theme::R_CARD),
            theme::CARD,
            egui::Stroke::new(1.0, theme::BORDER),
            egui::StrokeKind::Inside,
        );
        // Header: target icon + title left, step count right.
        let header_rect = egui::Rect::from_min_size(
            egui::pos2(card_rect.left() + theme::PAD, card_rect.top() + theme::PAD),
            egui::vec2(inner, header_h),
        );
        let mut hui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(header_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let (icon_rect, _) = hui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
        ui.painter().circle_stroke(icon_rect.center(), 6.5, egui::Stroke::new(1.6, theme::ACCENT));
        ui.painter().circle_filled(icon_rect.center(), 2.4, theme::ACCENT);
        hui.label(
            egui::RichText::new("Pull Strategy")
                .size(16.0)
                .strong()
                .color(theme::TEXT),
        );
        hui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                egui::RichText::new(format!("{} steps calculated", steps.len()))
                    .size(11.0)
                    .color(theme::MUTED),
            );
        });
        // Chip rows, each chip a painted rounded rect + a child label row.
        let mut y = card_rect.top() + theme::PAD + header_h + 10.0;
        for row in &rows {
            let mut x = card_rect.left() + theme::PAD;
            for &i in row {
                let p = theme::fade_progress(elapsed, 6 + i);
                let (fill, stroke, action) = chip_colors(steps[i].kind);
                let cr =
                    egui::Rect::from_min_size(egui::pos2(x, y), egui::vec2(widths[i], chip_h));
                // "you are here": the chip whose range contains the user's
                // pity gets the accent border, tint, glow and a dot.
                let here = you.is_some_and(|p| steps[i].from <= p && p <= steps[i].to);
                if here {
                    ui.painter().rect_filled(
                        cr.expand(2.0),
                        egui::CornerRadius::same(theme::R_CHIP + 2),
                        theme::tint(theme::ACCENT, 40),
                    );
                }
                ui.painter().rect(
                    cr,
                    egui::CornerRadius::same(theme::R_CHIP),
                    theme::with_fade(
                        if here { theme::tint(theme::ACCENT, 26) } else { fill },
                        p,
                    ),
                    egui::Stroke::new(
                        if here { 1.4 } else { 1.0 },
                        theme::with_fade(if here { theme::ACCENT } else { stroke }, p),
                    ),
                    egui::StrokeKind::Inside,
                );
                if here {
                    ui.painter().circle_filled(
                        egui::pos2(cr.left() + 5.0, cr.center().y),
                        2.2,
                        theme::ACCENT,
                    );
                    let resp = ui.interact(
                        cr,
                        egui::Id::new(("strategy_chip_here", i)),
                        egui::Sense::hover(),
                    );
                    resp.on_hover_text("You are here");
                }
                let mut cui = ui.new_child(
                    egui::UiBuilder::new()
                        .max_rect(egui::Rect::from_min_max(
                            cr.min + egui::vec2(10.0, 6.0),
                            cr.max - egui::vec2(10.0, 6.0),
                        ))
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                );
                cui.label(
                    egui::RichText::new(steps[i].kind.label(steps[i].count))
                        .size(12.0)
                        .strong()
                        .color(theme::with_fade(action, p)),
                );
                cui.add_space(10.0);
                cui.label(
                    egui::RichText::new(steps[i].range())
                        .size(10.0)
                        .color(theme::with_fade(theme::MUTED, p)),
                );
                cui.add_space(10.0);
                cui.label(
                    egui::RichText::new(format!("{}%", steps[i].chance))
                        .size(10.0)
                        .color(theme::with_fade(theme::ACCENT, p)),
                );
                x += widths[i] + 8.0;
            }
            y += chip_h + 8.0;
        }
    }

    /// One custom Painter chart (src/chart.rs). Series semantics live in
    /// chart::series + tests; `anim` drives the grow/draw-in entry
    /// animation. Pixel geometry is cached and only rebuilt when the
    /// allocated rect or the data changes. The chart fills the remaining
    /// window height, never below `theme::CHART_MIN_H` (the page then
    /// scrolls instead of squashing it).
    fn show_charts(&mut self, ui: &mut egui::Ui) {
        let Some(loaded) = self.loaded.as_ref() else {
            return;
        };
        // Site-change fallback (WuWa Dec-2026): no histogram, no chart. One
        // muted line explains it; no reserved height, the page simply ends.
        if !loaded.stats.histogram_available {
            ui.add_space(theme::GAP);
            ui.label(
                egui::RichText::new("Pity chart not available right now")
                    .size(12.0)
                    .color(theme::MUTED),
            );
            return;
        }
        // Reserve the page's bottom padding so the x-axis labels are never
        // clipped at the viewport edge inside the scroll area.
        let height = (ui.available_height() - 2.0 * theme::PAD).max(theme::CHART_MIN_H);
        let (chart_rect, response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), height),
            egui::Sense::hover(),
        );
        // Disjoint field borrows: `loaded` (series/peaks) stays immutable
        // while only `chart_cache` is touched.
        let loaded = match self.loaded.as_ref() {
            Some(l) => l,
            None => return,
        };
        self.chart_cache
            .ensure(chart_rect, &loaded.series, &loaded.peaks);
        let Some(layout) = self.chart_cache.layout() else {
            return;
        };
        let elapsed = self.anim_elapsed_ms();
        let you = self.own_pity.as_ref().map(|s| s.pity_5);
        chart::draw(
            ui,
            layout,
            &loaded.series,
            self.symbols.star,
            elapsed / theme::ANIM_MS,
            response.hover_pos(),
            you,
        );
    }

    /// Small dismissible notification row (fetch error or check result).
    /// Long messages wrap and collapse to one truncated line with a "Details"
    /// expander (the full text is also in the hover tooltip); the × is always
    /// visible. Returns `(dismissed, retry)`; `retry` offers a [Retry]
    /// button next to the × so a failed check or fetch can be re-run.
    fn toast_frame(&mut self, ui: &mut egui::Ui, msg: &str, is_err: bool, retry: bool) -> (bool, bool) {
        let (fill, stroke, text) = if is_err {
            (theme::ERROR_BG, theme::ERROR_BORDER, theme::ERROR_TEXT)
        } else {
            (theme::CARD, theme::BORDER, theme::TEXT)
        };
        // Long messages truncate to one line until expanded (bug: the long
        // red error text used to run past the right edge of the window).
        let long = msg.chars().count() > TOAST_INLINE_CHARS;
        let shown = toast_display(msg, self.toast_expanded);
        let mut dismissed = false;
        let mut retry_clicked = false;
        egui::Frame::group(ui.style())
            .fill(fill)
            .stroke(egui::Stroke::new(1.0, stroke))
            .corner_radius(egui::CornerRadius::same(theme::R_CARD))
            .inner_margin(egui::Margin::symmetric(12, 6))
            .show(ui, |ui| {
                // horizontal_top keeps the × at the top-right while the text
                // wraps to multiple lines.
                ui.horizontal_top(|ui| {
                    let label = ui.add(
                        egui::Label::new(egui::RichText::new(&shown).color(text)).wrap(),
                    );
                    if long {
                        label.on_hover_text(msg);
                        let btn_text = if self.toast_expanded { "Less" } else { "Details" };
                        if theme::hand(ui.small_button(btn_text)).clicked() {
                            self.toast_expanded = !self.toast_expanded;
                            ui.ctx().request_repaint();
                        }
                    }
                    if retry && theme::hand(ui.small_button("Retry")).clicked() {
                        retry_clicked = true;
                    }
                    if theme::hand(ui.small_button("\u{d7}")).clicked() {
                        dismissed = true;
                    }
                });
            });
        ui.add_space(theme::GAP);
        (dismissed, retry_clicked)
    }
}

/// Longest toast message shown inline before it collapses to "Details".
const TOAST_INLINE_CHARS: usize = 110;

/// Overall budget of one banner check (bug A): probes and re-resolves stop
/// at this point, so a slow site cannot stretch the spinner indefinitely.
const CHECK_DEADLINE_SECS: u64 = 90;

/// Watchdog for a check whose worker never replies at all (bug A): after
/// this long the check ends with a readable error and a Retry button.
const CHECK_WATCHDOG_SECS: u64 = 180;

/// Text shown for a toast message. Long messages collapse to one truncated
/// line (with an ellipsis) until the user expands them via "Details"; short
/// messages are shown verbatim. Pure so it is unit-testable.
fn toast_display(msg: &str, expanded: bool) -> String {
    if msg.chars().count() > TOAST_INLINE_CHARS && !expanded {
        let head: String = msg.chars().take(TOAST_INLINE_CHARS).collect();
        format!("{head}…")
    } else {
        msg.to_string()
    }
}

/// Cache-protection decision (WuWa, NOTES.md): a fresh response that lost
/// its histogram - or failed to parse - must never replace a cached entry
/// that has one. Pure so it is unit-testable without touching the file
/// system; the worker does the I/O around it.
///
/// Returns `true` when the cached entry should be shown instead of the
/// fresh response (and the cache must be left untouched).
fn wuwa_show_cached(fresh_histogram: bool, cached_histogram: bool) -> bool {
    !fresh_histogram && cached_histogram
}

/// Human age for the "last updated Xm ago" note.
fn ago(d: std::time::Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        "just now".to_string()
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    }
}

impl WarpTool {
    /// The "Cached" section: one row per cached (game, id).
    fn cached_rows(&mut self, ui: &mut egui::Ui) {
        ui.add_space(8.0);
        ui.separator();
        ui.add_space(6.0);
        ui.strong("Cached");
        if self.cached.is_empty() {
            ui.weak("none yet");
        }
        // Same visual language as the current-banner cards: rounded thin
        // border, hover lift + glow, crimson border on the selected entry,
        // image box right (cover crop) or gradient placeholder.
        for (game, id) in self.cached.clone() {
            let selected_row = game == self.selected_game && self.banner_id == id;
            // Name on the first line, "<game> #id" underneath - never a bare
            // "#id". The name comes from the saved list / custom card (filled
            // in by the source lookup); a tidy type label is the fallback.
            let name = self.name_for(game, &id).unwrap_or_else(|| {
                discovery::fallback_label(discovery::kind_for_id(game, &id)).to_string()
            });
            // At most two lines, ellipsised by the layouter; full name on hover.
            let text_w = ui.available_width() - 52.0;
            let mut job = egui::text::LayoutJob {
                wrap: egui::text::TextWrapping {
                    max_width: text_w,
                    max_rows: 2,
                    break_anywhere: true,
                    overflow_character: Some('\u{2026}'),
                },
                ..Default::default()
            };
            job.append(
                &name,
                0.0,
                egui::TextFormat {
                    font_id: egui::FontId::proportional(12.0),
                    color: theme::TEXT,
                    ..Default::default()
                },
            );
            let gal_name = ui.ctx().fonts_mut(|f| f.layout_job(job));
            let gal_id = ui.ctx().fonts_mut(|f| {
                f.layout(
                    format!("{} #{}", game.label(), id),
                    egui::FontId::proportional(10.0),
                    theme::MUTED,
                    text_w,
                )
            });
            let row_box_h = (12.0 + gal_name.size().y + gal_id.size().y + 4.0).max(44.0);
            let (rect, response) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), row_box_h),
                egui::Sense::click(),
            );
            let response = theme::hand(response.on_hover_text(name));
            let hovered = response.hovered();
            let ht = self.hover_t(ui, &format!("row:{}:{}", game.label(), id), hovered);
            let lift = theme::LIFT * ht;
            let r = egui::Rect::from_min_max(
                rect.min - egui::vec2(0.0, lift),
                rect.max - egui::vec2(0.0, lift),
            );
            let painter = ui.painter();
            let radius = egui::CornerRadius::same(theme::R_CHIP);
            if ht > 0.0 {
                painter.rect_filled(
                    r.expand(2.0),
                    egui::CornerRadius::same(theme::R_CHIP + 2),
                    theme::tint(theme::ACCENT, (30.0 * ht) as u8),
                );
            }
            painter.rect_filled(
                r,
                radius,
                theme::CARD.lerp_to_gamma(theme::CARD_HOVER, ht),
            );
            painter.rect_stroke(
                r,
                radius,
                egui::Stroke::new(1.0, if selected_row { theme::ACCENT } else { theme::BORDER }),
                egui::epaint::StrokeKind::Middle,
            );
            if selected_row {
                let dot = egui::pos2(r.max.x - 9.0, r.max.y - 9.0);
                painter.circle_filled(dot, 3.5, theme::ACCENT);
                painter.circle_stroke(dot, 3.5, egui::Stroke::new(1.5, theme::BG));
            }
            let inner = r.shrink(6.0);
            let img = egui::Rect::from_min_max(
                egui::pos2(inner.max.x - 32.0, inner.min.y),
                egui::pos2(inner.max.x, inner.max.y),
            );
            let key = banners::cache_key(&id);
            match self.img_textures.get(&key) {
                Some(tex) => {
                    let tex_size = self
                        .img_sizes
                        .get(&key)
                        .copied()
                        .unwrap_or_else(|| egui::vec2(1.0, 1.0));
                    let uv = cover_uv(tex_size, egui::vec2(img.width(), img.height()));
                    painter.image(tex.id(), img, uv, egui::Color32::WHITE);
                }
                None => gradient_bands(painter, img, theme::CARD_HOVER, theme::BG),
            }
            let name_h = gal_name.size().y;
            let row_h = name_h + gal_id.size().y + 2.0;
            let top = inner.center().y - row_h / 2.0;
            painter.galley(egui::pos2(inner.left(), top), gal_name, theme::TEXT);
            painter.galley(
                egui::pos2(inner.left(), top + name_h + 2.0),
                gal_id,
                theme::MUTED,
            );
            if response.clicked() {
                self.load_cached(game, &id);
            }
            ui.add_space(6.0);
        }
    }
}

impl Tool for WarpTool {
    fn label(&self) -> &'static str {
        "Warp Analyzer"
    }

    /// Silent startup check (rule 7): armed here, started from `logic()`.
    /// Starting later matters for `--screenshot`: the request that sets the
    /// selected game is applied after `on_ready`, so checking immediately
    /// would probe the default game instead of the requested one.
    fn on_ready(&mut self, _ctx: &egui::Context) {
        self.ensure_banner_list(self.selected_game);
        self.startup_armed = true;
    }

    /// Screenshot gate: done once the silent startup check has finished.
    fn startup_check_done(&self) -> bool {
        !self.check.running
    }

    fn images_pending(&self) -> bool {
        !self.img_pending.is_empty()
    }

    fn logic(&mut self, ctx: &egui::Context) {
        self.drain_fetch();
        self.ensure_sidebar_images();
        self.drain_images(ctx);
        self.drain_check(ctx);
        self.ensure_codes();
        self.drain_codes(ctx);
        if std::mem::take(&mut self.startup_armed) {
            trace::log(&format!("check trigger=startup game={:?}", self.selected_game));
            self.start_check(ctx, self.selected_game, false);
        }
        // Task 4: silent periodic check every 15-20 minutes (random), never
        // while a fetch or check runs and never inside the 15-minute cache;
        // same rate limits as the button.
        let now = now_unix();
        if self.auto_check_at != u64::MAX
            && now >= self.auto_check_at
            && !self.check.running
            && !self.loading
        {
            let game = self.selected_game;
            let gate = self.check.gates.get(&game).copied().unwrap_or_default();
            let stamp = self
                .banner_lists
                .get(&game)
                .map(discovery::list_stamp)
                .unwrap_or(0);
            match discovery::check_action(now, &gate, stamp, discovery::CHECK_TTL_SECS) {
                CheckAction::Run => {
                    trace::log(&format!("check trigger=auto game={game:?}"));
                    self.check.auto = true;
                    self.start_check(ctx, game, true);
                }
                // Cached or backed off: try again in the next window.
                CheckAction::Cached(_) | CheckAction::Paused(_) => self.schedule_auto_check(),
            }
        }
        // Repaint only while an entry animation is still running.
        if self.anim_running() {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        ui.strong("Game");
        egui::ComboBox::from_id_salt("warp_game")
            .selected_text(self.selected_game.label())
            .show_ui(ui, |ui| {
                for game in Game::ALL {
                    if theme::hand(ui.selectable_label(
                        self.selected_game == game,
                        game.label(),
                    ))
                    .clicked()
                    {
                        self.set_game(game);
                    }
                }
            });
        ui.add_space(6.0);
        ui.strong("Banner ID");
        let response = ui.text_edit_singleline(&mut self.banner_id);
        if theme::hand(ui.button("Fetch")).clicked() {
            let ctx = ui.ctx().clone();
            self.start_fetch(&ctx);
        }
        if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            let ctx = ui.ctx().clone();
            self.start_fetch(&ctx);
        }
        if self.loading {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new());
                ui.weak("fetching…");
            });
            ui.ctx().request_repaint_after(Duration::from_millis(60));
        }
        // Everything below Fetch scrolls: the cached list can be long and
        // must never run past the panel into the footer.
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.cached_rows(ui);
            });
    }

    /// `--filter` (proof screenshots): preset the kind filter for a game.
    fn preset_banner_filter(&mut self, game: Game, filter: BannerFilter) {
        self.banner_filter.insert(game, filter);
    }

    fn on_screenshot_request(&mut self, game: Game, id: &str) -> bool {
        self.load_cached(game, id);
        self.note_custom(game, id);
        // Verification screenshots must show the settled state, not the
        // entry animation mid-flight: rewind the clock past the last
        // staggered fade so every card, bar and number is at full value.
        if let Some(start) = self.anim_start.as_mut() {
            *start = std::time::Instant::now() - std::time::Duration::from_secs(10);
        }
        true
    }

    fn ui(&mut self, ui: &mut egui::Ui) {
        // Real fetch errors and check results surface as small dismissible
        // toasts with the actual reason — never channel wording. They render
        // inline at the top of the panel: an `egui::Area` in the Foreground
        // layer still painted under the chart in this build, so inline is
        // the only place the toasts can be trusted.
        if let Some(err) = self.error.clone() {
            let (dismissed, retry) = self.toast_frame(ui, &err, true, true);
            if retry {
                let ctx = ui.ctx().clone();
                self.start_fetch(&ctx);
            }
            if dismissed {
                self.error = None;
            }
        }
        if let Some((msg, is_err)) = self.check_toast.clone() {
            let (dismissed, retry) = self.toast_frame(ui, &msg, is_err, self.check_retry);
            if retry {
                self.check_retry = false;
                let ctx = ui.ctx().clone();
                self.start_check(&ctx, self.selected_game, false);
            }
            if dismissed {
                self.check_toast = None;
                self.check_retry = false;
            }
        }
        if self.loading {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().color(theme::ACCENT));
                ui.label(egui::RichText::new("Fetching…").color(theme::MUTED));
            });
            ui.add_space(4.0);
        }
        self.show_banner_cards(ui);
        ui.add_space(theme::GAP);
        self.codes_strip_ui(ui);
        ui.add_space(theme::GAP);
        self.show_header(ui);
        ui.add_space(theme::GAP);
        if let Some(loaded) = self.loaded.as_ref() {
            let cards = self.card_specs(loaded);
            self.show_cards(ui, &cards);
            // User pity + next-move advisor sit above PULL STRATEGY (spec
            // order). The advisor reads the steps, so compute them once.
            // Both need the histogram, so they hide with it in the fallback.
            let steps = if loaded.stats.histogram_available {
                let window = loaded.stats.pity_window();
                let cutoff = if loaded.stats.game == Game::WuWa {
                    window.hard_pity
                } else {
                    window.soft_pity_start
                };
                let peaks = model::detect_lucky_peaks(&loaded.stats);
                let pairs: Vec<(u32, f64)> = peaks.iter().map(|p| (p.roll, p.chance)).collect();
                strategy::steps(&pairs, cutoff)
            } else {
                Vec::new()
            };
        self.show_own_pity(ui, &steps);
        let you = self.own_pity.as_ref().map(|s| s.pity_5);
        self.show_strategy(ui, &steps, you);
        }
        ui.add_space(theme::GAP);
        self.show_charts(ui);
    }
}

/// Draw one stat card into an already-allocated `rect`: rounded card surface,
/// thin border, staggered fade-in, count-up numbers, hover lift + glow.
fn draw_card(
    ui: &egui::Ui,
    card: &Card,
    index: usize,
    rect: egui::Rect,
    hovered: bool,
    elapsed_ms: f32,
) {
    let fade = theme::fade_progress(elapsed_ms, index);
    let lift = if hovered { theme::LIFT } else { 0.0 };
    let frame = egui::Rect::from_min_max(
        rect.min - egui::vec2(0.0, lift),
        rect.max - egui::vec2(0.0, lift),
    );
    let painter = ui.painter();
    let radius = egui::CornerRadius::same(theme::R_CARD);
    if hovered {
        // Soft glow/shadow under the lifted card.
        painter.rect_filled(
            frame.expand(3.0),
            egui::CornerRadius::same(theme::R_CARD + 2),
            egui::Color32::from_black_alpha(110),
        );
    }
    painter.rect_filled(
        frame,
        radius,
        if hovered { theme::CARD_HOVER } else { theme::CARD },
    );
    painter.rect_stroke(
        frame,
        radius,
        egui::Stroke::new(
            1.0,
            if hovered { theme::ACCENT_BORDER } else { theme::BORDER },
        ),
        egui::epaint::StrokeKind::Middle,
    );

    let small = egui::FontId::proportional(11.0);
    let value_font = egui::FontId::proportional(17.0);
    let line_font = egui::FontId::proportional(13.0);
    let left = frame.left() + theme::CARD_PAD;
    let mut y = frame.top() + theme::CARD_PAD;
    painter.text(
        egui::pos2(left, y),
        egui::Align2::LEFT_TOP,
        card.title(),
        small,
        theme::with_fade(theme::MUTED, fade),
    );
    y += 20.0;
    let count = theme::ease_out(elapsed_ms / theme::ANIM_MS);
    match card {
        Card::Num {
            value,
            decimals,
            suffix,
            ..
        } => {
            painter.text(
                egui::pos2(left, y),
                egui::Align2::LEFT_TOP,
                format!(
                    "{:.*}{}",
                    *decimals as usize,
                    value * f64::from(count),
                    suffix
                ),
                value_font,
                theme::with_fade(theme::TEXT, fade),
            );
        }
        Card::Lines { lines, .. } => {
            for line in lines {
                painter.text(
                    egui::pos2(left, y),
                    egui::Align2::LEFT_TOP,
                    line,
                    line_font.clone(),
                    theme::with_fade(theme::TEXT, fade),
                );
                y += 18.0;
            }
        }
    }
}

/// Fill / stroke / action-text colours for a strategy chip. x10 chips are
/// crimson-tinted; x1 chips are a neutral dark surface (never red) so their
/// labels - including the crimson chance % - stay readable. Extracted as a
/// pure function so the colour contract is unit-tested.
fn chip_colors(kind: strategy::Kind) -> (egui::Color32, egui::Color32, egui::Color32) {
    match kind {
        strategy::Kind::X10 => (theme::ACCENT_TINT, theme::ACCENT_BORDER, theme::ACCENT),
        strategy::Kind::X1 => (theme::CHIP_NEUTRAL, theme::BORDER, theme::TEXT),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn symbols() -> Symbols {
        Symbols { star: "*" }
    }

    /// Relative luminance of an opaque colour, 0..=1 (for contrast asserts).
    fn luma(c: egui::Color32) -> f32 {
        let [r, g, b, _] = c.to_array();
        (0.2126 * r as f32 + 0.7152 * g as f32 + 0.0722 * b as f32) / 255.0
    }

    /// Regression: x1 chips used to be painted solid `Color32::RED`, which made
    /// the crimson chance-% label unreadable. They must be a neutral dark
    /// surface with light action text instead.
    #[test]
    fn x1_chip_is_neutral_dark_not_red() {
        let (fill, stroke, action) = chip_colors(strategy::Kind::X1);
        assert_ne!(fill, egui::Color32::RED, "x1 chip must not be solid red");
        assert_eq!(fill, theme::CHIP_NEUTRAL, "x1 chip must use the neutral surface");
        assert_eq!(stroke, theme::BORDER);
        // Dark neutral fill + light action text stays readable.
        assert!(luma(fill) < 0.25, "x1 fill must be dark, luma={}", luma(fill));
        assert!(luma(action) > 0.7, "x1 action text must be light");
    }

    /// x10 chips keep the crimson tint + border (unchanged behaviour).
    #[test]
    fn x10_chip_is_crimson_tint() {
        let (fill, stroke, action) = chip_colors(strategy::Kind::X10);
        assert_eq!(fill, theme::ACCENT_TINT);
        assert_eq!(stroke, theme::ACCENT_BORDER);
        assert_eq!(action, theme::ACCENT);
    }

    /// Minimal real HSR response (tests/fixtures/hsr.json shape) parsed by the
    /// real parser, so tests assert on genuine parsed data.
    fn hsr_stats() -> BannerStats {
        let raw = std::fs::read_to_string("tests/fixtures/hsr.json")
            .expect("tests/fixtures/hsr.json must exist for app tests");
        source::parse(Game::Hsr, "2142", &raw).expect("hsr sample must parse")
    }

    fn genshin_stats() -> BannerStats {
        let raw = std::fs::read_to_string("tests/fixtures/genshin_300110.json")
            .expect("tests/fixtures/genshin_300110.json must exist for app tests");
        source::parse(Game::Genshin, "300110", &raw).expect("genshin sample must parse")
    }

    /// Long error text must collapse to one line until "Details" is clicked
    /// (bug: it used to run past the right edge of the window), and the
    /// collapsed/expanded states must both render without panicking.
    #[test]
    fn long_error_toast_truncates_and_expands() {
        let short = "network is offline";
        assert_eq!(toast_display(short, false), short);
        let long = "x".repeat(TOAST_INLINE_CHARS + 40);
        let collapsed = toast_display(&long, false);
        assert_eq!(collapsed.chars().count(), TOAST_INLINE_CHARS + 1); // head + ellipsis
        assert!(collapsed.ends_with('…'));
        assert_eq!(toast_display(&long, true), long);
        // Exactly at the limit stays inline (no ellipsis, no Details button).
        let exact = "y".repeat(TOAST_INLINE_CHARS);
        assert_eq!(toast_display(&exact, false), exact);

        // Headless render of both states: no panic, view stays coherent.
        let ctx = egui::Context::default();
        let mut app = WarpTool::new(symbols());
        app.error = Some(long.clone());
        let frame = |app: &mut WarpTool| {
            let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
                app.logic(&ctx);
                app.ui(ui);
            });
        };
        frame(&mut app); // collapsed
        app.toast_expanded = true;
        frame(&mut app); // expanded
        app.toast_expanded = false;
        frame(&mut app);
        assert!(app.error.as_deref() == Some(long.as_str()));
    }

    /// Cache protection (WuWa): a histogram-less (or failed) fresh response
    /// must never displace a cached entry that still has the histogram; in
    /// every other combination the fresh response wins and overwrites.
    #[test]
    fn cache_protection_histogramless_fresh_never_replaces_cached_histogram() {
        // Fresh has the histogram: always shown, cache overwritten.
        assert!(!wuwa_show_cached(true, true));
        assert!(!wuwa_show_cached(true, false));
        // Fresh lost it, cache still has one: show cached, keep the cache.
        assert!(wuwa_show_cached(false, true));
        // Both histogram-less (or no cache at all): fresh partial wins.
        assert!(!wuwa_show_cached(false, false));
    }

    fn ok_msg(seq: u64, game: Game, id: &str, stats: BannerStats) -> FetchMsg {
        FetchMsg::Ok {
            seq,
            game,
            id: id.to_string(),
            stats: Box::new(stats),
            cache_age: None,
        }
    }

    /// Tasks 1+2: drive the whole reported crash sequence through REAL
    /// render passes (headless egui): banner click -> loading frame -> data
    /// frame -> Fetch again -> failed re-fetch -> image texture -> error
    /// toast. No step may panic and the view must stay coherent.
    #[test]
    fn crash_sequence_renders_every_state() {
        let ctx = egui::Context::default();
        let mut app = WarpTool::new(symbols());
        // Keep banner-card image workers off the network in tests: every
        // current banner starts as "failed" so cards render placeholders.
        for b in banners::current_banners(Game::Hsr) {
            app.img_failed.insert(banners::cache_key(&b.banner_id));
        }
        let frame = |app: &mut WarpTool| {
            let _ = ctx.run_ui(egui::RawInput::default(), |ui| {
                app.logic(&ctx);
                app.ui(ui);
            });
        };
        // 1. Empty view.
        frame(&mut app);
        // 2. "Click a current banner": request in flight, spinner on screen.
        app.banner_id = "2148".to_string();
        app.fetch_seq += 1;
        app.loading = true;
        let (tx, rx) = mpsc::channel();
        app.fetch_rx = Some(rx);
        frame(&mut app);
        // 3. Data lands and the worker disconnects (the NORMAL end).
        tx.send(ok_msg(app.fetch_seq, Game::Hsr, "2148", hsr_stats())).expect("send");
        drop(tx);
        app.logic(&ctx);
        frame(&mut app);
        assert!(app.loaded.is_some(), "reply must paint the view");
        assert!(app.error.is_none(), "disconnect after reply is not an error");
        // 4. "Click Fetch again": new request supersedes; its worker dies
        //    before replying, which must not erase the loaded data.
        app.fetch_seq += 1;
        let (tx2, rx2) = mpsc::channel();
        drop(tx2); // worker died before replying
        app.loading = true;
        app.fetch_rx = Some(rx2);
        frame(&mut app);
        app.logic(&ctx);
        frame(&mut app);
        assert!(app.loaded.is_some(), "failed re-fetch must keep loaded data");
        assert!(app.error.is_some(), "a dead worker surfaces an honest error");
        // 5. An image reply uploads a texture and renders.
        let color = egui::ColorImage::from_rgba_unmultiplied([8, 8], &[0xFFu8; 8 * 8 * 4]);
        app.image_tx
            .send(ImageMsg::Ok { key: "tex_test".to_string(), color })
            .expect("send");
        app.drain_images(&ctx);
        frame(&mut app);
        assert!(app.img_textures.contains_key("tex_test"));
        // 6. Error toast renders without touching the loaded view.
        app.error = Some("network is offline".to_string());
        frame(&mut app);
        assert!(app.loaded.is_some());
    }

    /// Task 2 regression: the worker drops its sender as it finishes, so a
    /// `Disconnected` right after the reply is the NORMAL end of a fetch.
    /// It must never surface as an error even though the data loaded.
    #[test]
    fn disconnect_after_reply_is_not_an_error() {
        let mut app = WarpTool::new(symbols());
        app.fetch_seq = 1;
        app.loading = true;
        let (tx, rx) = mpsc::channel();
        tx.send(ok_msg(1, Game::Hsr, "2142", hsr_stats())).expect("send");
        drop(tx); // worker finished: sender gone, reply already queued
        app.fetch_rx = Some(rx);
        app.drain_fetch();
        assert!(app.loaded.is_some(), "the reply must still load");
        assert!(app.error.is_none(), "normal disconnect must not error");
        assert!(!app.loading, "spinner must stop");
        assert!(app.fetch_rx.is_none(), "receiver retired after finish");
    }

    /// Task 1 regression: a reply whose `seq` is not the latest is dropped
    /// silently — no view change, no error, no store write.
    #[test]
    fn stale_reply_never_touches_view() {
        let mut app = WarpTool::new(symbols());
        app.fetch_seq = 7;
        app.loading = true;
        let (tx, rx) = mpsc::channel();
        tx.send(ok_msg(3, Game::Hsr, "2142", hsr_stats())).expect("send");
        drop(tx);
        app.fetch_rx = Some(rx);
        app.drain_fetch();
        assert!(app.loaded.is_none(), "stale reply must not paint the view");
        assert!(app.store.is_empty(), "stale reply must not write the store");
        assert!(app.error.is_none(), "stale replies are dropped silently");
        assert!(!app.loading);
    }

    /// Regression (missing chart): a `right_to_left` scope placed directly in
    /// the top-down "Your pity" card swallows the whole remaining scroll
    /// height, pushing the strategy card and the chart below the viewport.
    /// With data loaded and pity unset, the chart rect must stay inside a
    /// 900px-tall window.
    #[test]
    fn own_pity_card_never_swallows_scroll_height() {
        let ctx = egui::Context::default();
        let mut app = WarpTool::new(symbols());
        for b in banners::current_banners(Game::Hsr) {
            app.img_failed.insert(banners::cache_key(&b.banner_id));
        }
        // 1600x900 window: `screen_rect` is what egui falls back on for the
        // root viewport when no backend reports one (headless).
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1600.0, 900.0),
            )),
            ..Default::default()
        };
        // Same wrapper the real app uses (src/app.rs): the page lives in a
        // vertical ScrollArea inside a viewport-sized CentralPanel.
        let content_h = std::cell::Cell::new(0.0f32);
        let frame = |app: &mut WarpTool| {
            let _ = ctx.run_ui(input.clone(), |ui| {
                app.logic(&ctx);
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        app.ui(ui);
                        content_h.set(ui.min_rect().height());
                    });
            });
        };
        app.banner_id = "2148".to_string();
        app.fetch_seq += 1;
        let (tx, rx) = mpsc::channel();
        app.fetch_rx = Some(rx);
        app.loading = true;
        frame(&mut app);
        tx.send(ok_msg(app.fetch_seq, Game::Hsr, "2148", hsr_stats())).expect("send");
        drop(tx);
        app.logic(&ctx);
        frame(&mut app);
        assert!(app.loaded.is_some(), "data must land before the check");
        assert!(app.own_pity.is_none(), "covers the unset-pity state");
        let layout = app.chart_cache.layout().expect("chart layout must exist");
        // The stretched pity card filled the whole remaining viewport height,
        // pushing the chart's top below the first screen ("the chart
        // disappeared"). The chart top must start on the first screen and
        // stay inside the scroll content.
        assert!(
            layout.rect.min.y <= 900.0,
            "chart top pushed below the first screen by an over-tall pity card: {:?}",
            layout.rect
        );
        assert!(
            layout.rect.max.y <= content_h.get() + 1.0,
            "chart outside the scroll content: {:?} vs {:?}",
            layout.rect,
            content_h.get()
        );
    }

    /// The reported bug: a Genshin reply arriving after switching to HSR
    /// must not paint Genshin data under the HSR selection.
    #[test]
    fn stale_reply_after_game_switch_is_ignored() {
        let mut app = WarpTool::new(symbols());
        app.selected_game = Game::Genshin;
        app.banner_id = "300110".to_string();
        // A Genshin fetch is in flight as request #1.
        app.fetch_seq = 1;
        app.loading = true;
        let (_tx, rx) = mpsc::channel();
        app.fetch_rx = Some(rx);

        // User switches to HSR: view clears, in-flight request invalidated.
        app.set_game(Game::Hsr);
        assert!(app.loaded.is_none(), "view must clear on switch");
        assert!(!app.loading, "spinner must stop on switch");

        // The slow Genshin reply finally arrives.
        app.apply_msg(ok_msg(1, Game::Genshin, "300110", genshin_stats()));
        assert!(app.loaded.is_none(), "stale reply must not paint the view");
        assert!(
            app.store.is_empty(),
            "stale reply must not enter the per-key store"
        );

        // A fresh HSR request (#2) applies normally.
        app.fetch_seq = 2;
        app.apply_msg(ok_msg(2, Game::Hsr, "2142", hsr_stats()));
        let loaded = app.loaded.expect("fresh reply must load");
        assert_eq!(loaded.game, Game::Hsr);
        assert_eq!(loaded.id, "2142");
    }

    /// State is kept per (game, id): switching games restores the right
    /// entry (or clears), and never mixes data across keys.
    #[test]
    fn per_key_state_never_mixes_games() {
        let mut app = WarpTool::new(symbols());

        // Load Genshin #300110 as the current request.
        app.selected_game = Game::Genshin;
        app.banner_id = "300110".to_string();
        app.fetch_seq = 1;
        app.apply_msg(ok_msg(1, Game::Genshin, "300110", genshin_stats()));
        assert_eq!(app.loaded.as_ref().unwrap().game, Game::Genshin);

        // Switch to HSR with the same typed id: no HSR entry exists yet.
        app.set_game(Game::Hsr);
        assert!(app.loaded.is_none(), "no HSR state for this id yet");

        // Load HSR #2142.
        app.banner_id = "2142".to_string();
        app.fetch_seq = 2;
        app.apply_msg(ok_msg(2, Game::Hsr, "2142", hsr_stats()));
        assert_eq!(app.loaded.as_ref().unwrap().game, Game::Hsr);

        // Back to Genshin #300110: restored from the store, still Genshin.
        app.banner_id = "300110".to_string();
        app.set_game(Game::Genshin);
        let loaded = app.loaded.expect("per-key state must be restored");
        assert_eq!(loaded.game, Game::Genshin);
        assert_eq!(loaded.id, "300110");

        // And the HSR entry survived independently.
        assert_eq!(
            app.store
                .get(&(Game::Hsr, "2142".to_string()))
                .map(|l| l.game),
            Some(Game::Hsr)
        );
    }

    /// Clicking a cached entry syncs the selection and clears the view when
    /// the cache miss happens (no stale data left on screen).
    #[test]
    fn load_cached_syncs_selection_and_clears_view() {
        let mut app = WarpTool::new(symbols());
        app.selected_game = Game::Genshin;
        app.banner_id = "300110".to_string();
        app.fetch_seq = 1;
        app.apply_msg(ok_msg(1, Game::Genshin, "300110", genshin_stats()));

        // A cached entry that does not exist on disk: view clears, selection
        // moves to the clicked key, error explains why.
        app.load_cached(Game::Hsr, "999999");
        assert_eq!(app.selected_game, Game::Hsr);
        assert_eq!(app.banner_id, "999999");
        assert!(app.loaded.is_none(), "failed load must clear the view");
        assert!(app.error.is_some());
    }

    /// Regression: the silent startup check must NOT start in `on_ready`
    /// (it would probe the default game); it arms and `logic()` starts it
    /// against the selected game. The full ordering is proven by the
    /// `--wait-check --screenshot wuwa` run (found-toast on the right game).
    #[test]
    fn on_ready_arms_startup_check_without_starting_it() {
        let mut app = WarpTool::new(symbols());
        app.on_ready(&egui::Context::default());
        assert!(app.startup_armed, "on_ready must arm, not probe");
        assert!(!app.check.running, "no network check may start yet");
    }

    /// Bug A: the watchdog ends a check whose worker never replies: the
    /// spinner stops, the channel is dropped, and an honest toast with a
    /// Retry button replaces the endless "Checking..." state.
    #[test]
    fn watchdog_ends_a_check_that_never_replies() {
        let mut app = WarpTool::new(symbols());
        let (tx, rx) = mpsc::channel();
        app.check.running = true;
        app.check.rx = Some(rx);
        app.check.started =
            Some(std::time::Instant::now() - std::time::Duration::from_secs(300));
        let _keep_alive = tx; // the worker is silent but its sender lives
        app.drain_check(&egui::Context::default());
        assert!(!app.check.running, "the watchdog must end the check");
        assert!(app.check.rx.is_none(), "the channel must be dropped");
        let (msg, is_err) = app.check_toast.clone().expect("failure toast");
        assert!(is_err);
        assert!(msg.contains("stopped responding"));
        assert!(app.check_retry, "the toast must offer Retry");
    }

    /// Bug A: a second trigger while a check runs starts nothing - one check
    /// per game at a time, no channel replacement, no spinner restart.
    #[test]
    fn a_second_check_trigger_while_running_is_a_noop() {
        let mut app = WarpTool::new(symbols());
        let (_tx, rx) = mpsc::channel();
        app.check.running = true;
        app.check.rx = Some(rx);
        let before: *const mpsc::Receiver<CheckMsg> =
            app.check.rx.as_ref().expect("channel installed");
        app.start_check(&egui::Context::default(), Game::WuWa, false);
        let after: *const mpsc::Receiver<CheckMsg> =
            app.check.rx.as_ref().expect("channel unchanged");
        assert!(std::ptr::eq(before, after), "no new channel may replace it");
        assert!(app.check.running, "the running check is untouched");
    }

    /// Bug A: a failed check shows a short message with the real reason and
    /// offers Retry (rule: failures never disappear silently).
    #[test]
    fn a_blocked_check_offers_retry() {
        let mut app = WarpTool::new(symbols());
        app.apply_check(CheckMsg::Blocked {
            game: Game::WuWa,
            err: "HTTP 403 from wuwatracker.com".to_string(),
            stamp: 0,
        });
        assert!(app.check_retry, "a failed check offers Retry");
        let (msg, is_err) = app.check_toast.clone().expect("failure toast");
        assert!(is_err);
        assert!(msg.contains("403"), "the toast carries the real reason");
    }

    /// The screenshot request selects its game and, like an interactive
    /// fetch, adds the dynamic "Viewing" card for unknown IDs.
    #[test]
    fn screenshot_request_selects_game_and_adds_viewing_card() {
        cache::use_test_dir("screenshot_viewing");
        let mut app = WarpTool::new(symbols());
        // Keep the custom-ID image resolver off the network in tests.
        app.no_manifest = true;
        assert!(app.on_screenshot_request(Game::WuWa, "100099"));
        assert_eq!(app.selected_game, Game::WuWa);
        let rows = app.row_entries(Game::WuWa);
        assert!(
            rows.iter()
                .any(|(e, tag)| e.id == "100099" && *tag == Some("Viewing")),
        );
    }

    /// A "Viewing" card whose ID later lands in the saved list (check
    /// merge) is replaced by the row card — never shown twice.
    #[test]
    fn viewing_card_yields_to_saved_list_entry() {
        cache::use_test_dir("viewing_card");
        let mut app = WarpTool::new(symbols());
        // Keep the custom-ID image resolver off the network in tests.
        app.no_manifest = true;
        app.ensure_banner_list(Game::WuWa);
        app.note_custom(Game::WuWa, "100099");
        let rows = app.row_entries(Game::WuWa);
        assert!(rows.iter().any(|(e, _)| e.id == "100099"));
        app.banner_lists
            .get_mut(&Game::WuWa)
            .expect("list seeded")
            .entries
            .push(Entry {
                id: "100099".to_string(),
                name: "#100099".to_string(),
                kind: banners::BannerKind::Character,
                image_url: String::new(),
                is_new: true,
                re_resolved: false,
            });
        let rows = app.row_entries(Game::WuWa);
        assert!(
            !rows.iter().any(|(_, tag)| *tag == Some("Viewing")),
            "the merged New card replaces the Viewing card",
        );
        assert!(rows.iter().any(|(e, tag)| e.id == "100099" && *tag == Some("New")));
    }

    /// Task 5 regression: a custom ID's background image lookup finishes and
    /// the reply updates the Viewing card, merges the worker's resolved
    /// records and starts the texture fetch for the new URL.
    #[test]
    fn resolved_image_reply_updates_custom_card() {
        cache::use_test_dir("custom_resolve");
        let mut app = WarpTool::new(symbols());
        // Keep the resolver itself off the network in tests.
        app.no_manifest = true;
        // Empty cache: the Viewing card gets the tidy type label, no image.
        app.note_custom(Game::WuWa, "999049");
        let entries = app.custom.get(&Game::WuWa).cloned().unwrap_or_default();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "Character Banner");
        assert!(entries[0].image_url.is_empty());
        // The background resolver delivers a URL; the card updates and the
        // texture fetch starts (pending key appears).
        app.image_tx
            .send(ImageMsg::Resolved {
                game: Game::WuWa,
                id: "999049".to_string(),
                url: "https://example.test/banner.webp".to_string(),
                store: ResolvedStore::default(),
            })
            .expect("send");
        let ctx = egui::Context::default();
        app.drain_images(&ctx);
        let entries = app.custom.get(&Game::WuWa).cloned().unwrap_or_default();
        assert_eq!(entries[0].image_url, "https://example.test/banner.webp");
        assert!(
            app.img_pending.contains(&banners::cache_key("999049")),
            "the updated card must start a texture fetch",
        );
    }

    fn test_entry(id: &str, kind: banners::BannerKind) -> Entry {
        Entry {
            id: id.to_string(),
            name: format!("#{id}"),
            kind,
            image_url: String::new(),
            is_new: false,
            re_resolved: false,
        }
    }

    /// The row shows the FULL saved set (no latest-per-series rule), each
    /// paired weapon directly after its character banner.
    #[test]
    fn row_entries_show_full_set_with_paired_weapons() {
        cache::use_test_dir("row_full_set");
        let mut app = WarpTool::new(symbols());
        app.ensure_banner_list(Game::Hsr);
        let use_character = banners::BannerKind::Character;
        let use_light_cone = banners::BannerKind::LightCone;
        app.banner_lists.get_mut(&Game::Hsr).expect("seeded").entries = vec![
            test_entry("2148", use_character),
            test_entry("3148", use_light_cone),
            test_entry("2149", use_character),
            test_entry("3147", use_light_cone),
        ];
        let rows = app.row_entries(Game::Hsr);
        let ids: Vec<&str> = rows
            .iter()
            .map(|(e, _)| e.id.as_str())
            .collect();
        // 2149's weapon (3149) is not in the list: the character stays.
        assert_eq!(ids, ["2148", "3148", "2149", "3147"]);
    }

    /// The kind filter hides the other half and is remembered per game.
    #[test]
    fn row_filter_per_game() {
        cache::use_test_dir("row_filter");
        let mut app = WarpTool::new(symbols());
        app.ensure_banner_list(Game::Hsr);
        app.ensure_banner_list(Game::WuWa);
        app.banner_lists.get_mut(&Game::Hsr).expect("seeded").entries = vec![
            test_entry("2148", banners::BannerKind::Character),
            test_entry("3148", banners::BannerKind::LightCone),
        ];
        app.banner_filter.insert(Game::Hsr, BannerFilter::Weapons);
        app.banner_filter.insert(Game::WuWa, BannerFilter::Characters);
        let rows = app.row_entries(Game::Hsr);
        let hsr: Vec<&str> = rows
            .iter()
            .map(|(e, _)| e.id.as_str())
            .collect();
        assert_eq!(hsr, ["3148"]);
        // WuWa keeps its own filter: the weapon seed (200045) is hidden,
        // characters and collabs stay.
        let wuwa = app.row_entries(Game::WuWa);
        assert!(
            wuwa.iter().all(|(e, _)| e.kind != banners::BannerKind::Weapon),
            "WuWa filter must not leak from HSR"
        );
        assert!(wuwa.iter().any(|(e, _)| e.id == "100045"));
    }

    /// Collab tab: visible only for games whose current set holds a collab
    /// banner, keeps only collab-marked IDs (explicit config table, never
    /// name guessing), collabs still show under the other tabs, and a game
    /// without collabs falls back to All.
    #[test]
    fn collab_filter_tab_and_rows() {
        cache::use_test_dir("collab_filter");
        let mut app = WarpTool::new(symbols());
        app.ensure_banner_list(Game::Hsr);
        app.ensure_banner_list(Game::Genshin);
        assert!(
            app.list_has_collab(Game::Hsr),
            "the HSR seed carries the Fate collabs"
        );
        assert!(
            !app.list_has_collab(Game::Genshin),
            "Genshin has no collab banners"
        );
        app.banner_lists.get_mut(&Game::Hsr).expect("seeded").entries = vec![
            test_entry("2148", banners::BannerKind::Character),
            test_entry("5001", banners::BannerKind::Character),
            test_entry("6001", banners::BannerKind::LightCone),
        ];
        app.banner_filter.insert(Game::Hsr, BannerFilter::Collab);
        let rows = app.row_entries(Game::Hsr);
        let ids: Vec<&str> = rows.iter().map(|(e, _)| e.id.as_str()).collect();
        assert_eq!(ids, ["5001", "6001"], "Collab tab keeps only collabs");
        // Collabs still appear under the other tabs.
        app.banner_filter.insert(Game::Hsr, BannerFilter::Characters);
        let rows = app.row_entries(Game::Hsr);
        let ids: Vec<&str> = rows.iter().map(|(e, _)| e.id.as_str()).collect();
        assert_eq!(ids, ["2148", "5001"]);
        // Genshin (no collabs): Collab falls back to All; HSR keeps Collab.
        app.banner_filter.insert(Game::Hsr, BannerFilter::Collab);
        app.banner_filter.insert(Game::Genshin, BannerFilter::Collab);
        assert_eq!(app.effective_filter(Game::Genshin), BannerFilter::All);
        assert_eq!(app.effective_filter(Game::Hsr), BannerFilter::Collab);
    }

    /// Regression (bug #1): a saved list that only knows 100045/200045 must
    /// pick up the cached-but-unsaved 100046/200046 — newest first — so the
    /// row shows the current phase even though the probe would say "latest".
    #[test]
    fn merged_list_picks_up_cached_newer_banners_first() {
        cache::use_test_dir("merged_cache_banners");
        // Cache the two newer WuWa banners the saved list never learned of.
        let root = cache::banners_file(Game::WuWa)
            .expect("banners file")
            .parent()
            .expect("banners dir")
            .parent()
            .expect("cache root")
            .to_path_buf();
        std::fs::write(root.join("wuwa_100046.txt"), "raw").expect("cache 100046");
        std::fs::write(root.join("wuwa_200046.txt"), "raw").expect("cache 200046");
        let mut app = WarpTool::new(symbols());
        app.ensure_banner_list(Game::WuWa);
        // The saved list only knows the previous phase.
        app.banner_lists
            .get_mut(&Game::WuWa)
            .expect("seeded")
            .entries = vec![
            test_entry("100045", banners::BannerKind::Character),
            test_entry("200045", banners::BannerKind::Weapon),
        ];
        let merged = app.merged_list(Game::WuWa);
        let ids: Vec<&str> = merged.entries.iter().map(|e| e.id.as_str()).collect();
        // Newest first: the two cached banners lead, the saved ones follow.
        assert_eq!(ids, ["100046", "200046", "100045", "200045"]);
        // Merged entries carry tidy fallback names, never a bare "#id".
        assert_ne!(merged.entries[0].name, "#100046");
        assert_ne!(merged.entries[1].name, "#200046");
        // The merge is written back: the row shows them this session, and
        // the persisted list carries them into the next one.
        let stored = app.banner_lists.get(&Game::WuWa).expect("merged");
        assert!(stored.has("100046") && stored.has("200046"));
        let path = cache::banners_file(Game::WuWa).expect("banners file");
        let saved = discovery::SavedList::load(&path).expect("saved list");
        assert!(saved.has("100046") && saved.has("200046"));
    }

    fn found_msg(game: Game, entries: Vec<discovery::Entry>) -> CheckMsg {
        CheckMsg::Found {
            game,
            found: entries,
            store: ResolvedStore::default(),
            stamp: 0,
        }
    }

    fn disc_entry(id: &str, name: &str) -> discovery::Entry {
        discovery::Entry {
            id: id.to_string(),
            name: name.to_string(),
            kind: banners::BannerKind::Character,
            image_url: String::new(),
            is_new: false,
            re_resolved: false,
        }
    }

    /// A re-resolved entry updates the saved URL in place: no "New" tag, no
    /// toast, and the failed-image flag clears so the new URL is fetched.
    #[test]
    fn apply_check_reresolved_updates_saved_url_without_new_toast() {
        cache::use_test_dir("reresolve_apply");
        let mut app = WarpTool::new(symbols());
        app.ensure_banner_list(Game::WuWa);
        // A single-entry list: the re-resolve must not trip the supersede
        // prune, so the manual check keeps the usual "latest" note.
        app.banner_lists
            .get_mut(&Game::WuWa)
            .expect("list seeded")
            .entries
            .retain(|e| e.id == "100046");
        app.banner_lists
            .get_mut(&Game::WuWa)
            .expect("list seeded")
            .entries
            .push(discovery::Entry {
                id: "100046".to_string(),
                name: "Yangyang: Xuanling".to_string(),
                kind: banners::BannerKind::Character,
                image_url: "https://wuwatracker.com/api/character-portraits/file/old.webp"
                    .to_string(),
                is_new: false,
                re_resolved: false,
            });
        app.img_failed.insert(banners::cache_key("100046"));
        let mut updated = disc_entry("100046", "Yangyang: Xuanling");
        updated.image_url =
            "https://wuwatracker.com/api/character-portraits/file/new.webp".to_string();
        updated.re_resolved = true;
        app.apply_check(found_msg(Game::WuWa, vec![updated]));
        let list = app.banner_lists.get(&Game::WuWa).expect("list");
        let saved = list.entries.iter().find(|e| e.id == "100046").expect("entry");
        assert_eq!(
            saved.image_url,
            "https://wuwatracker.com/api/character-portraits/file/new.webp"
        );
        assert!(!saved.is_new, "a re-resolve is not a new banner");
        assert!(
            !app.img_failed.contains(&banners::cache_key("100046")),
            "the new URL must be fetchable"
        );
        // A re-resolve is not a new banner: the manual check still reports
        // the usual "latest" note.
        assert!(
            app.check_toast
                .as_ref()
                .is_some_and(|(msg, _)| msg.contains("latest")),
            "manual check keeps the latest-banner toast"
        );
    }

    /// Task 4: a completed check schedules the next 15-20 min window.
    #[test]
    fn completed_check_schedules_auto_window() {
        cache::use_test_dir("auto_window");
        let mut app = WarpTool::new(symbols());
        assert_eq!(app.auto_check_at, u64::MAX);
        app.apply_check(found_msg(Game::WuWa, vec![]));
        let now = now_unix();
        assert!(app.auto_check_at >= now + 900 && app.auto_check_at <= now + 1200);
    }

    /// Task rule 3: checks apply automatically. New banners join the row and
    /// a short "Banners updated" note shows; in a latest-only series the
    /// superseded IDs leave the row (history keeps them); an empty check
    /// keeps the old banners and a silent one toasts nothing.
    #[test]
    fn checks_apply_automatically_and_superseded_leave_row() {
        cache::use_test_dir("auto_apply_rules");
        let mut app = WarpTool::new(symbols());
        app.ensure_banner_list(Game::WuWa);
        // The seed contains 100045/200045; a check that finds 100046 merges
        // it and supersedes the old character banner.
        app.apply_check(found_msg(Game::WuWa, vec![disc_entry("100046", "Nova")]));
        let list = app.banner_lists.get(&Game::WuWa).expect("list");
        assert!(
            list.entries.iter().any(|e| e.id == "100046"),
            "new banner joins the row"
        );
        assert!(
            !list.entries.iter().any(|e| e.id == "100045"),
            "superseded banner leaves the row for history"
        );
        assert_eq!(
            app.check_toast.as_ref().map(|(m, _)| m.as_str()),
            Some("Banners updated")
        );
        // An empty check keeps everything; silent, it toasts nothing.
        app.check_toast = None;
        app.check.auto = true;
        app.apply_check(found_msg(Game::WuWa, vec![]));
        assert!(app.check_toast.is_none(), "silent empty check stays silent");
        assert!(
            app.banner_lists
                .get(&Game::WuWa)
                .expect("list")
                .entries
                .iter()
                .any(|e| e.id == "100046"),
            "empty check keeps the old banners"
        );
        // A manual empty check toasts the usual latest note.
        app.check.auto = false;
        app.apply_check(found_msg(Game::WuWa, vec![]));
        assert_eq!(
            app.check_toast.as_ref().map(|(m, _)| m.as_str()),
            Some("You have the latest banners")
        );
    }

    /// The page header resolves the banner's real name from the saved list
    /// (never the bare "#id" placeholder), so it reads "<name> · #id".
    #[test]
    fn header_name_for_prefers_saved_list_real_name() {
        cache::use_test_dir("name_for_header");
        let mut app = WarpTool::new(symbols());
        app.ensure_banner_list(Game::Hsr);
        {
            let list = app.banner_lists.get_mut(&Game::Hsr).expect("list");
            list.entries.clear();
            list.entries.push(disc_entry("2148", "Jing Yuan"));
        }
        assert_eq!(
            app.name_for(Game::Hsr, "2148").as_deref(),
            Some("Jing Yuan")
        );
        // An ID that is not in the saved list has no name.
        assert_eq!(app.name_for(Game::Hsr, "9999"), None);
        // A bare "#id" placeholder is not a name and must not be used.
        app.custom
            .entry(Game::Hsr)
            .or_default()
            .push(disc_entry("100046", "#100046"));
        assert_eq!(app.name_for(Game::Hsr, "100046"), None);
    }

    /// A resolved name is persisted to banners/names.json and read back by a
    /// fresh session, so a viewed banner shows its name immediately next time
    /// without a new request.
    #[test]
    fn note_custom_persists_name_for_next_session() {
        cache::use_test_dir("name_persist");
        let mut app = WarpTool::new(symbols());
        let raw = r#"<html><head><meta property="og:title" content="Nova &amp; Surge | WuWa Tracker"></head></html>"#;
        cache::save(Game::WuWa, "999046", raw).expect("save cache");
        // Keep the custom-ID image resolver off the network in tests.
        app.no_manifest = true;
        app.note_custom(Game::WuWa, "999046");
        // Persisted in memory and on disk.
        assert_eq!(
            app.name_cache.get("wuwa:999046").map(String::as_str),
            Some("Nova & Surge")
        );
        assert_eq!(
            cache::load_names().get("wuwa:999046").map(String::as_str),
            Some("Nova & Surge")
        );
        // A fresh session (empty custom, same disk) resolves the name.
        let app2 = WarpTool::new(symbols());
        assert_eq!(
            app2.name_for(Game::WuWa, "999046").as_deref(),
            Some("Nova & Surge")
        );
    }

    /// Startup backfill lifts the name from a cached raw response for a
    /// banner that only carries an ID, without any network request.
    #[test]
    fn backfill_fills_name_from_cached_raw() {
        cache::use_test_dir("name_backfill");
        let raw = r#"<html><head><meta property="og:title" content="Astra Yao | WuWa Tracker"></head></html>"#;
        cache::save(Game::WuWa, "999047", raw).expect("save cache");
        // WarpTool::new runs backfill_names at startup.
        let app = WarpTool::new(symbols());
        assert_eq!(
            app.name_for(Game::WuWa, "999047").as_deref(),
            Some("Astra Yao")
        );
        assert_eq!(
            cache::load_names().get("wuwa:999047").map(String::as_str),
            Some("Astra Yao")
        );
    }
}
