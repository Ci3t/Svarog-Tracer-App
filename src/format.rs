//! Summary string generation. The shortcut digits reproduce the exact
//! reference format (WarpAnalyzer.tsx:525 `shortcutString`): the digits of
//! `roll % 10` joined by single spaces.

use crate::model::{BannerStats, Game, Peak, detect_lucky_peaks};

#[derive(Clone, Copy)]
pub struct Symbols {
    pub star: &'static str,
}

impl Symbols {
    /// Segoe UI Symbol provides the star glyph; otherwise ASCII `*` so the
    /// symbol never renders as a box.
    pub fn detect() -> Self {
        if std::path::Path::new("C:\\Windows\\Fonts\\seguisym.ttf").exists() {
            Symbols { star: "\u{2605}" }
        } else {
            Symbols { star: "*" }
        }
    }
}

/// One step of the sweep path (WarpAnalyzer.tsx:548).
#[derive(Clone, Debug)]
pub struct SweepStep {
    pub singles: u32,
    pub x10s: u32,
    pub lands_on: u32,
    pub chance: f64,
}

/// shortcutString (WarpAnalyzer.tsx:525): digits of peaks below the cutoff,
/// joined by " ". `"---"` when there are none.
pub fn shortcut_string(peaks: &[Peak], cutoff: u32) -> String {
    let mut rolls: Vec<u32> = peaks
        .iter()
        .map(|peak| peak.roll)
        .filter(|roll| *roll < cutoff)
        .collect();
    if rolls.is_empty() {
        return "---".to_string();
    }
    rolls.sort_unstable();
    rolls
        .iter()
        .map(|roll| (roll % 10).to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Sweep path through the shortcut digits: singles to the next matching digit,
/// then 10-pulls until landing on the peak roll (WarpAnalyzer.tsx:548).
pub fn sweep_path(peaks: &[Peak], cutoff: u32) -> Vec<SweepStep> {
    let mut steps = Vec::new();
    let mut position = 0u32;
    for peak in peaks.iter().filter(|peak| peak.roll < cutoff) {
        let target_digit = peak.roll % 10;
        let current_digit = position % 10;
        let singles_needed = (target_digit + 10 - current_digit) % 10;
        let total_distance = peak.roll - position;
        let x10_count = total_distance.saturating_sub(singles_needed) / 10;
        steps.push(SweepStep {
            singles: singles_needed,
            x10s: x10_count,
            lands_on: peak.roll,
            chance: peak.chance,
        });
        position = peak.roll;
    }
    steps
}

/// Multi-line copyable summary. The "Shortcut:" line uses the exact reference
/// format; other lines follow the format documented in NOTES.md.
pub fn summary(stats: &BannerStats, symbols: Symbols) -> String {
    // Site-change fallback (WuWa Dec-2026): no histogram, only aggregate
    // totals. Never a red error; the copied string says so plainly.
    if !stats.histogram_available {
        let mut lines = vec![format!(
            "Warp Analyzer — {} #{}",
            stats.game.label(),
            stats.banner_id
        )];
        let mut totals = format!("Total 5{}: {}", symbols.star, stats.total_pulls_5);
        if stats.users > 0 {
            totals.push_str(&format!("   Users: {}", stats.users));
        }
        for (label, value) in &stats.extra_totals {
            totals.push_str(&format!("   {label}: {value}"));
        }
        lines.push(totals);
        lines.push("Pity chart not available right now".to_string());
        return lines.join("\n");
    }

    let window = stats.pity_window();
    let peaks = detect_lucky_peaks(stats);
    let cutoff = if stats.game == Game::WuWa {
        window.hard_pity
    } else {
        window.soft_pity_start
    };

    let mut lines = Vec::new();
    lines.push(format!(
        "Warp Analyzer — {} #{}",
        stats.game.label(),
        stats.banner_id
    ));

    let mut totals = format!("Total 5{}: {}", symbols.star, stats.total_pulls_5);
    if stats.users > 0 {
        totals.push_str(&format!("   Users: {}", stats.users));
    }
    lines.push(totals);

    if let Some(rate) = stats.win_rate() {
        lines.push(format!("50/50 win rate: {}%", rate));
    }

    lines.push(format!(
        "Median roll: {}   Soft pity rate (75-80): {:.2}%",
        stats.median_roll(),
        stats.soft_pity_rate()
    ));

    if peaks.is_empty() {
        lines.push("Lucky peaks: none".to_string());
    } else {
        let peak_list = peaks
            .iter()
            .map(|peak| format!("{} ({:.2}%)", peak.roll, peak.chance * 100.0))
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!("Lucky peaks: {peak_list}"));
    }

    lines.push(format!("Shortcut: {}", shortcut_string(&peaks, cutoff)));

    let steps = sweep_path(&peaks, cutoff);
    if !steps.is_empty() {
        let step_list = steps
            .iter()
            .map(|step| {
                format!(
                    "{}x1 -> {}x10 -> #{} ({:.1}%)",
                    step.singles,
                    step.x10s,
                    step.lands_on,
                    step.chance * 100.0
                )
            })
            .collect::<Vec<_>>()
            .join(" | ");
        lines.push(format!("Sweep: {step_list}"));
    }

    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::BannerItem;
    use std::collections::BTreeMap;

    fn peak(roll: u32, chance: f64) -> Peak {
        Peak {
            roll,
            chance,
            count: 1,
            z_score: 0.0,
            is_peak: false,
            composite_score: chance,
            zone: "test",
        }
    }

    #[test]
    fn shortcut_digits_match_reference_format() {
        // WarpAnalyzer.tsx:525: digit of roll % 10, joined by " ".
        let peaks = vec![peak(6, 0.02), peak(1, 0.03), peak(16, 0.05), peak(80, 0.9)];
        assert_eq!(shortcut_string(&peaks, 75), "1 6 6");
        assert_eq!(shortcut_string(&peaks, 10), "1 6");
        assert_eq!(shortcut_string(&[], 75), "---");
    }

    #[test]
    fn sweep_path_walks_digits() {
        let peaks = vec![peak(6, 0.02), peak(16, 0.05)];
        let steps = sweep_path(&peaks, 75);
        assert_eq!(steps.len(), 2);
        // 0 -> 6: six singles, no x10.
        assert_eq!(
            (steps[0].singles, steps[0].x10s, steps[0].lands_on),
            (6, 0, 6)
        );
        // 6 -> 16: six singles + one x10.
        assert_eq!(
            (steps[1].singles, steps[1].x10s, steps[1].lands_on),
            (0, 1, 16)
        );
    }

    #[test]
    fn summary_contains_expected_lines() {
        let mut pulls = BTreeMap::new();
        let mut chance = BTreeMap::new();
        for roll in 1..=90 {
            pulls.insert(roll, 1);
            chance.insert(roll, 0.01);
        }
        let stats = BannerStats {
            game: Game::Hsr,
            banner_id: "2142".into(),
            total_pulls_5: 90,
            users: 42,
            count_win_5: 30,
            count_lose_5: 12,
            pulls,
            chance,
            items: vec![BannerItem {
                name: "X".into(),
                count: 1,
            }],
            histogram_available: true,
            extra_totals: Vec::new(),
        };
        let text = summary(&stats, Symbols { star: "*" });
        assert!(text.contains("Warp Analyzer — HSR #2142"), "{text}");
        assert!(text.contains("Total 5*: 90   Users: 42"), "{text}");
        assert!(text.contains("50/50 win rate: 71%"), "{text}");
        assert!(text.contains("Median roll: 45"), "{text}");
        assert!(text.contains("Shortcut:"), "{text}");
        // WuWa has no users/win data: those lines must be absent.
        let mut wuwa = stats.clone();
        wuwa.game = Game::WuWa;
        wuwa.users = 0;
        wuwa.count_win_5 = 0;
        wuwa.count_lose_5 = 0;
        let wuwa_text = summary(&wuwa, Symbols { star: "*" });
        assert!(!wuwa_text.contains("Users:"), "{wuwa_text}");
        assert!(!wuwa_text.contains("win rate"), "{wuwa_text}");
    }

    /// Site-change fallback summary (WuWa Dec-2026): totals plus one plain
    /// "not available" line, never the histogram-derived cards, never an error.
    #[test]
    fn partial_summary_shows_totals_and_fallback_line() {
        let stats = BannerStats {
            game: Game::WuWa,
            banner_id: "100046".into(),
            total_pulls_5: 32413,
            users: 21915,
            count_win_5: 0,
            count_lose_5: 0,
            pulls: BTreeMap::new(),
            chance: BTreeMap::new(),
            items: Vec::new(),
            histogram_available: false,
            extra_totals: vec![("Total 4*".into(), 199424)],
        };
        let text = summary(&stats, Symbols { star: "*" });
        assert!(text.contains("Warp Analyzer — WuWa #100046"), "{text}");
        assert!(text.contains("Total 5*: 32413   Users: 21915   Total 4*: 199424"), "{text}");
        assert!(text.contains("Pity chart not available right now"), "{text}");
        // No histogram-derived lines in the fallback.
        assert!(!text.contains("Median roll"), "{text}");
        assert!(!text.contains("Soft pity rate"), "{text}");
        assert!(!text.contains("Lucky peaks"), "{text}");
        assert!(!text.contains("Shortcut"), "{text}");
    }
}
