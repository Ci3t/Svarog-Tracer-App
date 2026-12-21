//! Redeem codes for Genshin and Honkai: Star Rail.
//!
//! Source: `https://hoyo-codes.seria.moe/codes?game=<genshin|hkrpg>`. The
//! response is `{"codes":[{"id","code","status","game","rewards"}]}`; only
//! entries with `status == "OK"` and a non-empty `code` are shown (sampled
//! 2026-12-21, both fixtures in `tests/fixtures/`). WuWa has no code source,
//! so `GameConfig.codes` is `None` and the strip stays hidden.
//!
//! The strip caches its last good list for 30 minutes (`codes/<game>.json`
//! in the app data folder) and refreshes in the background when it expires.
//! One request per cache window per game: no polling loops.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::model::Game;

/// One active redeem code as displayed by the strip.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct CodeEntry {
    pub code: String,
    /// Reward text as returned by the source; empty when the source has none.
    pub rewards: String,
}

/// Raw sera.moe response shape. Only the fields that exist in the samples are
/// declared; unknown fields are ignored.
#[derive(Deserialize)]
struct CodesResponse {
    codes: Vec<RawCode>,
}

#[derive(Deserialize)]
struct RawCode {
    code: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    rewards: String,
}

/// Parses the sera.moe payload: active codes only, in source order.
pub fn parse(body: &str) -> Result<Vec<CodeEntry>, String> {
    let parsed: CodesResponse =
        serde_json::from_str(body).map_err(|e| format!("codes payload: {e}"))?;
    let codes = parsed
        .codes
        .into_iter()
        .filter(|c| c.status.eq_ignore_ascii_case("ok") && !c.code.trim().is_empty())
        .map(|c| CodeEntry {
            code: c.code.trim().to_string(),
            rewards: c.rewards.trim().to_string(),
        })
        .collect();
    Ok(codes)
}

/// Fetches and parses the live code list for `game`.
pub fn fetch(api_url: &str) -> Result<Vec<CodeEntry>, String> {
    let body = crate::fetch::get(api_url).map_err(|e| e.to_string())?;
    parse(&body)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Cache file for `game` inside `base` (the app data folder).
pub fn cache_path(base: &Path, game: Game) -> PathBuf {
    base.join("codes").join(format!("{}.json", game.as_str()))
}

#[derive(Serialize, Deserialize)]
struct CachedCodes {
    fetched_at: u64,
    codes: Vec<CodeEntry>,
}

/// Loads the cached list if it is younger than `ttl_secs`.
pub fn load_cached(base: &Path, game: Game, ttl_secs: u64) -> Option<Vec<CodeEntry>> {
    let body = std::fs::read_to_string(cache_path(base, game)).ok()?;
    let cached: CachedCodes = serde_json::from_str(&body).ok()?;
    if now().saturating_sub(cached.fetched_at) >= ttl_secs {
        return None;
    }
    Some(cached.codes)
}

/// Saves `codes` with the current timestamp.
pub fn save(base: &Path, game: Game, codes: &[CodeEntry]) -> bool {
    let path = cache_path(base, game);
    if path
        .parent()
        .is_some_and(|p| std::fs::create_dir_all(p).is_err())
    {
        return false;
    }
    let cached = CachedCodes {
        fetched_at: now(),
        codes: codes.to_vec(),
    };
    std::fs::write(path, serde_json::to_string(&cached).unwrap_or_default()).is_ok()
}

/// Cache window for the code list (30 minutes per spec).
pub const TTL_SECS: u64 = 30 * 60;

/// Advances the marquee offset by `speed_px_per_s * dt`, wrapping to 0 once
/// the row end is reached. `total`/`avail` in px; when the content fits
/// (`total <= avail`) the offset stays 0.
pub fn scroll_step(offset: f32, total: f32, avail: f32, dt_secs: f32, speed: f32) -> f32 {
    let span = total - avail;
    if span <= 0.0 {
        return 0.0;
    }
    let next = offset + speed * dt_secs;
    if next >= span {
        0.0
    } else {
        next.max(0.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!(
            "{}/tests/fixtures/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap_or_default()
    }

    #[test]
    fn parses_genshin_fixture_active_codes() {
        let codes = parse(&fixture("codes_genshin.json")).unwrap_or_default();
        assert!(codes.len() >= 5, "expected several active codes");
        assert_eq!(codes[0].code, "AMONGSNEZHNAYA");
        assert_eq!(codes[0].rewards, "Mora*20000;Hero's Wit*3;Rimecurrant Ice Cream;Mint Jelly");
        assert!(codes.iter().all(|c| !c.code.is_empty()));
    }

    #[test]
    fn parses_hkrpg_fixture() {
        let codes = parse(&fixture("codes_hkrpg.json")).unwrap_or_default();
        assert!(codes.iter().any(|c| c.code == "STARRAILGIFT"));
    }

    #[test]
    fn skips_inactive_and_empty() {
        let body = r#"{"codes":[
            {"id":1,"code":"GOOD1","status":"OK","game":"genshin","rewards":"x"},
            {"id":2,"code":"EXPIRED","status":"EXPIRED","game":"genshin","rewards":"x"},
            {"id":3,"code":"   ","status":"OK","game":"genshin","rewards":"x"}
        ]}"#;
        let codes = parse(body).unwrap_or_default();
        assert_eq!(codes.len(), 1);
        assert_eq!(codes[0].code, "GOOD1");
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse("<html>403</html>").is_err());
    }

    #[test]
    fn cache_round_trip_and_ttl() {
        let dir = std::env::temp_dir().join("svarog-codes-test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let codes = vec![CodeEntry {
            code: "ABC".into(),
            rewards: "primos".into(),
        }];
        assert!(save(&dir, Game::Genshin, &codes));
        let loaded = load_cached(&dir, Game::Genshin, TTL_SECS).unwrap_or_default();
        assert_eq!(loaded, codes);
        // A zero TTL expires immediately.
        assert!(load_cached(&dir, Game::Genshin, 0).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn marquee_wraps_and_stops_when_fitting() {
        // 1000px of content in a 400px viewport, 20px/s: after 30s the
        // offset (600) has passed the 600px span and wraps to 0.
        assert_eq!(scroll_step(0.0, 1000.0, 400.0, 15.0, 20.0), 300.0);
        assert_eq!(scroll_step(590.0, 1000.0, 400.0, 1.0, 20.0), 0.0);
        // Content that fits never scrolls.
        assert_eq!(scroll_step(0.0, 300.0, 400.0, 5.0, 20.0), 0.0);
    }
}