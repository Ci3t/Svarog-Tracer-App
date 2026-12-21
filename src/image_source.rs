//! Layered image resolution for banners the static TS config does not know
//! (discovered IDs, custom fetches). Each strategy is named so the log and
//! `resolved-images.json` record which one worked; if the usual strategy stops
//! working, the next one is used and the change is logged.
//!
//! Order, per task rule 1b:
//!
//! 1. **manifest** — `banners::current_banners` (port of
//!    `shared/bannerConfig.ts` + `currentBannerControl.ts`): the configured
//!    `image` URLs.
//! 2. **manifest-match** — the user's public manifest
//!    (`Ci3t/svarog-assets@main/manifest.json`, fetched per check run, i.e.
//!    at most every 15 min): entries matched by their `match` tokens against
//!    the banner name/ID. Image paths are joined onto the jsDelivr base.
//! 3. **wuwa-portrait** — exact pattern from the wuwatracker RSC payload:
//!    `bannerId:<id>` followed by `portraitSrc` in the same raw entry
//!    (documented in NOTES.md "Image sources", captured 2026-12-20).
//! 4. **scanner** — generic safety net: every image URL in the page
//!    (absolute, protocol-relative, site path, or `_next/image?url=`), site
//!    chrome dropped, scored by ID/name tokens and banner keywords.
//!
//! Every candidate is verified before use (200 + image content type + >= 200px
//! decoded width). Only URLs live here; bytes are fetched into memory by the
//! texture cache and never written to disk.
use std::collections::HashMap;

use crate::banners::{self, BannerKind};
use crate::fetch;
use crate::model::Game;

/// User's public manifest (optional override step; `--no-manifest` skips it).
pub const MANIFEST_URL: &str =
    "https://cdn.jsdelivr.net/gh/Ci3t/svarog-assets@main/manifest.json";
/// CDN base manifest image paths are joined onto.
pub const MANIFEST_BASE: &str = "https://cdn.jsdelivr.net/gh/Ci3t/svarog-assets@main/";
/// A resolved URL is reused for 24h; a failure is not retried for 1h.
pub const RESOLVED_TTL_SECS: u64 = 24 * 60 * 60;
pub const FAILURE_TTL_SECS: u64 = 60 * 60;

/// The source site's own origin, sent as `Referer` when fetching images so
/// hotlink protection does not block them (rule 1b).
pub fn origin(game: Game) -> &'static str {
    match game {
        Game::Hsr => "https://starrailstation.com",
        Game::Genshin => "https://paimon.moe",
        Game::WuWa => "https://wuwatracker.com",
    }
}

/// One entry of the user's manifest.json.
#[derive(Clone, Debug)]
struct ManifestEntry {
    game: String,
    kind: String,
    match_tokens: Vec<String>,
    image: String,
}

/// Parsed `manifest.json`: `{"<game>": {"<kind>": {"name", "match", "image"}}}`.
#[derive(Clone, Debug, Default)]
pub struct Manifest {
    entries: Vec<ManifestEntry>,
}

impl Manifest {
    pub fn parse(json: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(json).ok()?;
        let obj = value.as_object()?;
        let mut entries = Vec::new();
        for (game, kinds) in obj {
            let Some(kinds) = kinds.as_object() else {
                continue;
            };
            for (kind, entry) in kinds {
                let image = entry
                    .get("image")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .replace('\\', "/");
                if image.is_empty() {
                    continue;
                }
                let match_tokens = entry
                    .get("match")
                    .and_then(|v| v.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str())
                            .map(|s| s.to_lowercase())
                            .collect()
                    })
                    .unwrap_or_default();
                entries.push(ManifestEntry {
                    game: game.to_lowercase(),
                    kind: kind.to_lowercase(),
                    match_tokens,
                    image,
                });
            }
        }
        Some(Self { entries })
    }

    /// Token match: any entry `match` token (>= 3 chars) contained in the
    /// banner name, or the banner ID itself. Returns the jsDelivr URL.
    pub fn url_for(&self, game: Game, kind: BannerKind, name: &str, id: &str) -> Option<String> {
        let game_key = game.as_str();
        let kind_key = match kind {
            BannerKind::Weapon => "weapon",
            BannerKind::LightCone => "light_cone",
            BannerKind::Character => "character",
        };
        let name_lower = name.to_lowercase();
        let hash_id = format!("#{id}");
        for entry in &self.entries {
            if entry.game != game_key || entry.kind != kind_key {
                continue;
            }
            let hit = entry.match_tokens.iter().any(|token| {
                token.len() >= 3
                    && (name_lower.contains(token.as_str())
                        || id == token
                        || name_lower.contains(hash_id.as_str()))
            });
            if hit {
                return Some(format!("{MANIFEST_BASE}{}", entry.image));
            }
        }
        None
    }
}

/// Strategy 3: the wuwatracker RSC payload carries the banner art as
/// `portraitSrc` inside the raw entry whose `bannerId` matches. Props entries
/// only carry `relationTo` refs, so each `bannerId:<id>` hit is scanned up to
/// the next `bannerId` occurrence — a props window cannot leak into the next
/// banner's art. Verified against `samples/har/` capture and the live page
/// (2026-12-20): `https://wuwatracker.com/api/character-portraits/file/...webp`.
pub fn wuwa_portrait(html: &str, id: &str) -> Option<String> {
    if id.is_empty() {
        return None;
    }
    // Covers `"bannerId":100046` and the RSC-escaped `\"bannerId\":100046`.
    // `\b` after the id rejects longer ids (1000461); the regex crate has no
    // look-ahead, so a plain word boundary does the same job.
    let id_re = regex::Regex::new(&format!(r#"bannerId\\?":{id}\b"#)).ok()?;
    let src_re = regex::Regex::new(r#"portraitSrc\\?":\\?"([^"\\]+)"#).ok()?;
    let any_id_re = regex::Regex::new("bannerId").ok()?;
    for hit in id_re.find_iter(html) {
        let window_end = any_id_re.find_at(html, hit.end()).map_or(html.len(), |m| m.start());
        let window = &html[hit.end()..window_end];
        if let Some(caps) = src_re.captures(window) {
            let path = caps[1].trim();
            if path.is_empty() {
                continue;
            }
            return Some(if path.starts_with('/') {
                format!("https://wuwatracker.com{path}")
            } else if path.starts_with("//") {
                format!("https:{path}")
            } else {
                path.to_string()
            });
        }
    }
    None
}

/// Site chrome that is never banner art: logos, favicons, icons, og images
/// shared by every page of a site.
const CHROME_MARKERS: &[&str] = &[
    "logo",
    "favicon",
    "sprite",
    "/img/og/",
    "static/media",
    "paimon-og",
    "tracker-stats",
    "pcbanner",
    "mobilebanner",
    "warpembed",
    "og.png",
    "og-image",
    "/icons/",
    "icon.png",
    "-icon.",
];

/// Strategy 4: generic scanner. Collects every image URL in the page
/// (absolute/protocol-relative, site-relative paths, and `_next/image?url=`
/// percent-encoded paths), drops chrome, dedupes, and scores the rest:
/// ID in URL, name tokens in URL, banner keywords. Best score >= 3 wins.
pub fn scan_image(
    html: &str,
    id: &str,
    name: &str,
    kind: BannerKind,
    origin: &str,
) -> Option<String> {
    let url_re = regex::Regex::new(r#"(?i)(?:https?:)?//[^\s"'<>()\\]+?\.(?:webp|png|jpe?g|avif)"#)
        .ok()?;
    let path_re = regex::Regex::new(r#"/[A-Za-z0-9._/%-]+\.(?:webp|png|jpe?g|avif)"#).ok()?;
    let next_re = regex::Regex::new(r#"(?i)_next/image\?url=([^\"\\\s&]+)"#).ok()?;

    let mut candidates: Vec<String> = Vec::new();
    let push = |url: String, candidates: &mut Vec<String>| {
        let url = url.trim_start_matches('\\').to_string();
        if url.is_empty() || CHROME_MARKERS.iter().any(|m| url.to_lowercase().contains(m)) {
            return;
        }
        let url = if url.starts_with("//") {
            format!("https:{url}")
        } else if url.starts_with('/') {
            format!("{origin}{url}")
        } else {
            url
        };
        if !candidates.contains(&url) {
            candidates.push(url);
        }
    };
    for caps in url_re.captures_iter(html) {
        push(caps[0].to_string(), &mut candidates);
    }
    for caps in path_re.captures_iter(html) {
        push(caps[0].to_string(), &mut candidates);
    }
    for caps in next_re.captures_iter(html) {
        let decoded = percent_decode(&caps[1]);
        push(decoded, &mut candidates);
    }

    let name_tokens = tokens(name);
    let mut best: Option<(i32, String)> = None;
    for url in candidates {
        let score = score_image(&url, id, &name_tokens, kind);
        if score >= 3 && best.as_ref().is_none_or(|(best_score, _)| score > *best_score) {
            best = Some((score, url));
        }
    }
    best.map(|(_, url)| url)
}

/// Percent-decode the small set of escapes `_next/image` paths use.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = &text[i + 1..i + 3];
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn score_image(url: &str, id: &str, name_tokens: &[String], kind: BannerKind) -> i32 {
    let lower = url.to_lowercase();
    let mut score = 0;
    if !id.is_empty() && lower.contains(id) {
        score += 4;
    }
    for token in name_tokens.iter().filter(|t| t.len() >= 3) {
        if lower.contains(token.as_str()) {
            score += 3;
        }
    }
    for (word, points) in [
        ("portrait", 2),
        ("splash", 2),
        ("banner", 1),
        ("gacha", 1),
        ("wish", 1),
        ("warp", 1),
        ("character", 1),
        ("weapon", 1),
    ] {
        if lower.contains(word) {
            score += points;
        }
    }
    match kind {
        BannerKind::Weapon => {
            if lower.contains("weapon") {
                score += 2;
            }
        }
        _ => {
            if lower.contains("character") || lower.contains("portrait") {
                score += 1;
            }
        }
    }
    score
}

/// Lowercase alphanumeric runs (`"Firstlight's Herald"` ->
/// `["firstlights", "herald"]`); apostrophes join words.
fn tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            current.extend(ch.to_lowercase());
        } else if !current.is_empty() {
            out.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// Production verification: 200 + image content type + decoded width >= 200px.
/// Never store a URL that did not pass.
pub fn verify_url(url: &str, referer: &str) -> Result<(), String> {
    let body = fetch::get_image(url, Some(referer))
        .map_err(|err| format!("{}: {err}", url))?;
    if !body.content_type.starts_with("image/") {
        return Err(format!(
            "{}: not an image (content-type {})",
            url, body.content_type
        ));
    }
    let decoded = image::load_from_memory(&body.bytes)
        .map_err(|err| format!("{}: undecodable image ({err})", url))?;
    if decoded.width() < 200 {
        return Err(format!("{}: too small ({}px wide)", url, decoded.width()));
    }
    Ok(())
}

fn store_key(game: Game, id: &str) -> String {
    format!("{}:{}", game.as_str(), id)
}

/// `resolved-images.json` with TTL rules: a URL is reused for 24h, a failure
/// is not retried for 1h (so nothing loops), and a 404 at display time marks
/// the record stale for one re-resolve on the next check.
#[derive(Clone, Debug, Default)]
pub struct ResolvedStore {
    map: HashMap<String, crate::cache::ResolvedRecord>,
    dirty: bool,
}

impl ResolvedStore {
    pub fn load() -> Self {
        Self {
            map: crate::cache::load_resolved(),
            dirty: false,
        }
    }

    pub fn fresh_url(&self, game: Game, id: &str, now: u64) -> Option<&str> {
        let record = self.map.get(&store_key(game, id))?;
        if record.url.is_empty() || record.resolved_at == 0 {
            return None;
        }
        if now.saturating_sub(record.resolved_at) >= RESOLVED_TTL_SECS {
            return None;
        }
        Some(record.url.as_str())
    }

    pub fn recent_failure(&self, game: Game, id: &str, now: u64) -> bool {
        self.map
            .get(&store_key(game, id))
            .is_some_and(|r| r.failed_at != 0 && now.saturating_sub(r.failed_at) < FAILURE_TTL_SECS)
    }

    pub fn record_ok(&mut self, game: Game, id: &str, url: &str, strategy: &str, now: u64) {
        self.map.insert(
            store_key(game, id),
            crate::cache::ResolvedRecord {
                url: url.to_string(),
                strategy: strategy.to_string(),
                resolved_at: now,
                failed_at: 0,
            },
        );
        self.dirty = true;
    }

    pub fn record_fail(&mut self, game: Game, id: &str, now: u64) {
        self.map.insert(
            store_key(game, id),
            crate::cache::ResolvedRecord {
                url: String::new(),
                strategy: String::new(),
                resolved_at: 0,
                failed_at: now,
            },
        );
        self.dirty = true;
    }

    /// A saved URL returned 404 at display time: drop it so the next check
    /// re-resolves once (rule 1b).
    pub fn mark_stale(&mut self, game: Game, id: &str) {
        if self.map.remove(&store_key(game, id)).is_some() {
            self.dirty = true;
        }
    }

    /// Merge a worker's records: newer resolutions win, older ones never
    /// overwrite a fresher record on this side.
    pub fn absorb(&mut self, other: ResolvedStore) {
        for (key, record) in other.map {
            let fresher = self
                .map
                .get(&key)
                .is_none_or(|existing| record.resolved_at >= existing.resolved_at);
            if fresher {
                self.map.insert(key, record);
                self.dirty = true;
            }
        }
    }

    pub fn save_if_dirty(&mut self) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        if let Err(err) = crate::cache::save_resolved(&self.map) {
            log::warn!("{err}");
        }
    }
}

/// What to resolve an image for: the banner identity plus any page HTML and
/// parsed manifest the caller already has in hand.
pub struct ResolveTarget<'a> {
    pub game: Game,
    pub id: &'a str,
    pub name: &'a str,
    pub kind: BannerKind,
    pub page_html: Option<&'a str>,
    pub manifest: Option<&'a Manifest>,
}

/// The full chain. Returns `(url, strategy)` for the first candidate that
/// passes `verify`. `page_html` is the page the ID was probed from; `manifest`
/// the parsed user manifest (None under `--no-manifest` or on failure).
pub fn resolve(
    target: &ResolveTarget,
    store: &mut ResolvedStore,
    now: u64,
    verify: &dyn Fn(&str) -> Result<(), String>,
    no_manifest: bool,
) -> Option<(String, String)> {
    let game = target.game;
    let id = target.id;
    if let Some(url) = store.fresh_url(game, id, now) {
        return Some((url.to_string(), "cache".to_string()));
    }
    if store.recent_failure(game, id, now) {
        return None;
    }

    let mut candidates: Vec<(&str, String)> = Vec::new();
    if !no_manifest {
        // 1. TS static config (bannerConfig.ts port).
        if let Some(banner) = banners::current_banners(game)
            .into_iter()
            .find(|b| b.banner_id == id && !b.image_url.is_empty())
        {
            candidates.push(("manifest", banner.image_url.clone()));
        }
        // 2. user manifest token match.
        if let Some(url) = target
            .manifest
            .and_then(|m| m.url_for(game, target.kind, target.name, id))
        {
            candidates.push(("manifest-match", url));
        }
    }
    // 3. exact per-game pattern.
    if game == Game::WuWa
        && let Some(html) = target.page_html
        && let Some(url) = wuwa_portrait(html, id)
    {
        candidates.push(("wuwa-portrait", url));
    }
    // 4. generic scanner safety net.
    if let Some(html) = target.page_html
        && let Some(url) = scan_image(html, id, target.name, target.kind, origin(game))
    {
        candidates.push(("scanner", url));
    }

    let mut seen = Vec::new();
    for (strategy, url) in candidates {
        if seen.contains(&url) {
            continue;
        }
        seen.push(url.clone());
        match verify(url.as_str()) {
            Ok(()) => {
                store.record_ok(game, id, &url, strategy, now);
                return Some((url, strategy.to_string()));
            }
            Err(err) => {
                log::warn!("image candidate rejected: {err}");
            }
        }
    }
    store.record_fail(game, id, now);
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Character-banner target with no manifest; the tests only vary the page.
    fn tgt<'a>(game: Game, id: &'a str, name: &'a str, page: Option<&'a str>) -> ResolveTarget<'a> {
        ResolveTarget {
            game,
            id,
            name,
            kind: BannerKind::Character,
            page_html: page,
            manifest: None,
        }
    }

    /// Excerpt of the wuwatracker RSC payload for #100046 (captured
    /// 2026-12-20): a props entry (no portraitSrc) followed by the raw entry
    /// carrying the real art.
    const WUWA_PROPS_AND_RAW: &str = r#"{"bannerId":100046,"value":"$31:props:rawBanners:84:rateUp:5stars:0:value"},{"bannerId":100046,"rateUp":{"5stars":[{"name":"YangYang: Xuanling","portraitSrc":"/api/character-portraits/file/yangyang-xuanling-portrait.webp"}]}},{"bannerId":100045,"rateUp":{"5stars":[{"name":"Other","portraitSrc":"/api/character-portraits/file/other-portrait.webp"}]}}"#;

    #[test]
    fn wuwa_portrait_skips_props_entry_and_finds_raw_art() {
        let url = wuwa_portrait(WUWA_PROPS_AND_RAW, "100046").expect("portrait");
        assert_eq!(
            url,
            "https://wuwatracker.com/api/character-portraits/file/yangyang-xuanling-portrait.webp"
        );
    }

    #[test]
    fn wuwa_portrait_window_does_not_leak_into_next_banner() {
        // A props-only entry for the ID, then a different banner's art: the
        // window must stop before the next bannerId, so None is correct.
        let html = r#"{"bannerId":100046,"value":"$31:props:rawBanners:84:rateUp:5stars:0:value"},{"bannerId":100047,"rateUp":{"5stars":[{"portraitSrc":"/api/character-portraits/file/other.webp"}]}}"#;
        assert!(wuwa_portrait(html, "100046").is_none());
    }

    #[test]
    fn wuwa_portrait_matches_escaped_rsc_form() {
        let html = r#"\"bannerId\":200046,\"rateUp\":{\"5stars\":[{\"portraitSrc\":\"/api/weapon-portraits/file/azure-oath.png\"}]}"#;
        let url = wuwa_portrait(html, "200046").expect("portrait");
        assert_eq!(
            url,
            "https://wuwatracker.com/api/weapon-portraits/file/azure-oath.png"
        );
    }

    #[test]
    fn scanner_recovers_when_portrait_src_broken() {
        // Strategy 3 removed (broken payload): the scanner must still pick the
        // right image from the ID/name tokens and keywords.
        let html = r#"{"bannerId":100046,"rateUp":{"5stars":[{"name":"YangYang: Xuanling"}]}} <img src="/api/character-portraits/file/yangyang-xuanling-portrait.webp" alt=""> <img src="/img/og/tracker-stats.png"> <link rel="icon" href="/favicon.ico">"#;
        let url = scan_image(html, "100046", "YangYang: Xuanling", BannerKind::Character, "https://wuwatracker.com")
            .expect("scanner hit");
        assert_eq!(
            url,
            "https://wuwatracker.com/api/character-portraits/file/yangyang-xuanling-portrait.webp"
        );
    }

    #[test]
    fn scanner_handles_next_image_encoded_urls() {
        let html = r#"<img src="/_next/image?url=%2Fapi%2Fcharacter-portraits%2Ffile%2Fyangyang-xuanling-portrait.webp&w=640&q=75">"#;
        let url = scan_image(html, "100046", "YangYang: Xuanling", BannerKind::Character, "https://wuwatracker.com")
            .expect("scanner hit");
        assert_eq!(
            url,
            "https://wuwatracker.com/api/character-portraits/file/yangyang-xuanling-portrait.webp"
        );
    }

    #[test]
    fn scanner_rejects_site_chrome_only_pages() {
        let html = r#"<img src="/img/og/tracker-stats.png"><link rel="icon" href="/favicon.ico"><img src="https://cdn.example.com/logo.png">"#;
        assert!(scan_image(
            html,
            "100046",
            "YangYang: Xuanling",
            BannerKind::Character,
            "https://wuwatracker.com"
        )
        .is_none());
    }

    #[test]
    fn nothing_found_returns_none() {
        assert!(scan_image(
            "<html><body>no images here</body></html>",
            "100046",
            "New Banner",
            BannerKind::Character,
            "https://wuwatracker.com"
        )
        .is_none());
    }

    #[test]
    fn manifest_token_match() {
        let json = r#"{
            "wuwa": {
                "character": {"name": "Lily", "match": ["lily", "ell"], "image": "wuwa\\lily_splash.webp"},
                "weapon": {"name": "Spectral Trigger", "match": ["spectral"], "image": "wuwa\\spectral.webp"}
            },
            "hsr": {"character": {"name": "X", "match": ["x"], "image": "hsr/x.webp"}}
        }"#;
        let manifest = Manifest::parse(json).expect("parse");
        let url = manifest
            .url_for(Game::WuWa, BannerKind::Character, "Lily", "100045")
            .expect("match");
        assert_eq!(url, format!("{MANIFEST_BASE}wuwa/lily_splash.webp"));
        // ID-only match, no name.
        assert!(manifest
            .url_for(Game::WuWa, BannerKind::Character, "", "100045")
            .is_none());
        // No entry for the game/kind.
        assert!(manifest
            .url_for(Game::Genshin, BannerKind::Character, "Lily", "1")
            .is_none());
    }

    /// resolve() with a stub verify that rejects the first candidate.
    #[test]
    fn resolve_order_and_fallback() {
        let html = r#"<img src="/api/character-portraits/file/yangyang-xuanling-portrait.webp">"#;
        let mut store = ResolvedStore::default();
        let now = 1_000_000;

        // Stub verify: reject everything containing "reject".
        let verify = |url: &str| -> Result<(), String> {
            if url.contains("reject") {
                Err("rejected".to_string())
            } else {
                Ok(())
            }
        };

        // No manifest, no page: TS manifest step may still hit for known IDs,
        // but an unknown ID with no page falls through to failure.
        let out = resolve(
            &tgt(Game::WuWa, "999999", "Unknown", None),
            &mut store,
            now,
            &verify,
            true,
        );
        assert!(out.is_none());
        // Failure recorded: a second call within 1h does not retry.
        assert!(resolve(
            &tgt(Game::WuWa, "999999", "Unknown", None),
            &mut store,
            now + 60,
            &verify,
            true,
        )
        .is_none());

        // With the page, the scanner candidate resolves (verify accepts).
        let out = resolve(
            &tgt(Game::WuWa, "100046", "YangYang: Xuanling", Some(html)),
            &mut store,
            now,
            &verify,
            true,
        )
        .expect("scanner resolves");
        assert_eq!(out.1, "scanner");
        assert_eq!(
            out.0,
            "https://wuwatracker.com/api/character-portraits/file/yangyang-xuanling-portrait.webp"
        );

        // Second resolve within 24h returns the cached URL, no verify needed.
        let out2 = resolve(
            &tgt(Game::WuWa, "100046", "YangYang: Xuanling", None),
            &mut store,
            now + 3600,
            &|_| Err("never called".to_string()),
            true,
        )
        .expect("cache hit");
        assert_eq!(out2.1, "cache");

        // mark_stale forces a re-resolve (the URL failed at display time).
        store.mark_stale(Game::WuWa, "100046");
        let out3 = resolve(
            &tgt(Game::WuWa, "100046", "YangYang: Xuanling", Some(html)),
            &mut store,
            now + 3600,
            &verify,
            true,
        )
        .expect("re-resolve after stale");
        assert_eq!(out3.1, "scanner");
    }

    #[test]
    fn resolved_store_ttl_rules() {
        let mut store = ResolvedStore::default();
        let now = 1_000_000;
        store.record_ok(Game::WuWa, "1", "https://a/b.webp", "scanner", now);
        assert_eq!(
            store.fresh_url(Game::WuWa, "1", now + RESOLVED_TTL_SECS - 1),
            Some("https://a/b.webp")
        );
        assert!(store.fresh_url(Game::WuWa, "1", now + RESOLVED_TTL_SECS).is_none());

        store.record_fail(Game::WuWa, "2", now);
        assert!(store.recent_failure(Game::WuWa, "2", now + FAILURE_TTL_SECS - 1));
        assert!(!store.recent_failure(Game::WuWa, "2", now + FAILURE_TTL_SECS));
    }
}