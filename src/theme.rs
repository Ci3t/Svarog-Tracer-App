//! Single source of truth for the black/crimson theme: every color, spacing
//! value, radius and animation duration used by the shell and the tools.
//! Nothing else may hardcode a color or a gap.

use eframe::egui;

// ---------------------------------------------------------------- palette
/// Window background `#080808`.
pub const BG: egui::Color32 = egui::Color32::from_rgb(8, 8, 8);
/// Sidebar `#0C0C0D`.
pub const SIDEBAR: egui::Color32 = egui::Color32::from_rgb(12, 12, 13);
/// Card surface `#111113`.
pub const CARD: egui::Color32 = egui::Color32::from_rgb(17, 17, 19);
/// Card surface on hover.
pub const CARD_HOVER: egui::Color32 = egui::Color32::from_rgb(23, 23, 26);
/// Thin card / widget border `#26262A`.
pub const BORDER: egui::Color32 = egui::Color32::from_rgb(38, 38, 42);
/// Primary text `#F4F2F0`.
pub const TEXT: egui::Color32 = egui::Color32::from_rgb(244, 242, 240);
/// Secondary text `#A19C98` (readable on card and background).
pub const MUTED: egui::Color32 = egui::Color32::from_rgb(161, 156, 152);
/// Crimson accent `#E5173F`: buttons, selection, strategy.
pub const ACCENT: egui::Color32 = egui::Color32::from_rgb(229, 23, 63);
/// Crimson tint for selected rows and x10 chips: `#E5173F` at alpha 26.
/// Pre-multiplied for the const constructor (229·26/255≈23, 23·26/255≈2,
/// 63·26/255≈6).
pub const ACCENT_TINT: egui::Color32 = egui::Color32::from_rgba_premultiplied(23, 2, 6, 26);
/// Crimson border for x10 chips and selected rows: `#E5173F` at alpha 90
/// (229·90/255≈81, 23·90/255≈8, 63·90/255≈22).
pub const ACCENT_BORDER: egui::Color32 = egui::Color32::from_rgba_premultiplied(81, 8, 22, 90);
/// Neutral dark fill for x1 strategy chips. Never red: the crimson chance
/// label on an x1 chip is only readable against a dark neutral surface (the
/// old solid-red x1 chip made it unreadable).
pub const CHIP_NEUTRAL: egui::Color32 = egui::Color32::from_rgb(28, 28, 33);
/// Normal 5★ bars `#7A7A84`: neutral gray, clearly visible on `#080808`.
pub const BAR: egui::Color32 = egui::Color32::from_rgb(122, 122, 132);
/// Lucky peak bars `#FFC83D` with a soft glow behind them.
pub const BAR_PEAK: egui::Color32 = egui::Color32::from_rgb(255, 200, 61);
/// Chance line `#5EE6B5`.
pub const LINE: egui::Color32 = egui::Color32::from_rgb(94, 230, 181);

/// Footer Twitch "LIVE" dot/text green (soft pulse).
pub const LIVE: egui::Color32 = egui::Color32::from_rgb(74, 222, 128);
/// Chart fills the remaining window height but never drops below this.
pub const CHART_MIN_H: f32 = 240.0;
/// Faint chart grid (same hue as card borders, barely visible).
pub const GRID: egui::Color32 = egui::Color32::from_rgb(30, 30, 34);
/// Hover guide line in the chart.
pub const GUIDE: egui::Color32 = egui::Color32::from_rgb(70, 70, 76);
/// Error banner.
pub const ERROR_BG: egui::Color32 = egui::Color32::from_rgb(46, 12, 18);
pub const ERROR_BORDER: egui::Color32 = egui::Color32::from_rgb(120, 32, 44);
pub const ERROR_TEXT: egui::Color32 = egui::Color32::from_rgb(255, 138, 138);

// ---------------------------------------------------------------- radii
/// Card corner radius.
pub const R_CARD: u8 = 12;
/// Chip / button corner radius.
pub const R_CHIP: u8 = 8;

// ---------------------------------------------------------------- spacing
/// Outer page padding.
pub const PAD: f32 = 16.0;
/// Gap between cards and between sections.
pub const GAP: f32 = 10.0;
/// Card inner padding.
pub const CARD_PAD: f32 = 12.0;
/// Minimum stat-card width before a card wraps to the next row.
pub const CARD_MIN_W: f32 = 200.0;

// ---------------------------------------------------------------- animation
/// Whole entry animation (bars, line, count-up): 600 ms, ease-out.
pub const ANIM_MS: f32 = 600.0;
/// Delay added per card / chip index for the stagger.
pub const STAGGER_MS: f32 = 45.0;
/// Single fade duration.
pub const FADE_MS: f32 = 220.0;
/// Hover lift in pixels.
pub const LIFT: f32 = 2.0;

/// Cubic ease-out, clamped to 0..=1.
pub fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    1.0 - inv * inv * inv
}

/// Entry progress (0..=1) of item `index` given milliseconds elapsed since
/// the data landed: staggered fade-in over `FADE_MS`.
pub fn fade_progress(elapsed_ms: f32, index: usize) -> f32 {
    ease_out((elapsed_ms - index as f32 * STAGGER_MS) / FADE_MS)
}

/// Alpha-modulated copy of `c` for entry progress `p` (1.0 = fully opaque).
pub fn with_fade(c: egui::Color32, p: f32) -> egui::Color32 {
    if p >= 1.0 {
        return c;
    }
    let a = (c.a() as f32 * p.clamp(0.0, 1.0)) as u8;
    egui::Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

/// Same hue at `alpha`, pre-multiplied — soft glows and halos.
pub fn tint(c: egui::Color32, alpha: u8) -> egui::Color32 {
    egui::Color32::from_rgba_premultiplied(
        (c.r() as u32 * alpha as u32 / 255) as u8,
        (c.g() as u32 * alpha as u32 / 255) as u8,
        (c.b() as u32 * alpha as u32 / 255) as u8,
        alpha,
    )
}

/// Pointing-hand cursor for every clickable response (buttons, cards, rows,
/// tabs, chips, links). One helper so nothing is missed.
pub fn hand(resp: egui::Response) -> egui::Response {
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Hover highlight window: lift/tint ease over this many milliseconds.
pub const HOVER_MS: f32 = 130.0;

/// Per-widget hover animation state (0 = idle, 1 = fully hovered).
pub struct HoverAnim {
    pub t: f32,
    pub last: std::time::Instant,
}

impl HoverAnim {
    pub fn new(now: std::time::Instant) -> Self {
        Self { t: 0.0, last: now }
    }
}

/// Step a hover animation toward `hovered`; returns the eased 0..=1 value.
/// Callers request repaints while the value is mid-transition.
pub fn step_hover(h: &mut HoverAnim, hovered: bool, now: std::time::Instant) -> f32 {
    let dt = now.duration_since(h.last).as_secs_f32() * 1000.0;
    h.last = now;
    let target = if hovered { 1.0 } else { 0.0 };
    let delta = (target - h.t).clamp(-1.0, 1.0);
    let step = (dt / HOVER_MS).clamp(0.0, 1.0);
    h.t += delta.signum() * step.min(delta.abs());
    h.t = h.t.clamp(0.0, 1.0);
    ease_out(h.t)
}

// ------------------------------------------------------- banner cards
/// Current-banner card: uniform size (task 4), text left, image box right.
pub const BANNER_CARD_W: f32 = 260.0;
pub const BANNER_CARD_H: f32 = 110.0;
/// Fixed square image box on the card's right edge.
pub const BANNER_IMG: f32 = 90.0;