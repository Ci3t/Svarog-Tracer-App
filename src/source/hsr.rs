//! Star Rail Station API parser.
//! tests/fixtures/hsr.json is `{compat_ver, stats}`; the reference (warpDataService.ts
//! fetchWarpStats:865) uses `stats.by_rollnum_pulls_5` / `by_rollnum_chance_5`
//! directly, no transformation.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::model::{BannerStats, Game};

pub fn url(id: &str) -> String {
    crate::config::url(crate::model::Game::Hsr, id)
}

#[derive(Deserialize)]
struct HsrResponse {
    stats: HsrStats,
}

#[derive(Deserialize)]
struct HsrStats {
    total_pulls_5: u64,
    users: u64,
    count_win_5: u64,
    count_lose_5: u64,
    by_rollnum_pulls_5: BTreeMap<String, u64>,
    by_rollnum_chance_5: BTreeMap<String, f64>,
}

pub fn parse(id: &str, raw: &str) -> Result<BannerStats, String> {
    let response: HsrResponse = serde_json::from_str(raw)
        .map_err(|err| format!("HSR: starrailstation.com returned invalid JSON: {err}"))?;
    let stats = response.stats;

    let mut pulls = BTreeMap::new();
    for (key, count) in &stats.by_rollnum_pulls_5 {
        if let Ok(roll) = key.parse::<u32>() {
            pulls.insert(roll, *count);
        }
    }
    let mut chance = BTreeMap::new();
    for (key, value) in &stats.by_rollnum_chance_5 {
        if let Ok(roll) = key.parse::<u32>() {
            chance.insert(roll, *value);
        }
    }

    Ok(BannerStats {
        game: Game::Hsr,
        banner_id: id.trim().to_string(),
        total_pulls_5: stats.total_pulls_5,
        users: stats.users,
        count_win_5: stats.count_win_5,
        count_lose_5: stats.count_lose_5,
        pulls,
        chance,
        items: Vec::new(),
        histogram_available: true,
        extra_totals: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{self, Symbols};
    use crate::model::detect_lucky_peaks;

    const SAMPLE: &str = include_str!("../../tests/fixtures/hsr.json");

    fn parsed() -> BannerStats {
        parse("2142", SAMPLE).expect("sample parses")
    }

    #[test]
    fn url_format() {
        assert_eq!(
            url("2142"),
            "https://starrailstation.com/api/v1/warp_fetch/2142?compare_id=0"
        );
    }

    #[test]
    fn parses_real_sample_values() {
        let stats = parsed();
        assert_eq!(stats.game, Game::Hsr);
        assert_eq!(stats.banner_id, "2142");
        assert_eq!(stats.total_pulls_5, 75156);
        assert_eq!(stats.users, 43027);
        assert_eq!(stats.count_win_5, 30684);
        assert_eq!(stats.count_lose_5, 22681);
        assert_eq!(stats.pulls.len(), 145);
        // Real values from tests/fixtures/hsr.json.
        assert_eq!(stats.pulls.get(&1), Some(&550));
        assert_eq!(stats.pulls.get(&75), Some(&5493));
        assert_eq!(stats.pulls.get(&90), Some(&3));
        assert_eq!(stats.pulls.get(&153), Some(&1));
        assert!((stats.chance.get(&1).copied().unwrap_or(0.0) - 0.007379282).abs() < 1e-12);
        assert!((stats.chance.get(&153).copied().unwrap_or(0.0) - 0.5).abs() < 1e-12);
        assert!(stats.items.is_empty());
    }

    #[test]
    fn metrics_match_reference_formulas() {
        let stats = parsed();
        assert_eq!(stats.median_roll(), 76);
        assert!((stats.soft_pity_rate() - 49.65139177178136).abs() < 1e-9);
        assert_eq!(stats.win_rate(), Some(57));
    }

    #[test]
    fn pity_window_character_and_light_cone() {
        let stats = parsed();
        let window = stats.pity_window();
        assert_eq!(window.soft_pity_start, 75);
        assert_eq!(window.soft_pity_end, 90);
        assert_eq!(window.hard_pity, 90);

        let mut lc = parsed();
        lc.banner_id = "340001".into();
        let window = lc.pity_window();
        assert_eq!(window.soft_pity_start, 65);
        assert_eq!(window.hard_pity, 80);
    }

    #[test]
    fn lucky_peaks_match_reference_algorithm() {
        // Computed by porting detectLuckyPeaks (warpDataService.ts:1261) over
        // tests/fixtures/hsr.json: three pre-soft segments [1,25] [26,50] [51,74]
        // plus soft [75,90], consolidated at distance 10.
        let stats = parsed();
        let peaks = detect_lucky_peaks(&stats);
        let rolls: Vec<u32> = peaks.iter().map(|peak| peak.roll).collect();
        assert_eq!(rolls, vec![13, 26, 39, 63, 74, 84]);
        // Peak data agrees with the parsed maps.
        for peak in &peaks {
            assert_eq!(
                peak.count,
                stats.pulls.get(&peak.roll).copied().unwrap_or(0)
            );
            assert!(
                (peak.chance - stats.chance.get(&peak.roll).copied().unwrap_or(0.0)).abs() < 1e-12
            );
            assert!(peak.roll >= 1 && peak.roll <= 90);
        }
    }

    #[test]
    fn summary_string_format() {
        let stats = parsed();
        let text = format::summary(&stats, Symbols { star: "*" });
        assert!(text.contains("Warp Analyzer — HSR #2142"), "{text}");
        assert!(text.contains("Total 5*: 75156   Users: 43027"), "{text}");
        assert!(text.contains("50/50 win rate: 57%"), "{text}");
        assert!(text.contains("Median roll: 76"), "{text}");
        assert!(text.contains("Soft pity rate (75-80): 49.65%"), "{text}");
        assert!(
            text.contains(
                "13 (0.76%), 26 (0.73%), 39 (0.69%), 63 (0.70%), 74 (6.56%), 84 (49.73%)"
            ),
            "{text}"
        );
        // Peaks below the soft-pity cutoff 75: 13, 26, 39, 63, 74 -> digits.
        assert!(text.contains("Shortcut: 3 6 9 3 4"), "{text}");
    }

    #[test]
    fn invalid_json_is_readable_error() {
        let err = parse("2142", "<html>challenge page</html>").unwrap_err();
        assert!(err.contains("HSR:"), "{err}");
        assert!(err.contains("invalid JSON"), "{err}");
    }
}
