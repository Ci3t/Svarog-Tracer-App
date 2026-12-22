//! One custom chart widget, drawn entirely with `egui::Painter`:
//! - gray bars = total 5★ pulls (left axis); lucky peaks in bright yellow
//!   with a soft glow
//! - mint line with dots = chance % per pity (right axis, fixed 0-100)
//! - x = every pity in the data, labels every 3; legend on top
//! - hover tooltip: Pity / Chance% / Total Pull 5★, marked on peak bars
//! - no drag, zoom or scroll; always fits its space, rescales on new data
//!
//! Pixel geometry is precomputed in `ChartLayout` and cached by the caller
//! (`chart::Cache`): rebuilt only when the allocated rect or the data
//! changes, never per frame.
//!
//! The x axis is capped at the hard pity of the game (90, WuWa 80); rolls
//! beyond the cap are dropped from bars, line, labels and tooltip. The chance
//! line is the real chance at each pity: the source's per-pity value when it
//! provides one, otherwise the hazard rate count[n] / sum(count[k], k >= n)
//! over the same counts as the bars. A pity no pull ever reached is a gap
//! (no point, no segment), never a zero. `anim` (0..=1) grows the bars and
//! draws the line left to right.

use eframe::egui;

use crate::{
    model::{BannerStats, Game},
    theme,
};

/// One x position: pity roll, total 5★ count, chance in percent (0-100).
/// `chance_pct` is `None` when no pull ever reached this pity: the line gaps
/// there instead of dropping to zero.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChartPoint {
    pub roll: u32,
    pub count: u64,
    pub chance_pct: Option<f64>,
}

/// Hard pity per game: the x axis never goes beyond it. Reads the shared
/// GameConfig table so a new game is one new entry there. A configured cap
/// can never exceed the game's hard pity, hence the min.
pub fn pity_cap(game: Game) -> u32 {
    let cfg = crate::config::for_game(game);
    cfg.chart_cap.min(cfg.max_pity)
}

/// Rolls whose source-provided chance sits outside 0..=1. `series` clamps
/// those values into the 0-100 axis (a guard, never the source of truth);
/// callers log each entry as a warning instead of hiding it.
pub fn chance_sanity_warnings(stats: &BannerStats) -> Vec<String> {
    stats
        .chance
        .iter()
        .filter(|(_, p)| **p < 0.0 || **p > 1.0)
        .map(|(roll, p)| {
            format!(
                "{} #{}: chance[{}] = {:.4} outside 0..=1, clamped in chart",
                stats.game.label(),
                stats.banner_id,
                roll,
                p
            )
        })
        .collect()
}

/// One point per pity roll 1..=min(cap, highest roll in the data). Chance:
/// the source's per-pity value when it has one, else the hazard rate
/// count[n] / D[n] with D[n] = sum of counts at rolls >= n (same counts as
/// the bars); None when D[n] == 0.
pub fn series(stats: &BannerStats) -> Vec<ChartPoint> {
    let cap = pity_cap(stats.game);
    let max_roll = stats
        .pulls
        .keys()
        .chain(stats.chance.keys())
        .copied()
        .max()
        .unwrap_or(0)
        .min(cap);
    // D[n] = number of 5★ pulls that reached pity n (suffix sum of counts).
    let mut reached = vec![0u64; max_roll as usize + 1];
    let mut acc = 0u64;
    for roll in (1..=max_roll).rev() {
        acc += stats.pulls.get(&roll).copied().unwrap_or(0);
        reached[roll as usize] = acc;
    }
    (1..=max_roll)
        .map(|roll| {
            let count = stats.pulls.get(&roll).copied().unwrap_or(0);
            let chance_pct = if reached[roll as usize] == 0 {
                None
            } else if let Some(p) = stats.chance.get(&roll) {
                // Guard only: out-of-range source chances (e.g. a broken
                // offset upstream) can never leave the 0-100 axis. They are
                // reported by `chance_sanity_warnings`, not silently fixed.
                Some((p * 100.0).clamp(0.0, 100.0))
            } else {
                Some(count as f64 / reached[roll as usize] as f64 * 100.0)
            };
            ChartPoint {
                roll,
                count,
                chance_pct,
            }
        })
        .collect()
}

/// Precomputed pixel-space geometry for one `(rect, series)` pair. Rebuilt
/// only on data or size change (see `Cache`), so frames never recompute it.
pub struct ChartLayout {
    pub rect: egui::Rect,
    pub plot: egui::Rect,
    pub slot: f32,
    pub bar_w: f32,
    pub max_count: f32,
    /// Bar center x, one per point index.
    pub xs: Vec<f32>,
    /// Chance line position, one per point index; `None` where the line gaps.
    pub line: Vec<Option<egui::Pos2>>,
    /// Per point index: is this roll a lucky peak?
    pub peak: Vec<bool>,
    pub n: usize,
}

impl ChartLayout {
    pub fn new(rect: egui::Rect, points: &[ChartPoint], peak_rolls: &[u32]) -> Self {
        // Legend strip on top, axis label gutters left/right, x labels below.
        let plot = egui::Rect::from_min_max(
            egui::pos2(rect.left() + 42.0, rect.min.y + 30.0),
            egui::pos2(rect.right() - 46.0, rect.bottom() - 22.0),
        );
        let n = points.len();
        let max_count = points.iter().map(|p| p.count as f32).fold(1.0, f32::max);
        let slot = if n == 0 { 0.0 } else { plot.width() / n as f32 };
        let xs: Vec<f32> = points
            .iter()
            .map(|p| plot.left() + (p.roll as f32 - 0.5) * slot)
            .collect();
        let line = points
            .iter()
            .zip(&xs)
            .map(|(p, x)| {
                p.chance_pct
                    .map(|c| egui::pos2(*x, plot.bottom() - (c as f32 / 100.0) * plot.height()))
            })
            .collect();
        let peak = points.iter().map(|p| peak_rolls.contains(&p.roll)).collect();
        Self {
            rect,
            plot,
            slot,
            bar_w: (slot * 0.72).max(1.0),
            max_count,
            xs,
            line,
            peak,
            n,
        }
    }

    /// False when the allocation is too small to draw meaningfully.
    pub fn valid(&self) -> bool {
        self.plot.width() >= 40.0 && self.plot.height() >= 40.0
    }
}

/// Keeps a `ChartLayout` alive across frames; `ensure` rebuilds only when
/// the rect or series length changes, `invalidate` on new data.
pub struct Cache {
    key: (egui::Rect, usize),
    layout: Option<ChartLayout>,
}

impl Cache {
    pub fn new() -> Self {
        Self {
            key: (egui::Rect::NOTHING, 0),
            layout: None,
        }
    }

    pub fn ensure(&mut self, rect: egui::Rect, points: &[ChartPoint], peak_rolls: &[u32]) {
        if self.key != (rect, points.len()) {
            self.layout = Some(ChartLayout::new(rect, points, peak_rolls));
            self.key = (rect, points.len());
        }
    }

    pub fn invalidate(&mut self) {
        self.key = (egui::Rect::NOTHING, 0);
        self.layout = None;
    }

    pub fn layout(&self) -> Option<&ChartLayout> {
        self.layout.as_ref()
    }
}

impl Default for Cache {
    fn default() -> Self {
        Self::new()
    }
}


/// Draw the chart into the allocated area. `layout` must match the rect the
/// caller allocated (see `Cache`); `anim` (0..=1) grows the bars and reveals
/// the chance line left to right (1 = settled).
pub fn draw(
    ui: &mut egui::Ui,
    layout: &ChartLayout,
    points: &[ChartPoint],
    star: &str,
    anim: f32,
    hover: Option<egui::Pos2>,
    you: Option<u32>,
) {
    let anim = theme::ease_out(anim);
    if points.is_empty() || !layout.valid() {
        ui.label("No chart data yet.");
        return;
    }
    let plot = layout.plot;
    // Every mark (bars, line, dots, grid, axis labels) is clipped to the
    // chart rect: a stray point can never paint over the cards above.
    let painter = ui.painter().with_clip_rect(layout.rect);
    let small = egui::FontId::proportional(11.0);
    let bar_color = theme::with_fade(theme::BAR, anim);
    let peak_color = theme::with_fade(theme::BAR_PEAK, anim);
    let line_color = theme::with_fade(theme::LINE, anim);

    // Legend on top: normal bars, lucky peaks, chance line.
    let ly = layout.rect.min.y + 11.0;
    let mut lx = layout.rect.left() + 2.0;
    painter.rect_filled(
        egui::Rect::from_center_size(egui::pos2(lx + 5.0, ly), egui::vec2(10.0, 10.0)),
        egui::CornerRadius::same(2),
        bar_color,
    );
    lx += 16.0;
    lx += painter.text(
        egui::pos2(lx, ly),
        egui::Align2::LEFT_CENTER,
        format!("Total 5{star} pulls"),
        small.clone(),
        theme::MUTED,
    ).width() + 18.0;
    painter.rect_filled(
        egui::Rect::from_center_size(egui::pos2(lx + 5.0, ly), egui::vec2(10.0, 10.0)),
        egui::CornerRadius::same(2),
        peak_color,
    );
    lx += 16.0;
    lx += painter.text(
        egui::pos2(lx, ly),
        egui::Align2::LEFT_CENTER,
        "Lucky peaks",
        small.clone(),
        theme::MUTED,
    ).width() + 18.0;
    painter.line_segment(
        [egui::pos2(lx, ly), egui::pos2(lx + 18.0, ly)],
        egui::Stroke::new(2.0, line_color),
    );
    painter.circle_filled(egui::pos2(lx + 9.0, ly), 2.6, line_color);
    lx += 26.0;
    painter.text(
        egui::pos2(lx, ly),
        egui::Align2::LEFT_CENTER,
        "Chance %",
        small.clone(),
        theme::MUTED,
    );

    // Faint horizontal grid + dual axis labels (left: counts, right: percent).
    for step in 0..=4 {
        let frac = step as f32 / 4.0;
        let y = plot.bottom() - frac * plot.height();
        painter.hline(
            plot.left()..=plot.right(),
            y,
            egui::Stroke::new(1.0, theme::GRID),
        );
        painter.text(
            egui::pos2(plot.left() - 6.0, y),
            egui::Align2::RIGHT_CENTER,
            format!("{}", (layout.max_count * frac).round() as u64),
            small.clone(),
            theme::MUTED,
        );
        painter.text(
            egui::pos2(plot.right() + 6.0, y),
            egui::Align2::LEFT_CENTER,
            format!("{}%", (100.0 * frac) as u32),
            small.clone(),
            theme::MUTED,
        );
    }

    // Count bars, grown from the baseline by `anim`. Peak bars are yellow
    // with two soft glow halos behind them.
    for (i, p) in points.iter().enumerate() {
        if p.count == 0 {
            continue;
        }
        let full_top = plot.bottom() - (p.count as f32 / layout.max_count) * plot.height();
        let top = plot.bottom() - (plot.bottom() - full_top) * anim;
        let bw = layout.bar_w;
        let bar = egui::Rect::from_two_pos(
            egui::pos2(layout.xs[i] - bw / 2.0, top),
            egui::pos2(layout.xs[i] + bw / 2.0, plot.bottom()),
        );
        if layout.peak[i] {
            let grow = 5.0 * anim;
            painter.rect_filled(
                bar.expand(grow),
                egui::CornerRadius::same(5),
                theme::tint(peak_color, 26),
            );
            painter.rect_filled(
                bar.expand(grow / 2.0),
                egui::CornerRadius::same(4),
                theme::tint(peak_color, 60),
            );
        }
        painter.rect_filled(
            bar,
            egui::CornerRadius::same(2),
            if layout.peak[i] { peak_color } else { bar_color },
        );
    }

    // Chance line with a dot at every pity where one exists. Revealed left
    // to right; gaps (None) split the polyline so a pity no pull reached is
    // never bridged. The reveal edge adds one interpolated point so the line
    // grows smoothly instead of jumping per pity.
    let reveal_x = plot.left() + plot.width() * anim;
    let mut seg: Vec<egui::Pos2> = Vec::new();
    for p in &layout.line {
        match *p {
            Some(pt) if pt.x <= reveal_x => seg.push(pt),
            Some(pt) => {
                if let Some(a) = seg.last().copied() {
                    let t = ((reveal_x - a.x) / (pt.x - a.x)).clamp(0.0, 1.0);
                    seg.push(egui::pos2(reveal_x, a.y + (pt.y - a.y) * t));
                }
                if seg.len() > 1 {
                    painter.line(std::mem::take(&mut seg), egui::Stroke::new(2.0, line_color));
                }
            }
            None => {
                if seg.len() > 1 {
                    painter.line(std::mem::take(&mut seg), egui::Stroke::new(2.0, line_color));
                }
            }
        }
    }
    if seg.len() > 1 {
        painter.line(seg, egui::Stroke::new(2.0, line_color));
    }
    for pt in layout.line.iter().copied().flatten() {
        if pt.x <= reveal_x {
            painter.circle_filled(pt, 2.2, line_color);
        }
    }

    // "You: N" marker at the user's saved pity: accent vertical line plus a
    // small label, drawn with the same x mapping as the bars and labels and
    // clipped to the chart rect like everything else.
    if let Some(roll) = you.filter(|r| *r >= 1) {
        let x = plot.left() + (roll as f32 - 0.5) * layout.slot;
        if x >= plot.left() && x <= plot.right() {
            painter.vline(
                x,
                plot.top()..=plot.bottom(),
                egui::Stroke::new(1.5, theme::tint(theme::ACCENT, 210)),
            );
            painter.text(
                egui::pos2(x + 4.0, plot.top() + 5.0),
                egui::Align2::LEFT_TOP,
                format!("You: {roll}"),
                small.clone(),
                theme::ACCENT,
            );
        }
    }

    // X labels every 3 pity.
    for p in points {
        if p.roll % 3 == 0 {
            painter.text(
                egui::pos2(plot.left() + (p.roll as f32 - 0.5) * layout.slot, plot.bottom() + 4.0),
                egui::Align2::CENTER_TOP,
                p.roll.to_string(),
                small.clone(),
                theme::MUTED,
            );
        }
    }

    // Hover: vertical guide + tooltip (Pity / Chance% / Total Pull 5★, peak
    // bars additionally marked).
    if let Some(ptr) = hover.filter(|p| plot.contains(*p)) {
        let idx = (((ptr.x - plot.left()) / layout.slot).floor() as usize).clamp(0, layout.n - 1);
        if let Some(p) = points.get(idx) {
            let xc = layout.xs[idx];
            painter.vline(
                xc,
                plot.top()..=plot.bottom(),
                egui::Stroke::new(1.0, theme::GUIDE),
            );
            let mut tip_x = ptr.x + 14.0;
            if tip_x + 168.0 > layout.rect.right() {
                tip_x = ptr.x - 182.0;
            }
            let tip_y = (ptr.y - 10.0).clamp(layout.rect.top(), layout.rect.bottom() - 90.0);
            let peak = layout.peak[idx];
            egui::Area::new(egui::Id::new("chart_tooltip"))
                .order(egui::Order::Foreground)
                .movable(false)
                .current_pos(egui::pos2(tip_x, tip_y))
                .show(ui.ctx(), |ui| {
                    egui::Frame::group(ui.style())
                        .fill(theme::CARD)
                        .stroke(egui::Stroke::new(1.0, theme::BORDER))
                        .corner_radius(egui::CornerRadius::same(theme::R_CHIP))
                        .inner_margin(egui::Margin::same(8))
                        .shadow(egui::epaint::Shadow {
                            offset: [0, 4],
                            blur: 12,
                            spread: 0,
                            color: egui::Color32::from_black_alpha(140),
                        })
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(format!("Pity: {}", p.roll)).color(theme::TEXT),
                            );
                            ui.label(
                                egui::RichText::new(match p.chance_pct {
                                    Some(c) => format!("Chance: {:.2}%", c),
                                    None => "Chance: —".to_string(),
                                })
                                .color(theme::LINE),
                            );
                            ui.label(
                                egui::RichText::new(format!("Total Pull 5{star}: {}", p.count))
                                    .color(theme::TEXT),
                            );
                            if peak {
                                ui.label(
                                    egui::RichText::new("Lucky peak").color(theme::BAR_PEAK),
                                );
                            }
                        });
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Game;
    use std::collections::BTreeMap;

    fn stats(pulls: &[(u32, u64)], chance: &[(u32, f64)]) -> BannerStats {
        stats_g(Game::Hsr, pulls, chance)
    }

    fn stats_g(game: Game, pulls: &[(u32, u64)], chance: &[(u32, f64)]) -> BannerStats {
        BannerStats {
            game,
            banner_id: "2142".to_string(),
            total_pulls_5: pulls.iter().map(|(_, c)| c).sum(),
            users: 0,
            count_win_5: 0,
            count_lose_5: 0,
            pulls: pulls.iter().copied().collect::<BTreeMap<u32, u64>>(),
            chance: chance.iter().copied().collect::<BTreeMap<u32, f64>>(),
            items: Vec::new(),
            histogram_available: true,
            extra_totals: Vec::new(),
        }
    }

    /// Out-of-range source chances are clamped into 0..=100 and reported as
    /// warnings (regression: Genshin weapon banners showed 250.44%).
    #[test]
    fn out_of_range_chance_is_clamped_and_warned() {
        let mut s = stats(&[(70, 10), (71, 5)], &[]);
        s.chance.insert(70, 2.5044);
        s.chance.insert(71, -0.5);
        let pts = series(&s);
        let p70 = pts.iter().find(|p| p.roll == 70).expect("roll 70");
        assert_eq!(p70.chance_pct, Some(100.0));
        let p71 = pts.iter().find(|p| p.roll == 71).expect("roll 71");
        assert_eq!(p71.chance_pct, Some(0.0));
        let warnings = chance_sanity_warnings(&s);
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].contains("chance[70]"), "{warnings:?}");
    }

    /// A provided per-pity chance is plotted exactly; a roll missing from the
    /// chance map but reached by pulls gets the hazard rate (0 when count 0).
    #[test]
    fn series_provides_exact_chance_and_hazard_fallback() {
        let s = stats(&[(1, 5), (70, 3)], &[(1, 0.01), (70, 0.5)]);
        let pts = series(&s);
        assert_eq!(pts.len(), 70, "one point per roll 1..=max roll");
        assert_eq!(
            pts[0],
            ChartPoint {
                roll: 1,
                count: 5,
                chance_pct: Some(1.0)
            }
        );
        // Roll 2: D[2] = 3 > 0, no provided value -> hazard 0/3 = 0.
        assert_eq!(
            pts[1],
            ChartPoint {
                roll: 2,
                count: 0,
                chance_pct: Some(0.0)
            }
        );
        assert_eq!(
            pts[69],
            ChartPoint {
                roll: 70,
                count: 3,
                chance_pct: Some(50.0)
            }
        );
    }

    /// Hand-computed hazard: counts {1:2, 2:1, 5:1} give D = 4,2,1,1,1 and
    /// chance 50/50/0/0/100; a pity past the last pull (D = 0) is a gap.
    #[test]
    fn hazard_matches_hand_computed_example_and_gaps_at_zero_denominator() {
        let s = stats(&[(1, 2), (2, 1), (5, 1)], &[]);
        let pts = series(&s);
        let want = [
            (1, Some(50.0)),
            (2, Some(50.0)),
            (3, Some(0.0)),
            (4, Some(0.0)),
            (5, Some(100.0)),
        ];
        assert_eq!(pts.len(), 5);
        for (p, (roll, chance)) in pts.iter().zip(want) {
            assert_eq!((p.roll, p.chance_pct), (roll, chance));
        }
        // Extending the chance map past the last pull keeps the domain but
        // the line gaps there: no pull reached pity 9.
        let s2 = stats_g(Game::Hsr, &[(5, 1)], &[(5, 0.2), (9, 0.9)]);
        let pts2 = series(&s2);
        assert_eq!(pts2.len(), 9, "chance keys extend the domain");
        assert_eq!(pts2[8].chance_pct, None, "D[9] = 0 -> gap, not 0");
        assert_eq!(pts2[4].chance_pct, Some(20.0), "provided value wins");
    }

    /// The x axis stops at the hard pity: 90 for HSR/Genshin, 80 for WuWa.
    /// Rolls beyond the cap never appear, even with data.
    #[test]
    fn domain_is_capped_at_hard_pity() {
        let s = stats(&[(90, 1), (91, 2), (153, 1)], &[(91, 0.5), (153, 0.5)]);
        let pts = series(&s);
        assert_eq!(pts.len(), 90);
        assert_eq!(pts.last().expect("series").roll, 90);
        assert!(pts.iter().all(|p| p.roll <= 90));

        let w = stats_g(Game::WuWa, &[(80, 2), (81, 5)], &[]);
        let pts = series(&w);
        assert_eq!(pts.len(), 80);
        assert_eq!(pts.last().expect("series").roll, 80);
        assert_eq!(
            pts[79],
            ChartPoint {
                roll: 80,
                count: 2,
                chance_pct: Some(100.0)
            }
        );
    }

    #[test]
    fn empty_stats_give_empty_series() {
        let s = stats(&[], &[]);
        assert!(series(&s).is_empty());
    }

    /// Layout precomputes pixel geometry once per (rect, data) pair: one x
    /// and one line point per pity, peaks flagged, increasing left to right.
    #[test]
    fn layout_precomputes_xs_line_and_peaks() {
        let s = stats(&[(1, 5), (70, 3)], &[(1, 0.01), (70, 0.5)]);
        let pts = series(&s);
        let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 320.0));
        let l = ChartLayout::new(rect, &pts, &[70]);
        assert_eq!(l.xs.len(), 70);
        assert_eq!(l.line.len(), 70);
        assert!(l.xs.windows(2).all(|w| w[0] < w[1]), "xs increase left to right");
        assert_eq!(l.peak.iter().filter(|p| **p).count(), 1);
        assert!(l.peak[69]);
        assert!(!l.peak[0]);
        assert!(l.valid());
        // A tiny allocation is rejected instead of drawing garbage.
        let tiny = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(60.0, 60.0));
        assert!(!ChartLayout::new(tiny, &pts, &[]).valid());
    }

    /// Cache rebuilds only on rect/series-length change and drops everything
    /// on invalidate (new data).
    #[test]
    fn cache_rebuilds_only_on_change() {
        let s = stats(&[(1, 5)], &[(1, 0.01)]);
        let pts = series(&s);
        let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(400.0, 300.0));
        let mut cache = Cache::new();
        cache.ensure(rect, &pts, &[]);
        let first = cache.layout().expect("layout").rect;
        cache.ensure(rect, &pts, &[]);
        assert_eq!(cache.layout().expect("layout").rect, first);
        let other = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(500.0, 300.0));
        cache.ensure(other, &pts, &[]);
        assert_eq!(cache.layout().expect("layout").rect.width(), 500.0);
        cache.invalidate();
        assert!(cache.layout().is_none());
    }
}