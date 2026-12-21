//! Normalized banner stats + analysis metrics.
//! Ports reference/warpDataService.ts: calculateWarpMetrics, detectLuckyPeaks,
//! consolidatePeaks, selectWuWaShortcutPeaks, fallbackPeakDetection, getWarpPityWindow.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Game {
    Hsr,
    Genshin,
    WuWa,
}

impl Game {
    pub const ALL: [Game; 3] = [Game::Hsr, Game::Genshin, Game::WuWa];

    pub fn as_str(self) -> &'static str {
        match self {
            Game::Hsr => "hsr",
            Game::Genshin => "genshin",
            Game::WuWa => "wuwa",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Game::Hsr => "HSR",
            Game::Genshin => "Genshin",
            Game::WuWa => "WuWa",
        }
    }

    pub fn from_key(key: &str) -> Option<Game> {
        match key.trim().to_ascii_lowercase().as_str() {
            "hsr" => Some(Game::Hsr),
            "genshin" => Some(Game::Genshin),
            "wuwa" => Some(Game::WuWa),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BannerItem {
    pub name: String,
    pub count: u64,
}

#[derive(Clone, Debug)]
pub struct BannerStats {
    pub game: Game,
    pub banner_id: String,
    pub total_pulls_5: u64,
    /// 0 when the source does not report a user count (WuWa).
    pub users: u64,
    /// 0 when the source does not report 50/50 outcomes (WuWa).
    pub count_win_5: u64,
    pub count_lose_5: u64,
    /// roll -> count of 5-star pulls at that pity roll.
    pub pulls: BTreeMap<u32, u64>,
    /// roll -> probability of a 5-star at that roll.
    pub chance: BTreeMap<u32, f64>,
    /// Per-item 5-star histogram (WuWa only today). Kept for parity with the
    /// reference data model; a future feature will surface it.
    #[allow(dead_code)]
    pub items: Vec<BannerItem>,
    /// false when the source no longer serves a per-pity histogram (WuWa's
    /// Dec-2026 site change: the stats subtree is a 404 error fallback). Only
    /// aggregate totals are available then: the UI shows the totals cards and
    /// one muted "Pity chart not available right now" line, and hides the
    /// chart, median, soft pity rate, lucky peaks, shortcut and sweep cards.
    pub histogram_available: bool,
    /// Aggregate totals beyond `total_pulls_5` / `users` (label, value) pairs
    /// in source order, for sources that report totals without a histogram.
    pub extra_totals: Vec<(String, u64)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BannerType {
    Character,
    Weapon,
    LightCone,
}

#[derive(Clone, Copy, Debug)]
pub struct PityWindow {
    /// Asserted by tests; a future UI feature will display it.
    #[allow(dead_code)]
    pub banner_type: BannerType,
    pub soft_pity_start: u32,
    pub soft_pity_end: u32,
    pub hard_pity: u32,
}

impl BannerStats {
    /// getWarpPityWindow (warpDataService.ts:783) + inferWarpBannerType (:767).
    /// Bounds come from the shared GameConfig table; only the banner-family
    /// heuristic (which ids are weapons / light cones) lives here.
    pub fn pity_window(&self) -> PityWindow {
        let cfg = crate::config::for_game(self.game);
        let id = self.banner_id.as_str();
        let weapon = match self.game {
            Game::Hsr => id.starts_with('3') || id.starts_with('6'),
            Game::Genshin => id.starts_with("400"),
            Game::WuWa => id.starts_with('2') || id.starts_with("101") || id.starts_with("110"),
        };
        let range = if weapon { cfg.weapon } else { cfg.character };
        let banner_type = match self.game {
            Game::Hsr if weapon => BannerType::LightCone,
            _ if weapon => BannerType::Weapon,
            _ => BannerType::Character,
        };
        PityWindow {
            banner_type,
            soft_pity_start: range.soft_start,
            soft_pity_end: range.soft_end,
            hard_pity: range.hard,
        }
    }

    /// calculateWarpMetrics (warpDataService.ts:1444): first roll where the
    /// cumulative count reaches total/2. 0 when there is no data.
    pub fn median_roll(&self) -> u32 {
        let mut cumulative = 0f64;
        let half = self.total_pulls_5 as f64 / 2.0;
        for (roll, count) in &self.pulls {
            cumulative += *count as f64;
            if cumulative >= half {
                return *roll;
            }
        }
        0
    }

    /// calculateWarpMetrics (warpDataService.ts:1466): share of 5-stars in
    /// rolls 75..=80, as a percentage.
    pub fn soft_pity_rate(&self) -> f64 {
        let soft_pulls: u64 = (75..=80u32).filter_map(|roll| self.pulls.get(&roll)).sum();
        if self.total_pulls_5 > 0 {
            (soft_pulls as f64 / self.total_pulls_5 as f64) * 100.0
        } else {
            0.0
        }
    }

    /// WarpAnalyzer.tsx:398: round(win / (win + lose) * 100); None without 50/50 data.
    pub fn win_rate(&self) -> Option<u32> {
        let total = self.count_win_5.saturating_add(self.count_lose_5);
        if total == 0 {
            None
        } else {
            Some(((self.count_win_5 as f64 / total as f64) * 100.0).round() as u32)
        }
    }
}

#[derive(Clone, Debug)]
pub struct Peak {
    pub roll: u32,
    pub chance: f64,
    /// Read by tests; mirrors detectLuckyPeaks output (NOTES.md).
    #[allow(dead_code)]
    pub count: u64,
    /// Intermediate detectLuckyPeaks values kept for algorithm parity.
    #[allow(dead_code)]
    pub z_score: f64,
    #[allow(dead_code)]
    pub is_peak: bool,
    pub composite_score: f64,
    /// detectLuckyPeaks segment label ("pre-soft" / "soft-pity"), kept for parity.
    #[allow(dead_code)]
    pub zone: &'static str,
}

fn chance_at(chance: &BTreeMap<u32, f64>, roll: u32) -> f64 {
    *chance.get(&roll).unwrap_or(&0.0)
}

fn count_at(pulls: &BTreeMap<u32, u64>, roll: u32) -> u64 {
    *pulls.get(&roll).unwrap_or(&0)
}

/// detectLuckyPeaks (warpDataService.ts:1261): z-score peaks in three
/// pre-soft-pity segments plus the soft-pity segment, consolidated.
pub fn detect_lucky_peaks(stats: &BannerStats) -> Vec<Peak> {
    let window = stats.pity_window();
    detect_lucky_peaks_with_window(stats, window.soft_pity_start, window.soft_pity_end)
}

fn detect_lucky_peaks_with_window(
    stats: &BannerStats,
    soft_pity_start: u32,
    soft_pity_end: u32,
) -> Vec<Peak> {
    const TOP_N: usize = 3;
    const MIN_Z: f64 = 0.5;

    if stats.chance.is_empty() {
        return fallback_peak_detection(stats);
    }

    let analyze_segment = |start: u32, end: u32, zone: &'static str| -> Vec<Peak> {
        if start > end {
            return Vec::new();
        }
        // calculateZScores (:1277): population z-scores of chance over [start, end].
        let values: Vec<f64> = (start..=end)
            .map(|roll| chance_at(&stats.chance, roll))
            .collect();
        let mean = values.iter().sum::<f64>() / values.len() as f64;
        let variance =
            values.iter().map(|v| (v - mean) * (v - mean)).sum::<f64>() / values.len() as f64;
        let std_dev = variance.sqrt();

        let mut candidates = Vec::new();
        for roll in start..=end {
            let chance = chance_at(&stats.chance, roll);
            let count = count_at(&stats.pulls, roll);
            let z_score = if std_dev > 0.0 {
                (chance - mean) / std_dev
            } else {
                0.0
            };
            let is_peak = chance > chance_at(&stats.chance, roll - 1)
                && chance > chance_at(&stats.chance, roll + 1);
            let sample_bonus = (count as f64 / 200.0).min(0.3);
            let composite_score = z_score + if is_peak { 0.5 } else { 0.0 } + sample_bonus;
            if z_score >= MIN_Z || is_peak {
                candidates.push(Peak {
                    roll,
                    chance,
                    count,
                    z_score,
                    is_peak,
                    composite_score,
                    zone,
                });
            }
        }
        candidates.sort_by(|a, b| b.composite_score.total_cmp(&a.composite_score));
        candidates.truncate(TOP_N);
        candidates
    };

    let pre_soft_end = soft_pity_start.saturating_sub(1).max(1);
    let segment_size = ((pre_soft_end as f64 / 3.0).ceil() as u32).max(1);
    let mut peaks = Vec::new();
    peaks.extend(analyze_segment(
        1,
        segment_size.min(pre_soft_end),
        "pre-soft",
    ));
    peaks.extend(analyze_segment(
        segment_size + 1,
        (segment_size * 2).min(pre_soft_end),
        "pre-soft",
    ));
    peaks.extend(analyze_segment(
        segment_size * 2 + 1,
        pre_soft_end,
        "pre-soft",
    ));

    // Soft-pity segment (:1338): re-sort by chance descending, truncate.
    let mut soft = analyze_segment(soft_pity_start, soft_pity_end, "soft-pity");
    soft.sort_by(|a, b| b.chance.total_cmp(&a.chance));
    soft.truncate(TOP_N);
    peaks.extend(soft);

    let mut consolidated = consolidate_peaks(&peaks, 10);

    if stats.game == Game::WuWa {
        return select_wuwa_shortcut_peaks(&consolidated, stats, soft_pity_start, soft_pity_end);
    }

    consolidated.sort_by_key(|peak| peak.roll);
    consolidated
}

/// consolidatePeaks (warpDataService.ts:1410): merge peaks closer than
/// minDistance, keeping the higher composite score.
pub fn consolidate_peaks(peaks: &[Peak], min_distance: u32) -> Vec<Peak> {
    let mut sorted: Vec<Peak> = peaks.to_vec();
    sorted.sort_by_key(|peak| peak.roll);
    let mut consolidated: Vec<Peak> = Vec::new();
    for peak in sorted {
        // Compute decisions before mutating: `last()` borrows `consolidated`.
        let push = consolidated
            .last()
            .is_none_or(|last| peak.roll.saturating_sub(last.roll) >= min_distance);
        let beats_last = consolidated
            .last()
            .is_some_and(|last| peak.composite_score > last.composite_score);
        if push {
            consolidated.push(peak);
        } else if beats_last {
            let index = consolidated.len() - 1;
            consolidated[index] = peak;
        }
    }
    consolidated
}

/// selectWuWaShortcutPeaks (warpDataService.ts:1356): one peak per shortcut
/// window (1-10, 24-31, soft start..start+3, hard pity).
fn select_wuwa_shortcut_peaks(
    peaks: &[Peak],
    stats: &BannerStats,
    soft_pity_start: u32,
    soft_pity_end: u32,
) -> Vec<Peak> {
    let score = |peak: &Peak| -> f64 { peak.composite_score };

    let build_peak = |roll: u32, zone: &'static str| -> Option<Peak> {
        if let Some(existing) = peaks.iter().find(|peak| peak.roll == roll) {
            return Some(existing.clone());
        }
        let chance = chance_at(&stats.chance, roll);
        let count = count_at(&stats.pulls, roll);
        if chance == 0.0 && count == 0 {
            return None;
        }
        Some(Peak {
            roll,
            chance,
            count,
            z_score: 0.0,
            is_peak: false,
            composite_score: chance,
            zone,
        })
    };

    let pick_best_in_window = |start: u32, end: u32| -> Option<Peak> {
        let mut best: Option<Peak> = None;
        for peak in peaks
            .iter()
            .filter(|peak| peak.roll >= start && peak.roll <= end)
        {
            if best.as_ref().is_none_or(|b| score(peak) > score(b)) {
                best = Some(peak.clone());
            }
        }
        if best.is_some() {
            return best;
        }
        for roll in start..=end {
            if let Some(peak) = build_peak(roll, "wuwa-shortcut")
                && best.as_ref().is_none_or(|b| score(&peak) > score(b))
            {
                best = Some(peak);
            }
        }
        best
    };

    let mut result: Vec<Peak> = Vec::new();
    if let Some(peak) = pick_best_in_window(1, 10) {
        result.push(peak);
    }
    if let Some(peak) = pick_best_in_window(24, 31) {
        result.push(peak);
    }
    if let Some(peak) = pick_best_in_window(
        soft_pity_start,
        (soft_pity_end - 1).min(soft_pity_start + 3),
    ) {
        result.push(peak);
    }
    if let Some(peak) = build_peak(soft_pity_end, "soft-pity") {
        result.push(peak);
    }
    result.sort_by_key(|peak| peak.roll);
    result
}

/// fallbackPeakDetection (warpDataService.ts:1439): local maxima of counts
/// that are at least 5% of the maximum count. Used when there is no chance data.
fn fallback_peak_detection(stats: &BannerStats) -> Vec<Peak> {
    if stats.pulls.is_empty() {
        return Vec::new();
    }
    let rolls: Vec<u32> = stats.pulls.keys().copied().collect();
    let counts: Vec<u64> = rolls
        .iter()
        .map(|roll| count_at(&stats.pulls, *roll))
        .collect();
    let max_count = counts.iter().copied().max().unwrap_or(0);
    let mut peaks = Vec::new();
    if counts.len() >= 3 {
        for i in 1..counts.len() - 1 {
            if counts[i] > counts[i - 1]
                && counts[i] > counts[i + 1]
                && (counts[i] as f64) >= (max_count as f64) * 0.05
            {
                peaks.push(Peak {
                    roll: rolls[i],
                    chance: 0.0,
                    count: counts[i],
                    z_score: 0.0,
                    is_peak: false,
                    composite_score: 0.0,
                    zone: "unknown",
                });
            }
        }
    }
    peaks
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_stats() -> BannerStats {
        let mut pulls = BTreeMap::new();
        let mut chance = BTreeMap::new();
        for roll in 1..=90 {
            pulls.insert(roll, 10);
            chance.insert(roll, 0.01);
        }
        BannerStats {
            game: Game::Hsr,
            banner_id: "2142".into(),
            total_pulls_5: 900,
            users: 0,
            count_win_5: 0,
            count_lose_5: 0,
            pulls,
            chance,
            items: Vec::new(),
            histogram_available: true,
            extra_totals: Vec::new(),
        }
    }

    #[test]
    fn pity_window_character_banner() {
        let stats = sample_stats();
        let window = stats.pity_window();
        assert_eq!(window.banner_type, BannerType::Character);
        assert_eq!(
            (
                window.soft_pity_start,
                window.soft_pity_end,
                window.hard_pity
            ),
            (75, 90, 90)
        );
    }

    #[test]
    fn pity_window_light_cone_banner() {
        let mut stats = sample_stats();
        stats.banner_id = "340001".into();
        let window = stats.pity_window();
        assert_eq!(window.banner_type, BannerType::LightCone);
        assert_eq!(
            (
                window.soft_pity_start,
                window.soft_pity_end,
                window.hard_pity
            ),
            (65, 80, 80)
        );
    }

    #[test]
    fn median_and_soft_rate() {
        let stats = sample_stats();
        assert_eq!(stats.median_roll(), 45);
        let mut pulls = BTreeMap::new();
        for roll in 75..=80 {
            pulls.insert(roll, 100);
        }
        pulls.insert(1, 100);
        let mut stats = sample_stats();
        stats.pulls = pulls;
        stats.total_pulls_5 = 700;
        // 600/700 * 100 = 85.714...
        assert!((stats.soft_pity_rate() - 85.71428571428571).abs() < 1e-9);
    }

    #[test]
    fn win_rate_rounds_and_handles_zero() {
        let mut stats = sample_stats();
        stats.count_win_5 = 30684;
        stats.count_lose_5 = 22681;
        assert_eq!(stats.win_rate(), Some(57));
        stats.count_win_5 = 0;
        stats.count_lose_5 = 0;
        assert_eq!(stats.win_rate(), None);
    }

    #[test]
    fn fallback_peaks_find_local_maxima() {
        let mut pulls = BTreeMap::new();
        pulls.insert(1, 50);
        pulls.insert(2, 90);
        pulls.insert(3, 60);
        let stats = BannerStats {
            game: Game::Hsr,
            banner_id: "2142".into(),
            total_pulls_5: 200,
            users: 0,
            count_win_5: 0,
            count_lose_5: 0,
            pulls,
            chance: BTreeMap::new(),
            items: Vec::new(),
            histogram_available: true,
            extra_totals: Vec::new(),
        };
        let peaks = detect_lucky_peaks(&stats);
        assert_eq!(peaks.len(), 1);
        assert_eq!(peaks[0].roll, 2);
        assert_eq!(peaks[0].count, 90);
    }
}
