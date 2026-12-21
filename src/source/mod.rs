//! Per-game URL builders and parsers. Each module exposes `url(id)` and
//! `parse(id, raw) -> Result<BannerStats, String>`.

pub mod genshin;
pub mod hsr;
pub mod wuwa;

use crate::model::{BannerStats, Game};

pub fn url_for(game: Game, id: &str) -> String {
    match game {
        Game::Hsr => hsr::url(id),
        Game::Genshin => genshin::url(id),
        Game::WuWa => wuwa::url(id),
    }
}

pub fn parse(game: Game, id: &str, raw: &str) -> Result<BannerStats, String> {
    match game {
        Game::Hsr => hsr::parse(id, raw),
        Game::Genshin => genshin::parse(id, raw),
        Game::WuWa => wuwa::parse(id, raw),
    }
}

/// Parse with named-strategy bookkeeping (WuWa only today; other games have a
/// single strategy and report `None`). `strategy` names the extraction that
/// produced the result; `None` means every strategy failed. The fetch worker
/// logs strategy changes from this; the plain [`parse`] keeps the single-result
/// behaviour every other caller uses.
pub fn parse_with_strategy(
    game: Game,
    id: &str,
    raw: &str,
) -> (Result<BannerStats, String>, Option<&'static str>) {
    match game {
        Game::Hsr => (hsr::parse(id, raw), None),
        Game::Genshin => (genshin::parse(id, raw), None),
        Game::WuWa => wuwa::parse_with_strategy(id, raw),
    }
}

/// Last winning WuWa strategy of this session. `Mutex::new` is const-evaluable;
/// a poisoned lock recovers via `into_inner` (no unwrap outside tests).
static LAST_WUWA_STRATEGY: std::sync::Mutex<Option<&'static str>> = std::sync::Mutex::new(None);

/// Log strategy changes for warnings.log (NOTES.md "WuWa stats strategies"):
/// "wuwa source changed: now using <strategy>" when the winning strategy
/// differs from the last one, "wuwa: all strategies failed for #<id>" when
/// nothing produced stats. Called from the fetch worker only.
pub fn note_wuwa_strategy(strategy: Option<&'static str>, id: &str) {
    match strategy {
        Some(name) => {
            let mut last = LAST_WUWA_STRATEGY
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if *last != Some(name) {
                log::warn!("wuwa source changed: now using {name}");
                *last = Some(name);
            }
        }
        None => log::warn!("wuwa: all strategies failed for #{id}"),
    }
}

/// Best-effort display name lifted from a raw source response, for banners
/// that are not in the saved list. `None` when the source carries no name -
/// the caller then falls back to a type-based label. The WuWa tracker page
/// carries `og:title`; the HSR `warp_fetch` JSON (only `stats`/`compat_ver`)
/// and the Genshin paimon response carry no banner name, so those return
/// `None` and their known names come from the seed/manifest instead.
pub fn display_name(game: Game, raw: &str) -> Option<String> {
    match game {
        Game::WuWa => wuwa::og_title(raw),
        Game::Hsr | Game::Genshin => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_name_wuwa_lifts_og_title_and_decodes_entities() {
        let html = r#"<meta property="og:title" content="Lucilla &amp; Cartethyia | Global Statistics | WuWa Tracker">"#;
        assert_eq!(
            display_name(Game::WuWa, html).as_deref(),
            Some("Lucilla & Cartethyia")
        );
    }

    #[test]
    fn display_name_without_og_title_is_none() {
        assert_eq!(display_name(Game::WuWa, "<html><head></head></html>"), None);
    }

    #[test]
    fn display_name_hsr_and_genshin_sources_carry_no_name() {
        // HSR warp_fetch JSON only has stats/compat_ver; paimon has no banner
        // name. Both return None so the caller uses a type-based label.
        assert_eq!(display_name(Game::Hsr, r#"{"stats":[],"compat_ver":1}"#), None);
        assert_eq!(display_name(Game::Genshin, "{}"), None);
    }
}
