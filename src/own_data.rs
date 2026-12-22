//! User pity tracking (feature-ownData, manual-only).
//!
//! `pity.json` in the local app-data folder stores one manual 5★ pity
//! state per `(game, pool)` — the pool is `character` or `weapon` (light
//! cones count as weapons), not per banner id, so the value survives
//! switching between banners of the same type. Only counters and one
//! boolean are stored: no tokens, no paths, and no game files are ever
//! read (the log scanner and import-URL allowlist were removed on purpose:
//! pity is typed by the user and nothing else).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::model::Game;
use crate::strategy::{Kind, Step};

thread_local! {
    /// Test-only override of the pity file location (see `use_test_dir`).
    static TEST_FILE: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// Point the pity store at a temp file for the current thread (tests only).
#[cfg(test)]
pub fn use_test_dir(name: &str) {
    let dir = std::env::temp_dir().join("svarog-tracer-tests").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    if let Err(err) = std::fs::create_dir_all(&dir) {
        panic!("cannot create test dir {dir:?}: {err}");
    }
    TEST_FILE.with(|t| *t.borrow_mut() = Some(dir.join("pity.json")));
}

fn pity_file() -> Option<PathBuf> {
    TEST_FILE.with(|t| t.borrow().clone()).or_else(|| {
        crate::cache::app_data_dir().map(|dir| dir.join("pity.json"))
    })
}

/// Per-`(game, pool)` 5★ pity state. Every field defaults so pity files
/// written by older builds (which also stored 4★ counters) still load.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct PityState {
    /// Pulls since the last 5★.
    #[serde(default)]
    pub pity_5: u32,
    /// Hard pity for the banner type (90 HSR/Genshin, 80 WuWa).
    #[serde(default = "default_hard_pity")]
    pub hard_pity_5: u32,
    /// `Some(true)` when the user knows the next 5★ is the featured one.
    #[serde(default)]
    pub guaranteed_5: Option<bool>,
    /// Epoch seconds when saved; 0 means "never saved" (shows "not set").
    #[serde(default)]
    pub updated_at: u64,
    /// `"manual"`; kept for forward compatibility.
    #[serde(default = "default_source")]
    pub source: String,
}

fn default_hard_pity() -> u32 {
    90
}

fn default_source() -> String {
    "manual".to_string()
}

impl Default for PityState {
    fn default() -> Self {
        Self {
            pity_5: 0,
            hard_pity_5: 90,
            guaranteed_5: None,
            updated_at: 0,
            source: "manual".to_string(),
        }
    }
}

/// Store key: `"<game>:<pool>"`, pool = `"character"` or `"weapon"`.
pub fn pity_key(game: Game, pool: &str) -> String {
    format!("{}:{}", game.as_str(), pool)
}

/// Pool the 5★ pity is tracked per: character banners and weapon /
/// light-cone banners each keep their own counter (bug B: per `(game,
/// pool)`, never per banner id).
pub fn pool_for(game: Game, id: &str) -> &'static str {
    use crate::banners::BannerKind;
    match crate::discovery::kind_for_id(game, id) {
        BannerKind::Character => "character",
        BannerKind::Weapon | BannerKind::LightCone => "weapon",
    }
}

fn load_map() -> BTreeMap<String, PityState> {
    let Some(path) = pity_file() else {
        return BTreeMap::new();
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return BTreeMap::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn save_map(map: &BTreeMap<String, PityState>) -> Result<(), String> {
    let Some(path) = pity_file() else {
        return Err("no app-data folder".to_string());
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let json = serde_json::to_string_pretty(map)
        .map_err(|e| format!("cannot encode pity state: {e}"))?;
    std::fs::write(&path, json).map_err(|e| format!("cannot write pity.json: {e}"))
}

pub fn get_pity(game: Game, pool: &str) -> Option<PityState> {
    load_map().get(&pity_key(game, pool)).cloned()
}

pub fn set_pity(game: Game, pool: &str, mut state: PityState) -> Result<(), String> {
    state.updated_at = now_secs();
    let mut map = load_map();
    map.insert(pity_key(game, pool), state);
    save_map(&map)
}

/// `"5★ 20/90"` — the only pity line the app shows (4★ tracking removed).
pub fn pity_line(state: &PityState) -> String {
    format!("5★ {}/{}", state.pity_5, state.hard_pity_5)
}

/// Guarantee chips, e.g. `["5★ guaranteed"]`.
pub fn guarantee_tags(state: &PityState) -> Vec<String> {
    if state.guaranteed_5 == Some(true) {
        vec!["5★ guaranteed".to_string()]
    } else {
        Vec::new()
    }
}

/// Parse the manual pity field: a plain number in `0..=(hard - 1)`. The
/// editor disables Save on any error; the message never echoes anything
/// beyond what the user typed.
pub fn parse_pity_input(text: &str, hard: u32) -> Result<u32, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("enter your 5★ pity".to_string());
    }
    let value: u32 = trimmed
        .parse()
        .map_err(|_| format!("\"{trimmed}\" is not a number"))?;
    if value >= hard {
        return Err(format!("pity must be below {hard} (hard pity)"));
    }
    Ok(value)
}

// ------------------------------------------------------------------ advisor

/// Segment label like the chips: `x10x4`, `x1x5`; plain `x10`/`x1` when the
/// count is 1.
fn seg_label(kind: Kind, count: u32) -> String {
    let base = match kind {
        Kind::X1 => "x1",
        Kind::X10 => "x10",
    };
    if count > 1 {
        format!("{base}x{count}")
    } else {
        base.to_string()
    }
}

/// Where the user sits relative to the banner's strategy steps and the exact
/// next move: two plain lines, "Now: ..." and "Then: ...".
///
/// Rules:
/// * the step containing `pity` (`from <= pity <= to`) is the current one;
/// * at a step's start, or on a ten-pull boundary of an x10 step (step start
///   and every 10 pulls after), do that step / the remaining tens now;
/// * inside a singles step: singles until its end;
/// * inside an x10 step off a boundary: singles until the next boundary
///   (capped at the step end), then x10 until the end;
/// * past the last step: singles until the 5★ (hard pity when below max);
/// * `Then` summarises the one or two segments that follow `Now`.
pub fn advisor(pity: u32, hard: u32, steps: &[Step]) -> (String, Option<String>) {
    if steps.is_empty() {
        return (
            "no strategy steps for this banner yet — pull freely and keep \
             tracking pity manually"
                .to_string(),
            None,
        );
    }
    if pity >= hard {
        return ("a 5★ is guaranteed on your next pull — pull now".to_string(), None);
    }
    let Some((idx, step)) = steps
        .iter()
        .enumerate()
        .find(|(_, s)| pity >= s.from && pity <= s.to)
    else {
        return (format!("pull singles until the 5★ (hard pity {hard})"), None);
    };
    match step.kind {
        Kind::X1 => {
            let left = step.to - pity;
            (
                format!("pull singles until {} ({left} pulls)", step.to),
                summarize(steps, idx, None),
            )
        }
        Kind::X10 => {
            let on_boundary = pity == step.from || (pity - step.from).is_multiple_of(10);
            if on_boundary {
                let tens = (step.to - pity) / 10;
                (
                    format!("{} ({}->{})", seg_label(Kind::X10, tens), pity, step.to),
                    summarize(steps, idx, None),
                )
            } else {
                let k = ((pity - step.from) / 10) + 1;
                let boundary = (step.from + 10 * k).min(step.to);
                let singles = boundary - pity;
                let rest = (boundary < step.to).then(|| {
                    format!("{} until {}", seg_label(Kind::X10, (step.to - boundary) / 10), step.to)
                });
                (
                    format!("pull singles until {boundary} ({singles} pulls)"),
                    summarize(steps, idx, rest),
                )
            }
        }
    }
}

/// "Then" line: an optional remainder segment of the current step, followed
/// by up to two full steps, joined with ", then ".
fn summarize(steps: &[Step], idx: usize, rest: Option<String>) -> Option<String> {
    let mut segs: Vec<String> = rest.into_iter().collect();
    for s in steps.iter().skip(idx + 1).take(2 - segs.len()) {
        segs.push(format!("{} until {}", seg_label(s.kind, s.count), s.to));
    }
    if segs.is_empty() {
        None
    } else {
        Some(segs.join(", then "))
    }
}

/// Age string for the pity card: "not set" until saved, then "just now",
/// "5m ago", ... (bug B: a zero timestamp must never read "20809d ago").
pub fn updated_ago(state: &PityState) -> String {
    if state.updated_at == 0 {
        return "not set".to_string();
    }
    let age = now_secs().saturating_sub(state.updated_at);
    match age {
        s if s < 60 => "just now".to_string(),
        s if s < 3600 => format!("updated {}m ago", s / 60),
        s if s < 86_400 => format!("updated {}h ago", s / 3600),
        s => format!("updated {}d ago", s / 86_400),
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(kind: Kind, from: u32, to: u32, count: u32) -> Step {
        Step { kind, from, to, count, chance: "0.00".into() }
    }

    #[test]
    fn pity_store_roundtrip_and_restart() {
        use_test_dir("pity-roundtrip");
        set_pity(Game::WuWa, "weapon", PityState { pity_5: 35, ..Default::default() }).unwrap();
        // A "restart" is just a fresh read from the file.
        let got = get_pity(Game::WuWa, "weapon").expect("stored state");
        assert_eq!((got.pity_5, got.hard_pity_5, got.guaranteed_5), (35, 90, None));
        assert!(got.updated_at > 0, "set_pity stamps updated_at");
        // Per-pool separation: the character pool of the same game is
        // untouched, and so is the same pool in another game.
        assert_eq!(get_pity(Game::WuWa, "character"), None);
        assert_eq!(get_pity(Game::Hsr, "weapon"), None);
        assert_eq!(pity_key(Game::WuWa, "weapon"), "wuwa:weapon");
    }

    #[test]
    fn guarantee_checkbox_roundtrip() {
        use_test_dir("pity-guarantee");
        set_pity(
            Game::Hsr,
            "character",
            PityState { pity_5: 10, guaranteed_5: Some(true), ..Default::default() },
        )
        .unwrap();
        let got = get_pity(Game::Hsr, "character").unwrap();
        assert_eq!(guarantee_tags(&got), vec!["5★ guaranteed"]);
        assert_eq!(pity_line(&got), "5★ 10/90");
        // Unchecking and saving clears the badge and keeps the counter.
        set_pity(
            Game::Hsr,
            "character",
            PityState { pity_5: 12, guaranteed_5: Some(false), ..Default::default() },
        )
        .unwrap();
        let got = get_pity(Game::Hsr, "character").unwrap();
        assert!(guarantee_tags(&got).is_empty());
        assert_eq!(got.pity_5, 12);
    }

    #[test]
    fn pity_input_validation() {
        assert_eq!(parse_pity_input("20", 90), Ok(20));
        assert_eq!(parse_pity_input(" 89 ", 90), Ok(89));
        assert!(parse_pity_input("90", 90).is_err(), "hard pity itself");
        assert!(parse_pity_input("91", 80).is_err());
        assert!(parse_pity_input("-1", 90).is_err());
        assert!(parse_pity_input("abc", 90).is_err());
        assert!(parse_pity_input("", 90).is_err());
    }

    #[test]
    fn updated_ago_not_set_until_saved() {
        let fresh = PityState { updated_at: 0, ..Default::default() };
        assert_eq!(updated_ago(&fresh), "not set");
        let now = PityState { updated_at: now_secs(), ..Default::default() };
        assert_eq!(updated_ago(&now), "just now");
        let old = PityState { updated_at: now_secs() - 300, ..Default::default() };
        assert_eq!(updated_ago(&old), "updated 5m ago");
    }

    #[test]
    fn pool_for_maps_kinds_to_character_or_weapon() {
        assert_eq!(pool_for(Game::WuWa, "100046"), "character");
        assert_eq!(pool_for(Game::WuWa, "200046"), "weapon");
        assert_eq!(pool_for(Game::Hsr, "2148"), "character");
        assert_eq!(pool_for(Game::Hsr, "3148"), "weapon", "light cone = weapon pool");
        assert_eq!(pool_for(Game::Genshin, "40001"), "weapon");
        assert_eq!(pool_for(Game::Genshin, "301"), "character");
    }

    /// The spec example chain: x10 0->10, x1x5 11->15, x10 15->25,
    /// x1x8 26->33, x10x4 33->73.
    fn spec_steps() -> Vec<Step> {
        vec![
            step(Kind::X10, 0, 10, 1),
            step(Kind::X1, 11, 15, 5),
            step(Kind::X10, 15, 25, 1),
            step(Kind::X1, 26, 33, 8),
            step(Kind::X10, 33, 73, 4),
        ]
    }

    #[test]
    fn advisor_p0_is_first_x10() {
        let (now, then) = advisor(0, 90, &spec_steps());
        assert_eq!(now, "x10 (0->10)");
        assert_eq!(then.as_deref(), Some("x1x5 until 15, then x10 until 25"));
    }

    #[test]
    fn advisor_p20_singles_to_block_end() {
        let (now, then) = advisor(20, 90, &spec_steps());
        assert_eq!(now, "pull singles until 25 (5 pulls)");
        assert_eq!(then.as_deref(), Some("x1x8 until 33, then x10x4 until 73"));
    }

    #[test]
    fn advisor_p35_singles_to_boundary_then_tens() {
        let (now, then) = advisor(35, 90, &spec_steps());
        assert_eq!(now, "pull singles until 43 (8 pulls)");
        assert_eq!(then.as_deref(), Some("x10x3 until 73"));
    }

    #[test]
    fn advisor_boundaries_soft_pity_and_edges() {
        let steps = spec_steps();
        // On a ten-pull boundary: straight to the remaining tens.
        let (now, _) = advisor(43, 90, &steps);
        assert_eq!(now, "x10x3 (43->73)");
        // Inside a singles step.
        let (now, then) = advisor(13, 90, &steps);
        assert_eq!(now, "pull singles until 15 (2 pulls)");
        assert_eq!(then.as_deref(), Some("x10 until 25, then x1x8 until 33"));
        // Hard pity minus 1 and soft pity: past the last block, singles to
        // the guaranteed 5★.
        let (now, then) = advisor(89, 90, &steps);
        assert_eq!(now, "pull singles until the 5★ (hard pity 90)");
        assert_eq!(then, None);
        let (now, _) = advisor(75, 90, &steps);
        assert_eq!(now, "pull singles until the 5★ (hard pity 90)");
        // Guaranteed at hard pity.
        let (now, _) = advisor(90, 90, &steps);
        assert!(now.contains("guaranteed"), "{now}");
        // No steps (WuWa partial mode).
        let (now, then) = advisor(20, 80, &[]);
        assert!(now.contains("no strategy steps"), "{now}");
        assert_eq!(then, None);
    }
}