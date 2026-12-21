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
