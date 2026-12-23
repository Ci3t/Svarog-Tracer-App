//! Fixed 36 px footer bar: social links and the Twitch live-status poller.
//!
//! Icons: Simple Icons (CC0-1.0), embedded with `include_bytes!` and
//! rasterized once with `resvg` — no runtime downloads, no image files on
//! disk. The rasterized `ColorImage` is uploaded as a texture on first show
//! and kept for the session.
//!
//! Twitch status order (probed 2026-12-20, see NOTES.md):
//! 1. Twitch public web GQL (`gql.twitch.tv/gql`) with the public web client
//!    ID — never a client secret.
//! 2. `decapi.me/twitch/uptime/<channel>` public uptime endpoint.
//! 3. The channel page as a last resort (probe returned 200 with an empty
//!    body, so this tier only answers for non-empty bodies).
//!
//! A failed poll yields `Unknown` ("Status unavailable", grey), never red.

use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use egui::{ColorImage, Context, Pos2, RichText, Stroke, Ui};

use crate::theme;

pub const FOOTER_H: f32 = 36.0;

const ICON_PX: u32 = 16;
/// Gap between a link's icon and its label, and between the status dot and
/// its text.
const ICON_GAP: f32 = 6.0;
/// Equal gap between the four footer segments (rule 2: 32 px).
const GROUP_GAP: f32 = 32.0;
/// The live-status dot box.
const DOT_PX: f32 = 8.0;
/// Every footer label uses the same size (rule 2: same font size).
const LABEL_FONT: f32 = 12.0;

// Rasterized at build time (build.rs) so the runtime carries no SVG
// engine: the exe embeds 16 px PNGs instead of resvg + usvg.
const DISCORD_PNG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/footer_discord.png"));
const TWITCH_PNG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/footer_twitch.png"));
const YOUTUBE_PNG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/footer_youtube.png"));
const GLOBE_PNG: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/footer_globe.png"));

pub const DISCORD_URL: &str = "https://discord.com/invite/YqAeBjpbE4";
pub const TWITCH_URL: &str = "https://twitch.tv/iciet";
pub const YOUTUBE_URL: &str = "https://www.youtube.com/@iiciet";
pub const WEBSITE_URL: &str = "https://ci3t.github.io/Svarog-Tracer/";

const CHANNEL: &str = "iciet";
/// The web client ID Twitch's own site uses; public by design, not a secret.
const WEB_CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";
const GQL_URL: &str = "https://gql.twitch.tv/gql";
const DECAPI_URL: &str = "https://decapi.me/twitch/uptime/iciet";
const PAGE_URL: &str = "https://www.twitch.tv/iciet";
const POLL_SECS: u64 = 120;

/// Soft pulse for the LIVE dot: 0..1 over ~1.8 s, from a process-lifetime epoch.
fn pulse_phase() -> f32 {
    static EPOCH: std::sync::LazyLock<std::time::Instant> =
        std::sync::LazyLock::new(std::time::Instant::now);
    let t = EPOCH.elapsed().as_secs_f32();
    0.5 + 0.5 * (t / 0.9).to_radians().sin()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TwitchState {
    Live,
    Offline,
    /// A check failed: grey "Status unavailable", never red.
    Unknown,
}

/// Decode a build-time rendered footer icon PNG into an RGBA image. The
/// PNGs already carry the muted link color (build.rs recolors them); `None`
/// only for a broken asset, which the unit tests rule out.
fn decode_icon(png: &[u8]) -> Option<ColorImage> {
    let img = image::load_from_memory(png).ok()?;
    let rgba = img.to_rgba8();
    let (width, height) = rgba.dimensions();
    Some(ColorImage {
        size: [width as usize, height as usize],
        source_size: egui::vec2(24.0, 24.0),
        pixels: rgba
            .chunks_exact(4)
            .map(|c| {
                if c[3] == 0 {
                    egui::Color32::TRANSPARENT
                } else {
                    egui::Color32::from_rgba_unmultiplied(c[0], c[1], c[2], c[3])
                }
            })
            .collect(),
    })
}

/// Embedded icons, rasterized once; `None` when rasterization fails (footer
/// then shows text links only).
pub struct FooterIcons {
    images: [ColorImage; 4],
    textures: [Option<egui::TextureHandle>; 4],
}

impl FooterIcons {
    pub fn new() -> Option<Self> {
        let discord = decode_icon(DISCORD_PNG)?;
        let twitch = decode_icon(TWITCH_PNG)?;
        let youtube = decode_icon(YOUTUBE_PNG)?;
        let globe = decode_icon(GLOBE_PNG)?;
        Some(Self {
            images: [discord, twitch, youtube, globe],
            textures: std::array::from_fn(|_| None),
        })
    }

    /// Texture for icon `i`, uploaded once per context.
    pub fn texture(&mut self, ctx: &Context, i: usize) -> egui::TextureHandle {
        if let Some(tex) = &self.textures[i] {
            return tex.clone();
        }
        let tex = ctx.load_texture(
            format!("footer_icon_{i}"),
            self.images[i].clone(),
            egui::TextureOptions::LINEAR,
        );
        self.textures[i] = Some(tex.clone());
        tex
    }
}

fn poll_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(5)))
        .timeout_per_read(Some(Duration::from_secs(5)))
        .user_agent(format!("Svarog-Tracer/{CHANNEL} status poll"))
        .build();
    ureq::Agent::new_with_config(config)
}

/// Tier 1: public web GQL. `stream: null` = offline, an object = live.
pub fn parse_gql(json: &str) -> Option<TwitchState> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let stream = value.get("data")?.get("user")?.get("stream")?;
    Some(if stream.is_null() {
        TwitchState::Offline
    } else {
        TwitchState::Live
    })
}

/// Tier 2: decapi.me uptime text. Only recognised answers count: "offline"
/// or a live/uptime phrase or an `h:mm:ss` uptime figure. Error bodies
/// (rate limits, HTML, anything unrecognised) stay `None` — never guessed.
pub fn parse_decapi(text: &str) -> Option<TwitchState> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("offline") {
        return Some(TwitchState::Offline);
    }
    // Live evidence: a "live" phrase or an uptime clock like 1:23:45.
    let has_clock = {
        let bytes = lower.as_bytes();
        (1..bytes.len().saturating_sub(4)).any(|i| {
            bytes[i] == b':'
                && bytes[i + 3] == b':'
                && bytes[i - 1].is_ascii_digit()
                && bytes[i + 4].is_ascii_digit()
        })
    };
    if lower.contains("live") || has_clock {
        Some(TwitchState::Live)
    } else {
        None
    }
}

/// Tier 3: channel page. Only an explicit live marker answers `Live`; every
/// other body (empty, tiny, challenge page, unrecognised shell) stays `None`
/// so the footer shows "Status unavailable" instead of guessing Offline.
pub fn parse_page(html: &str) -> Option<TwitchState> {
    let trimmed = html.trim();
    if trimmed.len() < 1024 {
        return None;
    }
    if trimmed.contains("live-badge") || trimmed.contains("player-overlay") {
        Some(TwitchState::Live)
    } else {
        None
    }
}

fn gql_status() -> Option<TwitchState> {
    let body = serde_json::json!({ "query": format!("{{user(login:\"{CHANNEL}\"){{stream{{id}}}}}}") })
        .to_string();
    let response = poll_agent()
        .post(GQL_URL)
        .header("Client-Id", WEB_CLIENT_ID)
        .header("Content-Type", "application/json")
        .send(body)
        .ok()?;
    let text = response.into_body().read_to_string().ok()?;
    parse_gql(&text)
}

fn decapi_status() -> Option<TwitchState> {
    let response = poll_agent().get(DECAPI_URL).call().ok()?;
    let text = response.into_body().read_to_string().ok()?;
    parse_decapi(&text)
}

fn page_status() -> Option<TwitchState> {
    let response = poll_agent().get(PAGE_URL).call().ok()?;
    let text = response.into_body().read_to_string().ok()?;
    parse_page(&text)
}

/// One full status check, tiers in order. Any failure falls through; the
/// caller turns total failure into `Unknown`.
fn fetch_status() -> TwitchState {
    if let Some(state) = gql_status() {
        return state;
    }
    if let Some(state) = decapi_status() {
        return state;
    }
    page_status().unwrap_or(TwitchState::Unknown)
}

/// Background poller: one check on start, then every 2 minutes while the app
/// is open. A panicking poll becomes `Unknown`, never a dead thread.
///
/// Scheduling invariants (regression-tested): the startup poll is spawned
/// once and is not repeated when its reply lands; at most one poll is in
/// flight (a slow poll blocks the next spawn); the interval restarts from
/// the moment a reply arrives, so results never pile up.
pub struct TwitchPoller {
    rx: Option<mpsc::Receiver<TwitchState>>,
    last: TwitchState,
    next_poll: Instant,
    override_state: Option<TwitchState>,
    poll: Arc<dyn Fn() -> TwitchState + Send + Sync>,
    interval: Duration,
    /// Polls started, incremented synchronously in `spawn` (tests read it
    /// without racing the worker thread).
    spawns: usize,
}

impl TwitchPoller {
    /// `override_state` comes from the `--twitch live|offline` debug flag;
    /// with it set no requests are made.
    pub fn new(override_state: Option<TwitchState>) -> Self {
        Self::with_source(override_state, fetch_status, Duration::from_secs(POLL_SECS))
    }

    fn with_source<F>(
        override_state: Option<TwitchState>,
        poll: F,
        interval: Duration,
    ) -> Self
    where
        F: Fn() -> TwitchState + Send + Sync + 'static,
    {
        let mut me = Self {
            rx: None,
            last: TwitchState::Unknown,
            next_poll: Instant::now(),
            override_state,
            poll: Arc::new(poll),
            interval,
            spawns: 0,
        };
        if override_state.is_none() {
            me.spawn();
        }
        me
    }

    fn spawn(&mut self) {
        self.spawns += 1;
        let (tx, rx) = mpsc::channel();
        let poll = Arc::clone(&self.poll);
        crate::pool::spawn(move || {
            let state = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || poll()))
                .unwrap_or(TwitchState::Unknown);
            let _ = tx.send(state);
        });
        self.rx = Some(rx);
        // The cycle restarts at spawn time; a fast reply must not trigger an
        // immediate second poll (next_poll used to sit in the past).
        self.next_poll = Instant::now() + self.interval;
    }

    pub fn state(&self) -> TwitchState {
        self.override_state.unwrap_or(self.last)
    }

    /// Receive finished polls and schedule the next one. `drain` wraps this
    /// with the repaint requests so tests can drive it without a Context.
    fn tick(&mut self) {
        if self.override_state.is_some() {
            return;
        }
        if let Some(rx) = self.rx.as_ref() {
            match rx.try_recv() {
                Ok(state) => self.last = state,
                // A worker died without replying: stay Unknown and restart
                // the cycle instead of respawning every frame.
                Err(mpsc::TryRecvError::Disconnected) => self.last = TwitchState::Unknown,
                Err(mpsc::TryRecvError::Empty) => return,
            }
            self.rx = None;
            self.next_poll = Instant::now() + self.interval;
        }
        // Only spawn with no poll in flight: a slow poll must never overlap
        // a second request, and a reply landing before the interval is due
        // must not start one immediately.
        if self.rx.is_none() && Instant::now() >= self.next_poll {
            self.spawn();
        }
    }

    /// Drain finished polls and keep the LIVE pulse animating.
    pub fn drain(&mut self, ctx: &Context) {
        if self.override_state.is_some() {
            return;
        }
        self.tick();
        if self.rx.is_some() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        if self.last == TwitchState::Live {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
    }
}

/// Link with the embedded icon, muted text and an underline on hover; opens
/// in the default browser on click. The icon always sits left of the label.
fn footer_link(ui: &mut Ui, icon: Option<egui::TextureHandle>, url: &str, label: &str) {
    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
        if let Some(tex) = &icon {
            ui.image((tex.id(), tex.size_vec2()));
            ui.add_space(ICON_GAP);
        }
        let galley = ui.painter().layout(
            label.to_string(),
            egui::FontId::proportional(LABEL_FONT),
            theme::MUTED,
            f32::INFINITY,
        );
        let resp = ui.allocate_response(galley.size(), egui::Sense::click());
        ui.painter().galley(resp.rect.min, galley, theme::MUTED);
        let resp = if resp.hovered() {
            let y = resp.rect.max.y - 1.0;
            ui.painter().line_segment(
                [Pos2::new(resp.rect.min.x, y), Pos2::new(resp.rect.max.x, y)],
                Stroke::new(1.0, theme::TEXT),
            );
            resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        } else {
            resp
        };
        if resp.clicked() {
            ui.ctx().open_url(egui::OpenUrl::same_tab(url));
        }
    });
}

/// Width of a label at the footer font size, measured with the same galley
/// the drawing code uses so the centring pad matches the drawn group exactly.
fn label_width(ui: &Ui, text: &str) -> f32 {
    ui.painter()
        .layout(
            text.to_string(),
            egui::FontId::proportional(LABEL_FONT),
            theme::MUTED,
            f32::INFINITY,
        )
        .size()
        .x
}

/// Total width of the centred group: the three icon+label links, the status
/// dot segment, and the three equal `GROUP_GAP` gaps between segments. Must
/// stay in sync with `show`, which draws exactly these segments.
fn footer_group_width(ui: &Ui, status_text: &str) -> f32 {
    let icon_seg = ICON_PX as f32 + ICON_GAP;
    icon_seg + label_width(ui, "Genius Society Discord")
        + GROUP_GAP
        + icon_seg + label_width(ui, "twitch.tv/iciet")
        + GROUP_GAP
        + DOT_PX + ICON_GAP + label_width(ui, status_text)
        + GROUP_GAP
        + icon_seg + label_width(ui, "@iiciet")
        + GROUP_GAP
        + icon_seg + label_width(ui, "Svarog Website")
}

/// The fixed footer bar: never overlaps the page (it is a panel), 36 px.
/// The Discord / Twitch / YouTube group is centred as one row with equal
/// 32 px gaps and stays centred at any width (rule 2). The app version sits
/// at the right edge; clicking it forces an update check. Returns whether
/// the version label was clicked.
pub fn show(ui: &mut Ui, icons: &mut Option<FooterIcons>, poller: &mut TwitchPoller) -> bool {
    let mut version_clicked = false;
    ui.horizontal(|ui| {
        // Gaps are explicit `add_space` calls so the centring pad is exact.
        ui.spacing_mut().item_spacing.x = 0.0;
        // Upload the icon textures once, before touching `ui` mutably.
        let handles: [Option<egui::TextureHandle>; 4] = {
            let ctx = ui.ctx();
            match icons.as_mut() {
                Some(icons) => [
                    Some(icons.texture(ctx, 0)),
                    Some(icons.texture(ctx, 1)),
                    Some(icons.texture(ctx, 2)),
                    Some(icons.texture(ctx, 3)),
                ],
                None => std::array::from_fn(|_| None),
            }
        };

        // Status dot + text: green pulsing LIVE, red Offline, grey Unknown.
        let state = poller.state();
        let (color, status_text) = match state {
            TwitchState::Live => {
                let alpha = (140.0 + 115.0 * pulse_phase()) as u8;
                (
                    egui::Color32::from_rgba_unmultiplied(
                        theme::LIVE.r(),
                        theme::LIVE.g(),
                        theme::LIVE.b(),
                        alpha,
                    ),
                    "LIVE",
                )
            }
            TwitchState::Offline => (theme::ERROR_TEXT, "Offline"),
            TwitchState::Unknown => (theme::MUTED, "Status unavailable"),
        };

        // Centre the whole group: a left pad of half the spare width.
        let pad = ((ui.available_width() - footer_group_width(ui, status_text)) / 2.0).max(0.0);
        ui.add_space(pad);

        footer_link(ui, handles[0].clone(), DISCORD_URL, "Genius Society Discord");
        ui.add_space(GROUP_GAP);
        footer_link(ui, handles[1].clone(), TWITCH_URL, "twitch.tv/iciet");
        ui.add_space(GROUP_GAP);

        let (rect, _) = ui.allocate_exact_size(egui::vec2(DOT_PX, DOT_PX), egui::Sense::hover());
        ui.painter().circle_filled(rect.center(), DOT_PX / 2.0 - 0.5, color);
        ui.add_space(ICON_GAP);
        ui.label(RichText::new(status_text).size(LABEL_FONT).color(color));
        ui.add_space(GROUP_GAP);

        footer_link(ui, handles[2].clone(), YOUTUBE_URL, "@iiciet");
        ui.add_space(GROUP_GAP);
        footer_link(ui, handles[3].clone(), WEBSITE_URL, "Svarog Website");

        // Right edge: version, small and muted; click forces an update check.
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let version = format!("v{}", env!("CARGO_PKG_VERSION"));
            let label = ui.add(
                egui::Label::new(
                    RichText::new(version)
                        .size(11.0)
                        .color(theme::MUTED),
                )
                .sense(egui::Sense::click()),
            );
            let label = label.on_hover_cursor(egui::CursorIcon::PointingHand);
            if label.clicked() {
                version_clicked = true;
            }
        });
    });
    version_clicked
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_icons_decode() {
        for png in [DISCORD_PNG, TWITCH_PNG, YOUTUBE_PNG, GLOBE_PNG] {
            let img = decode_icon(png).expect("build-time icon PNG must decode");
            assert_eq!(img.size, [16, 16]);
            assert_eq!(img.pixels.len(), 16 * 16);
            assert!(
                img.pixels.iter().any(|c| c.a() > 0),
                "embedded SVG must render visible content"
            );
        }
    }

    #[test]
    fn gql_parses_live_offline_and_errors() {
        assert_eq!(
            parse_gql(r#"{"data":{"user":{"stream":{"id":"1"}}}}"#),
            Some(TwitchState::Live)
        );
        assert_eq!(
            parse_gql(r#"{"data":{"user":{"stream":null}}}"#),
            Some(TwitchState::Offline)
        );
        assert_eq!(parse_gql(r#"{"errors":[]}"#), None);
        assert_eq!(parse_gql("not json"), None);
    }

    #[test]
    fn decapi_parses_offline_live_and_rejects_errors() {
        assert_eq!(parse_decapi("iciet is offline"), Some(TwitchState::Offline));
        assert_eq!(
            parse_decapi("iciet has been live for 2 hours"),
            Some(TwitchState::Live)
        );
        // An uptime clock without the word "live" still counts as live.
        assert_eq!(parse_decapi("iciet 1:23:45"), Some(TwitchState::Live));
        assert_eq!(parse_decapi(""), None);
        assert_eq!(parse_decapi("   \n "), None);
        // Error or unrecognised bodies must never be guessed.
        assert_eq!(parse_decapi("rate limit exceeded"), None);
        assert_eq!(parse_decapi("429 Too Many Requests"), None);
        assert_eq!(parse_decapi("channel not found"), None);
        assert_eq!(parse_decapi("<html><body>oops</body></html>"), None);
    }

    #[test]
    fn page_parses_only_explicit_live_markers() {
        assert_eq!(parse_page(""), None);
        assert_eq!(parse_page("<html></html>"), None);
        let live = "x".repeat(1024) + r#" data-a-target="live-badge""#;
        assert_eq!(parse_page(&live), Some(TwitchState::Live));
        // A big unrecognised body (or a challenge page) stays Unknown:
        // guessing Offline here was the old bug.
        let quiet = "x".repeat(2048);
        assert_eq!(parse_page(&quiet), None);
        let challenge =
            "cf-challenge".repeat(200) + r#"<title>Just a moment...</title>"# + &"y".repeat(1024);
        assert_eq!(parse_page(&challenge), None);
    }

    #[test]
    fn override_state_skips_polling() {
        let poller = TwitchPoller::new(Some(TwitchState::Offline));
        assert_eq!(poller.state(), TwitchState::Offline);
        assert!(poller.rx.is_none());
    }

    #[test]
    fn startup_poll_runs_once_and_a_fast_reply_does_not_respawn() {
        let poll = || TwitchState::Offline;
        // Interval far in the future: the only possible spawn is the startup
        // one, and the old bug respawned right after the first reply.
        let mut poller = TwitchPoller::with_source(None, poll, Duration::from_secs(3600));
        let start = Instant::now();
        while poller.state() == TwitchState::Unknown && start.elapsed() < Duration::from_secs(2) {
            poller.tick();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(poller.state(), TwitchState::Offline);
        for _ in 0..10 {
            poller.tick();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(poller.spawns, 1);
    }

    #[test]
    fn slow_poll_blocks_overlap_and_cycle_restarts_on_reply() {
        use std::sync::Mutex;
        // The poll blocks until the test releases it, so the interval elapses
        // while a poll is still in flight.
        let (tx, rx) = mpsc::channel::<()>();
        let rx = Arc::new(Mutex::new(Some(rx)));
        let rx2 = Arc::clone(&rx);
        let poll = move || {
            if let Some(rx) = rx2.lock().unwrap().as_mut() {
                let _ = rx.recv();
            }
            TwitchState::Live
        };
        let mut poller = TwitchPoller::with_source(None, poll, Duration::from_millis(20));
        // Hammer ticks while the first poll is still in flight: the 20 ms
        // interval goes due many times over, but no second poll may start.
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(150) {
            poller.tick();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(poller.spawns, 1, "in-flight poll must block new spawns");
        assert_eq!(poller.state(), TwitchState::Unknown);
        // Let the first poll finish; the reply must not respawn immediately.
        tx.send(()).unwrap();
        let start = Instant::now();
        while poller.state() == TwitchState::Unknown && start.elapsed() < Duration::from_secs(2) {
            poller.tick();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(poller.state(), TwitchState::Live);
        for _ in 0..5 {
            poller.tick();
        }
        assert_eq!(poller.spawns, 1, "reply must not respawn immediately");
        // Once the interval is due, the next poll starts; `spawns` counts
        // synchronously in spawn(), so no worker-thread race.
        std::thread::sleep(Duration::from_millis(30));
        let start = Instant::now();
        while poller.spawns < 2 && start.elapsed() < Duration::from_secs(1) {
            poller.tick();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(poller.spawns, 2);
        // Release the second poll so its worker is not left blocked.
        let _ = tx.send(());
    }
}