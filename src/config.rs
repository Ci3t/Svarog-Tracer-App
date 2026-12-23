//! Per-game constants in one table: hard pity, soft-pity ranges, chart cap
//! and source URLs. The chart and the pity windows read only from here, so a
//! new game is one new entry.
use crate::banners::BannerKind;
use crate::model::Game;

/// One banner series: the ID family probed forward during "check for new
/// banners". Collab IDs never match: `id_len` and `prefix` exclude them
/// (WuWa collabs are 7-digit `1000001`/`1100001`, HSR collabs `5001`/`6001`
/// have their own prefixes).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SeriesRule {
    /// ID prefix identifying the family (e.g. `1000` = WuWa character).
    pub prefix: &'static str,
    /// Full ID length; a longer ID with the same prefix is not this series.
    pub id_len: usize,
    pub kind: BannerKind,
    /// When a newer ID appears in this series the older ones are no longer
    /// current: they leave the row and fall back to history. HSR keeps its
    /// concurrent phases, so only WuWa's rotating series set this.
    pub latest_only: bool,
}

impl SeriesRule {
    /// Does `id` belong to this series?
    pub fn matches(&self, id: &str) -> bool {
        id.len() == self.id_len && id.starts_with(self.prefix)
    }

    /// The numeric tail after the prefix (`100046` -> `46`).
    pub fn tail(&self, id: &str) -> Option<u32> {
        id.strip_prefix(self.prefix)?.parse().ok()
    }

    /// The next ID in the series (`100046` -> `100047`).
    pub fn next(&self, id: &str) -> Option<String> {
        Some(format!("{}{}", self.prefix, self.tail(id)? + 1))
    }
}

/// Soft/hard pity bounds for one banner family.
#[derive(Clone, Copy, Debug)]
pub struct PityRange {
    pub soft_start: u32,
    pub soft_end: u32,
    pub hard: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct GameConfig {
    /// Highest hard pity across banner families.
    pub max_pity: u32,
    pub character: PityRange,
    /// Weapon / light-cone family (Genshin `400...`, WuWa `2...`, `101...`,
    /// `110...`, HSR `3...` / `6...`).
    pub weapon: PityRange,
    /// Chart x-axis cap: pity beyond it is dropped from bars, line, labels
    /// and tooltip.
    pub chart_cap: u32,
    /// Source URL template; `{id}` is replaced with the trimmed banner id.
    pub url_template: &'static str,
    /// Banner series probed forward for new banners (task A). Taken from the
    /// ID shapes in `tests/fixtures/` and the TS config, never guessed.
    pub series: &'static [SeriesRule],
    /// Exclusive weapon pairing: `(character prefix, weapon prefix, tail
    /// length)`. A character banner and its weapon banner share the tail
    /// (HSR `2148` <-> `3148`, WuWa `100046` <-> `200046`); IDs of any other
    /// shape never pair. `None` where the source gives no pairing (Genshin).
    pub pair: Option<(&'static str, &'static str, usize)>,
    /// Redeem codes source. `None` hides the codes strip (WuWa today).
    pub codes: Option<CodesSource>,
    /// Explicitly marked collaboration banner IDs, taken from source data
    /// (HSR: the TS `createHsrList` Fate collab family; WuWa:
    /// `createWuWaCollabList`), never guessed from names. Empty where the
    /// source lists no collabs (Genshin).
    pub collab_ids: &'static [&'static str],
}

/// Where a game's redeem codes come from and where [Redeem] opens.
#[derive(Clone, Copy, Debug)]
pub struct CodesSource {
    /// sera.moe endpoint; returns `{"codes":[...]}`.
    pub api_url: &'static str,
    /// Official gift page; `{code}` is replaced with the code.
    pub redeem_url: &'static str,
}

/// True when `id` is a collaboration banner of `game` per the explicit
/// `collab_ids` table (source data, never guessed from names).
pub fn is_collab(game: Game, id: &str) -> bool {
    for_game(game).collab_ids.contains(&id)
}

/// The ID paired with `id` in `game` (character <-> exclusive weapon), or
/// `None` when `id` does not match the game's pair rule.
pub fn paired_id(game: Game, id: &str) -> Option<String> {
    let (char_prefix, weapon_prefix, tail_len) = for_game(game).pair?;
    if id.len() != char_prefix.len() + tail_len {
        return None;
    }
    if let Some(tail) = id.strip_prefix(char_prefix) {
        return Some(format!("{weapon_prefix}{tail}"));
    }
    id.strip_prefix(weapon_prefix)
        .map(|tail| format!("{char_prefix}{tail}"))
}

const HSR: GameConfig = GameConfig {
    max_pity: 90,
    character: PityRange {
        soft_start: 75,
        soft_end: 90,
        hard: 90,
    },
    weapon: PityRange {
        soft_start: 65,
        soft_end: 80,
        hard: 80,
    },
    chart_cap: 90,
    url_template: "https://starrailstation.com/api/v1/warp_fetch/{id}?compare_id=0",
    // Characters `21xx`, light cones `31xx` (samples + static config). The
    // Fate collabs `5001`-`6004` are a separate family and never probed.
    series: &[
        SeriesRule {
            prefix: "21",
            id_len: 4,
            kind: BannerKind::Character,
            latest_only: false,
        },
        SeriesRule {
            prefix: "31",
            id_len: 4,
            kind: BannerKind::LightCone,
            latest_only: false,
        },
    ],
    // Characters `21xx` run next to their light cones `31xx` (samples).
    pair: Some(("21", "31", 2)),
    codes: Some(CodesSource {
        api_url: "https://hoyo-codes.seria.moe/codes?game=hkrpg",
        redeem_url: "https://hsr.hoyoverse.com/gift?code={code}",
    }),
    // Fate/Stay Night collabs: the TS `createHsrList` collab characters
    // (5001-5004) and light cones (6001-6004), ported in `banners.rs`.
    collab_ids: &["5001", "5002", "5003", "5004", "6001", "6002", "6003", "6004"],
};

const GENSHIN: GameConfig = GameConfig {
    max_pity: 90,
    character: PityRange {
        soft_start: 75,
        soft_end: 90,
        hard: 90,
    },
    weapon: PityRange {
        soft_start: 63,
        soft_end: 80,
        hard: 80,
    },
    chart_cap: 90,
    url_template: "https://api.paimon.moe/wish?banner={id}",
    // Character `3000xx`, weapon `4000xx`, chronicle `5000xx` (static config).
    series: &[
        SeriesRule {
            prefix: "30",
            id_len: 6,
            kind: BannerKind::Character,
            latest_only: false,
        },
        SeriesRule {
            prefix: "40",
            id_len: 6,
            kind: BannerKind::Weapon,
            latest_only: false,
        },
        SeriesRule {
            prefix: "50",
            id_len: 6,
            kind: BannerKind::Character,
            latest_only: false,
        },
    ],
    // paimon.moe exposes no character/weapon pairing.
    pair: None,
    codes: Some(CodesSource {
        api_url: "https://hoyo-codes.seria.moe/codes?game=genshin",
        redeem_url: "https://genshin.hoyoverse.com/en/gift?code={code}",
    }),
    // The paimon.moe banner list and the TS config carry no Genshin collabs.
    collab_ids: &[],
};

const WUWA: GameConfig = GameConfig {
    max_pity: 80,
    character: PityRange {
        soft_start: 70,
        soft_end: 80,
        hard: 80,
    },
    weapon: PityRange {
        soft_start: 63,
        soft_end: 80,
        hard: 80,
    },
    chart_cap: 80,
    url_template: "https://wuwatracker.com/tracker/stats/{id}",
    // Character `1000xx`, weapon `2000xx`, +1 per new banner. The collab
    // banners `1000001`/`1100001` are 7 digits and never match.
    series: &[
        SeriesRule {
            prefix: "1000",
            id_len: 6,
            kind: BannerKind::Character,
            latest_only: true,
        },
        SeriesRule {
            prefix: "2000",
            id_len: 6,
            kind: BannerKind::Weapon,
            latest_only: true,
        },
    ],
    // Characters `1000xx` run next to their weapons `2000xx` (samples).
    pair: Some(("1000", "2000", 2)),
    // wuwatracker exposes no redeem codes: the strip stays hidden.
    codes: None,
    // Permanent collabs from `createWuWaCollabList` (banners.rs port).
    collab_ids: &["1000001", "1100001"],
};

pub fn for_game(game: Game) -> &'static GameConfig {
    match game {
        Game::Hsr => &HSR,
        Game::Genshin => &GENSHIN,
        Game::WuWa => &WUWA,
    }
}

/// Source URL for a banner id.
pub fn url(game: Game, id: &str) -> String {
    for_game(game).url_template.replace("{id}", id.trim())
}

/// The series rule an ID belongs to (`None` for collabs and unknown shapes).
pub fn series_of(game: Game, id: &str) -> Option<&'static SeriesRule> {
    for_game(game)
        .series
        .iter()
        .find(|rule| rule.matches(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paired_id_swaps_character_and_weapon_halves() {
        assert_eq!(paired_id(Game::Hsr, "2148").as_deref(), Some("3148"));
        assert_eq!(paired_id(Game::Hsr, "3148").as_deref(), Some("2148"));
        assert_eq!(
            paired_id(Game::WuWa, "100046").as_deref(),
            Some("200046")
        );
        assert_eq!(
            paired_id(Game::WuWa, "200046").as_deref(),
            Some("100046")
        );
    }

    #[test]
    fn paired_id_rejects_other_shapes_and_pairless_games() {
        // Collabs and wrong lengths never pair.
        assert_eq!(paired_id(Game::WuWa, "1000001"), None);
        assert_eq!(paired_id(Game::Hsr, "5001"), None);
        assert_eq!(paired_id(Game::Hsr, "214"), None);
        // Genshin has no pairing rule.
        assert_eq!(paired_id(Game::Genshin, "300110"), None);
    }
}