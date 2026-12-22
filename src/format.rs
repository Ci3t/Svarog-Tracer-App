//! Shortcut-digit and sweep-path maths. The shortcut digits reproduce the
//! exact reference format (WarpAnalyzer.tsx:525 `shortcutString`): the digits
//! of `roll % 10` joined by single spaces.

use crate::model::Peak;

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

#[cfg(test)]
mod tests {
    use super::*;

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

}
