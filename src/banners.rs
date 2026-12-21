//! Port of `shared/bannerConfig.ts` + `shared/currentBannerControl.ts`
//! (read-only reference repo `HSR_PatternRecord-ts`): how the TS finds the
//! current banners per game and derives their images.
//!
//! The TS does NOT query a live API for the banner list — it uses a static
//! patch-day config (`BANNER_CONFIG`, `cacheVersion: "2026-12-16-2"`):
//! - Genshin/WuWa entries carry explicit `image` URLs (jsdelivr
//!   `Ci3t/svarog-assets`), cache-busted with `?v=<cacheVersion>-<bannerId>`
//!   (`cacheImage`, currentBannerControl.ts:39).
//! - HSR entries carry an `assetId` (Mar-7th StarRailRes portrait ID); the
//!   image is derived (`hsrImage`, currentBannerControl.ts:57):
//!   character -> `image/character_portrait/<assetId>.png`,
//!   light cone -> `image/light_cone_portrait/<assetId>.png`. No cache-bust.
//! - `createBanner` fallback chain: configured `fallbackImage` > configured
//!   `image` > derived HSR portrait (currentBannerControl.ts:79).
//! - Display order: regular banners first, collaboration banners last
//!   (`orderCollaborationBannersLast` / `createHsrList` / `createWuWaCollabList`).

use crate::model::Game;

/// `BANNER_CONFIG.cacheVersion` — cache-busts image URLs and disk-cache keys.
pub const CACHE_VERSION: &str = "2026-12-16-2";

/// Mar-7th StarRailRes CDN base (currentBannerControl.ts:12).
const HSR_CDN_BASE: &str = "https://cdn.jsdelivr.net/gh/Mar-7th/StarRailRes@master";

#[derive(
    Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize,
)]
pub enum BannerKind {
    Character,
    Weapon,
    LightCone,
}

#[derive(Clone, Debug)]
pub struct CurrentBanner {
    pub banner_id: String,
    pub name: String,
    pub kind: BannerKind,
    pub image_url: String,
    /// `createBanner`'s fallbackImage; `None` when it equals `image_url`
    /// (TS falls back to the configured image itself, so there is nothing
    /// separate to try).
    pub fallback_image_url: Option<String>,
}

/// `cacheImage` (currentBannerControl.ts:39): append `?v=<key>` (or `&v=`).
fn cache_image(url: &str, key: &str) -> String {
    let joiner = if url.contains('?') { '&' } else { '?' };
    format!("{url}{joiner}v={key}")
}

/// Disk-cache / texture key, same shape as the TS `cacheKey`
/// (`${BANNER_CACHE_VERSION}-${bannerId}`, currentBannerControl.ts:80).
pub fn cache_key(banner_id: &str) -> String {
    format!("{CACHE_VERSION}-{banner_id}")
}

/// `hsrImage` (currentBannerControl.ts:57): portrait URL from an asset ID.
/// Public: the banner check derives portraits for newly found HSR IDs the
/// same way the static config does.
pub fn hsr_portrait(kind: BannerKind, asset_id: &str) -> String {
    let dir = match kind {
        BannerKind::LightCone => "light_cone_portrait",
        _ => "character_portrait",
    };
    format!("{HSR_CDN_BASE}/image/{dir}/{asset_id}.png")
}

fn banner(
    id: &str,
    name: &str,
    kind: BannerKind,
    image_url: String,
    fallback: Option<String>,
) -> CurrentBanner {
    let fallback_image_url = fallback.filter(|f| *f != image_url);
    CurrentBanner {
        banner_id: id.to_string(),
        name: name.to_string(),
        kind,
        image_url,
        fallback_image_url,
    }
}

/// `getCurrentGenshinDisplayList`: character, weapon, chronicle wish.
fn genshin_banners() -> Vec<CurrentBanner> {
    let base = "https://cdn.jsdelivr.net/gh/Ci3t/svarog-assets@main/genshin";
    vec![
        banner(
            "300110",
            "Anastasya / Danica",
            BannerKind::Character,
            cache_image(&format!("{base}/Anastasya_Wish.webp"), &cache_key("300110")),
            None,
        ),
        banner(
            "400109",
            "Silverdawn / Torrents of Spring",
            BannerKind::Weapon,
            cache_image(
                &format!("{base}/Anastasya_weapon_Wish.webp"),
                &cache_key("400109"),
            ),
            None,
        ),
        banner(
            "500008",
            "Varesa / Chasca / Xilonen / Mualani / Kinich",
            BannerKind::Character,
            cache_image(&format!("{base}/Varesa_Wish.webp"), &cache_key("500008")),
            None,
        ),
    ]
}

/// `createHsrList` + `getCurrentHsrDisplayList`: regular characters, regular
/// light cones, then Fate/Stay Night collab banners last.
fn hsr_banners() -> Vec<CurrentBanner> {
    let mut out = Vec::with_capacity(16);

    // characters: (bannerId, name, assetId, configured fallbackImage)
    let characters = [
        (
            "2142",
            "Aeon ★ Aha",
            "1511",
            Some(
                "https://cdn.starrailstation.com/assets/5bb97d5f5584ab1753408e6de54a9815aad1d25ad30983cb7a116483d68b13a8.webp",
            ),
        ),
        ("2148", "Jing Yuan", "1204", None),
        ("2147", "Dan Heng • Imbibitor Lunae", "1213", None),
        ("2146", "Acheron", "1308", None),
    ];
    for (id, name, asset, fallback) in characters {
        let image_url = hsr_portrait(BannerKind::Character, asset);
        let fallback = fallback
            .map(|url| cache_image(url, &cache_key(id)))
            .filter(|url| *url != image_url);
        out.push(banner(id, name, BannerKind::Character, image_url, fallback));
    }

    // light cones
    let light_cones = [
        (
            "3142",
            "Upon the First Echo of \"Aha\"",
            "23065",
            Some(
                "https://cdn.starrailstation.com/assets/78d002df77add8f1b57ec07bca869091df629644961b5862530ffa0b29e146b3.webp",
            ),
        ),
        ("3148", "Before Dawn", "23010", None),
        ("3147", "Brighter Than the Sun", "23015", None),
        ("3146", "Along the Passing Shore", "23024", None),
    ];
    for (id, name, asset, fallback) in light_cones {
        let image_url = hsr_portrait(BannerKind::LightCone, asset);
        let fallback = fallback
            .map(|url| cache_image(url, &cache_key(id)))
            .filter(|url| *url != image_url);
        out.push(banner(id, name, BannerKind::LightCone, image_url, fallback));
    }

    // Fate/Stay Night collab characters (always render after normal banners)
    let collab_characters = [
        ("5001", "Saber", "1014"),
        ("5002", "Archer", "1015"),
        ("5003", "Rin Tohsaka", "1508"),
        ("5004", "Gilgamesh", "1509"),
    ];
    for (id, name, asset) in collab_characters {
        out.push(banner(
            id,
            name,
            BannerKind::Character,
            hsr_portrait(BannerKind::Character, asset),
            None,
        ));
    }

    // Fate/Stay Night collab light cones
    let collab_light_cones = [
        ("6001", "A Thankless Coronation", "23045"),
        ("6002", "The Hell Where Ideals Burn", "23046"),
        ("6003", "Flickering Stars", "23061"),
        ("6004", "I Am As You Behold", "23062"),
    ];
    for (id, name, asset) in collab_light_cones {
        out.push(banner(
            id,
            name,
            BannerKind::LightCone,
            hsr_portrait(BannerKind::LightCone, asset),
            None,
        ));
    }

    out
}

/// `getCurrentWuWaDisplayList`: character, weapon, then collab banners last.
fn wuwa_banners() -> Vec<CurrentBanner> {
    let base = "https://cdn.jsdelivr.net/gh/Ci3t/svarog-assets@main/wuwa";
    let mut out = vec![
        banner(
            "100045",
            "Lily/Sigrika/Qiuyuan",
            BannerKind::Character,
            cache_image(&format!("{base}/Lily_Splash.webp"), &cache_key("100045")),
            None,
        ),
        banner(
            "200045",
            "Lullaby/Solsworn Ciphers/Emerald Sentence",
            BannerKind::Weapon,
            cache_image(&format!("{base}/Weapon_Lullaby.webp"), &cache_key("200045")),
            None,
        ),
    ];
    // Permanent collaboration banners (createWuWaCollabList).
    let collabs = [
        (
            "1000001",
            "Lucy / Rebecca",
            BannerKind::Character,
            "Lucy.webp",
        ),
        (
            "1100001",
            "Spectral Trigger / Skull Thrasher",
            BannerKind::Weapon,
            "Spectral_trigger.webp",
        ),
    ];
    for (id, name, kind, file) in collabs {
        out.push(banner(
            id,
            name,
            kind,
            cache_image(&format!("{base}/{file}"), &cache_key(id)),
            None,
        ));
    }
    out
}

/// The clickable card list for one game, in TS display order.
pub fn current_banners(game: Game) -> Vec<CurrentBanner> {
    match game {
        Game::Hsr => hsr_banners(),
        Game::Genshin => genshin_banners(),
        Game::WuWa => wuwa_banners(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn genshin_list_matches_config() {
        let list = current_banners(Game::Genshin);
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].banner_id, "300110");
        assert_eq!(list[0].name, "Anastasya / Danica");
        assert_eq!(list[0].kind, BannerKind::Character);
        assert_eq!(
            list[0].image_url,
            "https://cdn.jsdelivr.net/gh/Ci3t/svarog-assets@main/genshin/Anastasya_Wish.webp?v=2026-12-16-2-300110"
        );
        assert_eq!(list[1].banner_id, "400109");
        assert_eq!(list[1].kind, BannerKind::Weapon);
        // chronicle wish renders last
        assert_eq!(list[2].banner_id, "500008");
        assert!(list[2].name.contains("Varesa"));
    }

    #[test]
    fn hsr_urls_derive_from_asset_ids() {
        let list = current_banners(Game::Hsr);
        // 4 characters + 4 light cones + 4 collab characters + 4 collab LCs
        assert_eq!(list.len(), 16);

        let jing_yuan = list.iter().find(|b| b.banner_id == "2148").unwrap();
        assert_eq!(
            jing_yuan.image_url,
            "https://cdn.jsdelivr.net/gh/Mar-7th/StarRailRes@master/image/character_portrait/1204.png"
        );
        // createBanner: fallback == image -> nothing separate to try
        assert!(jing_yuan.fallback_image_url.is_none());

        let before_dawn = list.iter().find(|b| b.banner_id == "3148").unwrap();
        assert_eq!(before_dawn.kind, BannerKind::LightCone);
        assert_eq!(
            before_dawn.image_url,
            "https://cdn.jsdelivr.net/gh/Mar-7th/StarRailRes@master/image/light_cone_portrait/23010.png"
        );

        // configured fallbackImage is cache-busted and kept separate
        let aha = list.iter().find(|b| b.banner_id == "2142").unwrap();
        assert_eq!(
            aha.fallback_image_url.as_deref(),
            Some(
                "https://cdn.starrailstation.com/assets/5bb97d5f5584ab1753408e6de54a9815aad1d25ad30983cb7a116483d68b13a8.webp?v=2026-12-16-2-2142"
            )
        );

        // collab banners render after the regular ones
        assert_eq!(list[7].banner_id, "3146");
        assert_eq!(list[8].banner_id, "5001");
        assert_eq!(list[12].banner_id, "6001");
        assert_eq!(list[15].banner_id, "6004");
    }

    #[test]
    fn wuwa_list_has_collabs_last() {
        let list = current_banners(Game::WuWa);
        assert_eq!(list.len(), 4);
        assert_eq!(list[0].banner_id, "100045");
        assert_eq!(list[0].kind, BannerKind::Character);
        assert_eq!(
            list[0].image_url,
            "https://cdn.jsdelivr.net/gh/Ci3t/svarog-assets@main/wuwa/Lily_Splash.webp?v=2026-12-16-2-100045"
        );
        assert_eq!(list[1].banner_id, "200045");
        assert_eq!(list[1].kind, BannerKind::Weapon);
        assert_eq!(list[2].banner_id, "1000001");
        assert_eq!(list[3].banner_id, "1100001");
        assert_eq!(list[3].kind, BannerKind::Weapon);
        assert_eq!(
            list[3].image_url,
            "https://cdn.jsdelivr.net/gh/Ci3t/svarog-assets@main/wuwa/Spectral_trigger.webp?v=2026-12-16-2-1100001"
        );
    }

    #[test]
    fn cache_key_matches_ts_shape() {
        assert_eq!(cache_key("300110"), "2026-12-16-2-300110");
    }
}
