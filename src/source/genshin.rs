//! Paimon.moe wish API parser.
//! Port of transformGenshinData (warpDataService.ts:1703) +
//! alignGenshinWeaponRolls (:1628) + calculateGenshinWinLoss (:1835).
//!
//! Both banner families (300... characters, 400... weapons) share one
//! indexing: Paimon's weapon payload opens with a single empty chart bin
//! (pity[0] == 0), so pity[index] is the count at pity `index` and
//! roll == index with the empty bin dropped. chance[roll] = pity[roll] /
//! countEachPity[roll - 1] (countEachPity[0] = pity 1), falling back to
//! pity[roll] / total when the denominator is missing.
//!
//! The reference's weapon offset (roll = index + 1, chance = pity[index] /
//! cep[index]) double-counts that empty bin and is wrong on real data:
//! tests/fixtures/genshin_400109 has pity[71] = 1126 > countEachPity[71] = 839,
//! i.e. chances above 100% ("#72 · 250.44%" in the UI). The shared indexing
//! keeps every chance inside 0..=1 for both samples.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::model::{BannerStats, Game};

pub fn url(id: &str) -> String {
    crate::config::url(crate::model::Game::Genshin, id)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PaimonResponse {
    #[serde(default)]
    pity_count: PityCount,
    #[serde(default)]
    count_each_pity: Vec<u64>,
    #[serde(default)]
    list: Vec<PaimonItem>,
    #[serde(default)]
    total: Option<Total>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PityCount {
    #[serde(default)]
    legendary: Vec<u64>,
}

#[derive(Deserialize)]
struct Total {
    #[serde(default)]
    legendary: u64,
    #[serde(default)]
    users: u64,
}

#[derive(Deserialize)]
struct PaimonItem {
    name: String,
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    count: u64,
    #[serde(default)]
    guaranteed: u64,
}

/// Standard-pool names used by calculateGenshinWinLoss (warpDataService.ts:1835).
const STANDARD_POOL: [&str; 17] = [
    "diluc",
    "jean",
    "keqing",
    "mona",
    "qiqi",
    "tighnari",
    "dehya",
    "amos_bow",
    "skyward_harp",
    "skyward_atlas",
    "lost_prayer_to_the_sacred_winds",
    "primordial_jade_winged_spear",
    "skyward_spine",
    "wolfs_gravestone",
    "skyward_pride",
    "skyward_blade",
    "aquila_favonia",
];

fn is_standard(item: &PaimonItem) -> bool {
    STANDARD_POOL.contains(&item.name.as_str())
}

fn is_character_or_weapon(item: &PaimonItem) -> bool {
    matches!(item.kind.as_deref(), Some("character") | Some("weapon"))
}

/// calculateGenshinWinLoss: wins = featured (non-standard, count > 500)
/// pulls minus guaranteed; losses = all standard-pool pulls.
fn calculate_genshin_win_loss(list: &[PaimonItem]) -> (u64, u64) {
    if list.is_empty() {
        return (0, 0);
    }
    let mut wins: i64 = 0;
    for item in list
        .iter()
        .filter(|item| is_character_or_weapon(item) && !is_standard(item) && item.count > 500)
    {
        wins += item.count as i64 - item.guaranteed as i64;
    }
    let losses: u64 = list
        .iter()
        .filter(|item| is_character_or_weapon(item) && is_standard(item))
        .map(|item| item.count)
        .sum();
    (wins.max(0) as u64, losses)
}

pub fn parse(id: &str, raw: &str) -> Result<BannerStats, String> {
    let response: PaimonResponse = serde_json::from_str(raw)
        .map_err(|err| format!("Genshin: api.paimon.moe returned invalid JSON: {err}"))?;
    let trimmed = id.trim();
    let pity = &response.pity_count.legendary;
    let cep = &response.count_each_pity;

    // First pass: pull counts per roll + grand total (transformGenshinData).
    // Both families share one indexing: the weapon payload's leading empty
    // bin (pity[0] == 0) is dropped, pity[index] is the count at pity index.
    let mut total_pulls: u64 = 0;
    let mut pulls: BTreeMap<u32, u64> = BTreeMap::new();
    for (index, &count) in pity.iter().enumerate() {
        if index == 0 {
            continue;
        }
        pulls.insert(index as u32, count);
        total_pulls += count;
    }

    // Second pass: conditional chance per roll: pity[roll] /
    // countEachPity[roll - 1] (countEachPity[0] = pity 1), falling back to
    // pity[roll] / total when the denominator is missing.
    let mut chance: BTreeMap<u32, f64> = BTreeMap::new();
    for (index, &count) in pity.iter().enumerate() {
        if index == 0 {
            continue;
        }
        // countEachPity[j] = players who were at pity j+1 when they pulled.
        let players = cep.get(index - 1).copied().unwrap_or(0);
        let value = if players > 0 {
            count as f64 / players as f64
        } else if total_pulls > 0 {
            count as f64 / total_pulls as f64
        } else {
            continue; // no denominator anywhere: omit the roll, as the reference does
        };
        chance.insert(index as u32, value);
    }

    let total_pulls_5 = if total_pulls > 0 {
        total_pulls
    } else {
        response.total.as_ref().map_or(0, |total| total.legendary)
    };
    let (count_win_5, count_lose_5) = calculate_genshin_win_loss(&response.list);

    Ok(BannerStats {
        game: Game::Genshin,
        banner_id: trimmed.to_string(),
        total_pulls_5,
        users: response.total.as_ref().map_or(0, |total| total.users),
        count_win_5,
        count_lose_5,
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
    use crate::model::{BannerType, detect_lucky_peaks};

    const CHARACTER_SAMPLE: &str = include_str!("../../tests/fixtures/genshin_300110.json");
    const WEAPON_SAMPLE: &str = include_str!("../../tests/fixtures/genshin_400109.json");

    #[test]
    fn url_format() {
        assert_eq!(url("300110"), "https://api.paimon.moe/wish?banner=300110");
    }

    #[test]
    fn character_banner_character_indexing() {
        let stats = parse("300110", CHARACTER_SAMPLE).expect("sample parses");
        assert_eq!(stats.game, Game::Genshin);
        assert_eq!(stats.total_pulls_5, 105978);
        assert_eq!(stats.users, 42685);
        assert_eq!(stats.count_win_5, 568751);
        assert_eq!(stats.count_lose_5, 30291);
        // rolls 1..=100 (index 0 skipped)
        assert_eq!(stats.pulls.len(), 100);
        assert_eq!(stats.pulls.first_key_value(), Some((&1, &731)));
        assert_eq!(stats.pulls.get(&2), Some(&663));
        // conditional chance: pity[roll] / countEachPity[roll - 1]
        assert!(
            (stats.chance.get(&1).copied().unwrap_or(0.0) - 0.007065669160432253).abs() < 1e-15
        );
        assert!(
            (stats.chance.get(&2).copied().unwrap_or(0.0) - 0.006523471707024294).abs() < 1e-15
        );
        assert_eq!(stats.median_roll(), 76);
        assert!((stats.soft_pity_rate() - 51.112495046141646).abs() < 1e-9);
        assert_eq!(stats.win_rate(), Some(95));
        let window = stats.pity_window();
        assert_eq!(window.banner_type, BannerType::Character);
        assert_eq!((window.soft_pity_start, window.hard_pity), (75, 90));
    }

    #[test]
    fn weapon_banner_shares_character_indexing() {
        let stats = parse("400109", WEAPON_SAMPLE).expect("sample parses");
        assert_eq!(stats.total_pulls_5, 40063);
        assert_eq!(stats.users, 29078);
        assert_eq!(stats.count_win_5, 259402);
        assert_eq!(stats.count_lose_5, 5670);
        // Rolls 1..=100: the leading empty bin (pity[0] == 0) is dropped,
        // exactly like character banners.
        assert_eq!(stats.pulls.len(), 100);
        assert_eq!(stats.pulls.first_key_value(), Some((&1, &302)));
        assert_eq!(stats.pulls.get(&2), Some(&316));
        // chance[roll] = pity[roll] / countEachPity[roll - 1]; the old
        // weapon offset (cep[roll]) produced values above 100% here.
        assert!(
            (stats.chance.get(&1).copied().unwrap_or(0.0) - 0.007592708988057825).abs() < 1e-15
        );
        assert!(
            (stats.chance.get(&2).copied().unwrap_or(0.0) - 0.008139714594817372).abs() < 1e-15
        );
        // Regression: a conditional probability above 100% is impossible.
        assert!(stats.chance.values().all(|c| (0.0..=1.0).contains(c)));
        assert_eq!(stats.median_roll(), 64);
        assert!((stats.soft_pity_rate() - 0.012480343459051992).abs() < 1e-12);
        assert_eq!(stats.win_rate(), Some(98));
        let window = stats.pity_window();
        assert_eq!(window.banner_type, BannerType::Weapon);
        assert_eq!((window.soft_pity_start, window.hard_pity), (63, 80));
    }

    #[test]
    fn character_chances_never_exceed_100_percent() {
        let stats = parse("300110", CHARACTER_SAMPLE).expect("sample parses");
        assert!(stats.chance.values().all(|c| (0.0..=1.0).contains(c)));
    }

    #[test]
    fn lucky_peaks_match_reference_algorithm() {
        // Computed by porting detectLuckyPeaks over both samples.
        let character = parse("300110", CHARACTER_SAMPLE).expect("parses");
        let rolls: Vec<u32> = detect_lucky_peaks(&character)
            .iter()
            .map(|p| p.roll)
            .collect();
        assert_eq!(rolls, vec![8, 34, 74, 89]);

        let weapon = parse("400109", WEAPON_SAMPLE).expect("parses");
        let rolls: Vec<u32> = detect_lucky_peaks(&weapon).iter().map(|p| p.roll).collect();
        assert_eq!(rolls, vec![10, 22, 36, 60, 74]);
    }

    #[test]
    fn summary_strings() {
        let character = parse("300110", CHARACTER_SAMPLE).expect("parses");
        let text = format::summary(&character, Symbols { star: "*" });
        assert!(text.contains("Warp Analyzer — Genshin #300110"), "{text}");
        assert!(text.contains("Total 5*: 105978   Users: 42685"), "{text}");
        assert!(text.contains("50/50 win rate: 95%"), "{text}");
        assert!(text.contains("Median roll: 76"), "{text}");
        // Peaks below cutoff 75: 8, 34 -> digits.
        assert!(text.contains("Shortcut: 8 4"), "{text}");

        let weapon = parse("400109", WEAPON_SAMPLE).expect("parses");
        let text = format::summary(&weapon, Symbols { star: "*" });
        assert!(text.contains("Warp Analyzer — Genshin #400109"), "{text}");
        assert!(text.contains("Total 5*: 40063   Users: 29078"), "{text}");
        assert!(text.contains("50/50 win rate: 98%"), "{text}");
        // Peaks below cutoff 63: 10, 22, 36, 60 -> digits.
        assert!(text.contains("Shortcut: 0 2 6 0"), "{text}");
    }

    #[test]
    fn invalid_json_is_readable_error() {
        let err = parse("300110", "not json").unwrap_err();
        assert!(err.contains("Genshin:"), "{err}");
        assert!(err.contains("invalid JSON"), "{err}");
    }
}
