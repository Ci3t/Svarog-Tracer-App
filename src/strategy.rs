//! Pull-strategy steps, ported verbatim from `reference/WarpAnalyzer.tsx`
//! `pullStrategy` useMemo (lines 476-521):
//! - peaks below the cutoff (`wuwa` -> hard pity, else soft pity start),
//!   sorted by roll;
//! - walk from roll 0 to each peak, emitting an x1 chip for `rolls % 10`
//!   singles and an x10 chip per group of ten;
//! - chance is the peak chance in percent with two decimals (`toFixed(2)`).

/// Chip action kind: single pulls or ten-pulls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    X1,
    X10,
}

impl Kind {
    /// TS label: `x1` / `x10`, repeated `×N` when count > 1.
    pub fn label(self, count: u32) -> String {
        let base = match self {
            Kind::X1 => "x1",
            Kind::X10 => "x10",
        };
        if count > 1 {
            format!("{base}×{count}")
        } else {
            base.to_string()
        }
    }
}

/// One strategy chip: action, roll range and the peak chance it leads to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub kind: Kind,
    /// Roll before the step.
    pub from: u32,
    /// Roll after the step.
    pub to: u32,
    /// Number of singles (x1) or groups of ten (x10).
    pub count: u32,
    /// `(peak.chance * 100).toFixed(2)` from the TS.
    pub chance: String,
}

impl Step {
    /// TS chip range label (WarpAnalyzer.tsx:1450-1453): x1 from 0 renders
    /// `→{to}`, otherwise `{from + 1}→{to}`; x10 renders `{from}→{to}`.
    pub fn range(&self) -> String {
        match self.kind {
            Kind::X1 if self.from == 0 => format!("→{}", self.to),
            Kind::X1 => format!("{}→{}", self.from + 1, self.to),
            Kind::X10 => format!("{}→{}", self.from, self.to),
        }
    }
}

/// Port of the TS `pullStrategy` useMemo. `peaks` are `(roll, chance)` pairs
/// (chance as a fraction); `cutoff` excludes peaks at or beyond it
/// (`strategyCutoff`, WarpAnalyzer.tsx:480).
pub fn steps(peaks: &[(u32, f64)], cutoff: u32) -> Vec<Step> {
    let mut sorted: Vec<(u32, f64)> = peaks
        .iter()
        .copied()
        .filter(|(roll, _)| *roll < cutoff)
        .collect();
    sorted.sort_by_key(|(roll, _)| *roll);

    let mut out = Vec::new();
    let mut current_roll: u32 = 0;
    for (target_roll, chance) in sorted {
        let rolls_to_reach = target_roll.saturating_sub(current_roll);
        if rolls_to_reach == 0 {
            continue;
        }
        let singles = rolls_to_reach % 10;
        let x10s = rolls_to_reach / 10;
        let chance_str = format!("{:.2}", chance * 100.0);
        if singles > 0 {
            let next = current_roll + singles;
            out.push(Step {
                kind: Kind::X1,
                from: current_roll,
                to: next,
                count: singles,
                chance: chance_str.clone(),
            });
            current_roll = next;
        }
        if x10s > 0 {
            let next = current_roll + x10s * 10;
            out.push(Step {
                kind: Kind::X10,
                from: current_roll,
                to: next,
                count: x10s,
                chance: chance_str,
            });
            current_roll = next;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hand-traced from the TS: peaks (3, .0076), (13, .0076), (16, .0073)
    /// with cutoff 75 give x1 0→3, x10 3→13, x1 13→16.
    #[test]
    fn splits_singles_and_groups() {
        let s = steps(&[(3, 0.0076), (16, 0.0073), (13, 0.0076)], 75);
        assert_eq!(
            s,
            vec![
                Step { kind: Kind::X1, from: 0, to: 3, count: 3, chance: "0.76".into() },
                Step { kind: Kind::X10, from: 3, to: 13, count: 1, chance: "0.76".into() },
                Step { kind: Kind::X1, from: 13, to: 16, count: 3, chance: "0.73".into() },
            ]
        );
    }

    /// Peaks at or beyond the cutoff are excluded (`strategyCutoff`), and a
    /// peak equal to the previous roll emits nothing.
    #[test]
    fn cutoff_and_zero_distance() {
        let s = steps(&[(74, 0.5), (75, 0.9), (74, 0.5)], 75);
        assert_eq!(
            s,
            vec![
                Step { kind: Kind::X1, from: 0, to: 4, count: 4, chance: "50.00".into() },
                Step { kind: Kind::X10, from: 4, to: 74, count: 7, chance: "50.00".into() },
            ]
        );
    }

    /// Chip range labels follow the TS markup exactly.
    #[test]
    fn range_labels() {
        let s = steps(&[(3, 0.01), (64, 0.0656)], 75);
        assert_eq!(s[0].range(), "→3");
        let x1_late = Step { kind: Kind::X1, from: 63, to: 64, count: 1, chance: "6.56".into() };
        assert_eq!(x1_late.range(), "64→64");
        let x10 = Step { kind: Kind::X10, from: 64, to: 74, count: 1, chance: "6.56".into() };
        assert_eq!(x10.range(), "64→74");
        assert_eq!(
            Step {
                kind: Kind::X10,
                from: 0,
                to: 20,
                count: 2,
                chance: "0.70".into()
            }
            .kind
            .label(2),
            "x10×2"
        );
    }
}