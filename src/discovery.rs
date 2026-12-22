//! "Check for new banners" (task A): the saved banner list per game is
//! seeded from the static TS config (`banners.rs`), then extended by
//! discovering what the source says is current. HSR has a real banner list
//! (`warp_config`, server/_services/hsr/banners.ts) which is preferred over
//! probing; WuWa/Genshin are probed forward from the highest known ID of
//! each series, one request at a time, stopping at the first miss. Only IDs
//! that exist AND parse are accepted — nothing is invented.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use crate::banners::{self, BannerKind};
use crate::config::{self, SeriesRule};
use crate::fetch;
use crate::image_source::{self, ResolvedStore};
use crate::model::{BannerStats, Game};

/// One saved banner: ID, display name, family, and the image URL. Only the
/// URL is kept here — bytes live in memory (texture cache), never on disk.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Entry {
    pub id: String,
    pub name: String,
    pub kind: BannerKind,
    pub image_url: String,
    /// Session-only "New" tag: set when discovery finds the entry, never
    /// persisted (`serde(skip)`), so the tag shows for the session it was
    /// found in.
    #[serde(skip, default)]
    pub is_new: bool,
    /// Session-only: set when this entry re-resolved an existing entry's
    /// image URL after the saved one went stale (404 at display time or
    /// older than 24h). The caller updates the saved entry instead of
    /// merging it as new.
    #[serde(skip, default)]
    pub re_resolved: bool,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct SavedList {
    /// Unix seconds of the last successful save; 0 = seeded, never saved.
    pub updated_at: u64,
    pub entries: Vec<Entry>,
}

impl SavedList {
    pub fn load(path: &Path) -> Option<SavedList> {
        let raw = fs::read_to_string(path).ok()?;
        let mut list: SavedList = serde_json::from_str(&raw).ok()?;
        // Lists saved before the chrome-title probe fix carry entries named
        // "Global Statistics" that are not banners at all: drop them on load;
        // the next check re-probes and names real pages correctly.
        list.entries.retain(|e| !crate::source::wuwa::is_chrome_title(&e.name));
        Some(list)
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let raw = serde_json::to_string(self)
            .map_err(|err| format!("cannot encode banner list: {err}"))?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("cannot create banner list dir: {err}"))?;
        }
        fs::write(path, raw).map_err(|err| format!("cannot write banner list: {err}"))
    }

    /// Seed from the static TS config: the list a fresh install starts with.
    pub fn seed(game: Game) -> SavedList {
        SavedList {
            updated_at: 0,
            entries: banners::current_banners(game)
                .into_iter()
                .map(|b| Entry {
                    id: b.banner_id,
                    name: b.name,
                    kind: b.kind,
                    image_url: b.image_url,
                    is_new: false,
                    re_resolved: false,
                })
                .collect(),
        }
    }

    pub fn has(&self, id: &str) -> bool {
        self.entries.iter().any(|e| e.id == id)
    }

    /// Highest known ID of one series (numeric tail), if any entry matches.
    /// `matches` (prefix AND length) excludes collabs: `1000001` is not a
    /// character-series ID even though it starts with `1000`.
    pub fn highest(&self, rule: &SeriesRule) -> Option<u32> {
        self.entries
            .iter()
            .filter(|e| rule.matches(&e.id))
            .filter_map(|e| rule.tail(&e.id))
            .max()
    }
}

/// Forward probe plan: for each series of the game, the first ID after the
/// highest known one. Series with no known ID are skipped. The caller probes
/// each plan entry forward and stops at the first miss per series.
pub fn probe_plan(game: Game, list: &SavedList) -> Vec<(SeriesRule, String)> {
    config::for_game(game)
        .series
        .iter()
        .filter_map(|rule| {
            list.highest(rule)
                .map(|tail| (*rule, format!("{}{}", rule.prefix, tail + 1)))
        })
        .collect()
}

/// Merge discovered entries into the saved list: keep everything known, add
/// the new ones tagged, stamp `updated_at` only when something was added
/// ("nothing new: don't touch the cache"). Returns how many were added.
pub fn merge_new(list: &mut SavedList, found: Vec<Entry>, now: u64) -> usize {
    let mut added = 0;
    for mut entry in found {
        if list.has(&entry.id) {
            continue;
        }
        entry.is_new = true;
        list.entries.push(entry);
        added += 1;
    }
    if added > 0 {
        list.updated_at = now;
    }
    added
}

/// Task rule 3: a check applies automatically. In a `latest_only` series the
/// newest ID supersedes the older ones: they leave the current row and fall
/// back to history (the sidebar's Cached list keeps them whenever a raw fetch
/// exists). Series without the flag keep every entry (HSR's concurrent
/// phases). Returns the IDs removed, newest superseded first.
pub fn prune_superseded(
    list: &mut SavedList,
    cfg: &config::GameConfig,
    now: u64,
) -> Vec<String> {
    let mut removed = Vec::new();
    for rule in cfg.series {
        if !rule.latest_only {
            continue;
        }
        let mut best = 0u32;
        let mut any = false;
        for e in &list.entries {
            if rule.matches(&e.id)
                && let Some(t) = rule.tail(&e.id)
            {
                any = true;
                best = best.max(t);
            }
        }
        if !any {
            continue;
        }
        list.entries.retain(|e| {
            if rule.matches(&e.id) && rule.tail(&e.id).is_some_and(|t| t < best) {
                removed.push(e.id.clone());
                false
            } else {
                true
            }
        });
    }
    if !removed.is_empty() {
        list.updated_at = now;
    }
    removed
}

/// Cache window for the silent periodic check (task rule 5): a second check
/// inside it shows the "latest" toast without any request.
pub const CHECK_TTL_SECS: u64 = 15 * 60;
/// The check button re-runs once a "latest" verdict ages past this (bug #1:
/// a stale cached verdict must not hide a newer banner for 15 minutes).
pub const CHECK_BYPASS_SECS: u64 = 120;
/// Backoff after a 429/403 (task rule 6).
pub const BACKOFF_SECS: u64 = 60;

/// Per-game check gate: when the last completed check ended, the saved-list
/// stamp it saw, and any 429/403 backoff deadline. Kept per game so a check
/// for one game never caches the "latest" verdict for another (bug #1: the
/// WuWa row stayed on the TS seed because the startup check for a different
/// game set the shared `last_check`).
#[derive(Default, Clone, Copy, PartialEq, Debug)]
pub struct CheckGate {
    /// Unix seconds of the last completed check, 0 = never.
    pub last_check: u64,
    /// `list_stamp` of the saved list at that check; a mismatch invalidates.
    pub stamp: u64,
    /// Unix seconds before which no request may be made (429/403 backoff).
    pub backoff_until: u64,
}

/// Fingerprint of a saved list: the app version plus the list's stamp and
/// size. Any change — banners merged, list file replaced, app upgraded —
/// produces a different stamp and invalidates the cached "latest" verdict.
pub fn list_stamp(list: &SavedList) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x100000001b3;
    let mut h = FNV_OFFSET;
    for byte in env!("CARGO_PKG_VERSION").as_bytes() {
        h = (h ^ u64::from(*byte)).wrapping_mul(FNV_PRIME);
    }
    h = (h ^ list.updated_at).wrapping_mul(FNV_PRIME);
    h = (h ^ list.entries.len() as u64).wrapping_mul(FNV_PRIME);
    h
}

/// Pure decision for the check button and the periodic check. `ttl` is the
/// cache window: 15 minutes for the silent periodic check, 2 minutes for the
/// button (bug #1). A stamp mismatch — the saved list or the app version
/// changed since the last check — always runs, so a stale "latest" verdict
/// can never survive a list change.
#[derive(PartialEq, Debug)]
pub enum CheckAction {
    /// Run the probe now.
    Run,
    /// Inside the cache window: no request, show this toast.
    Cached(String),
    /// 429/403 backoff still active: show this toast, no request.
    Paused(String),
}

pub fn check_action(now: u64, gate: &CheckGate, stamp: u64, ttl: u64) -> CheckAction {
    if now < gate.backoff_until {
        let left = gate.backoff_until - now;
        return CheckAction::Paused(format!(
            "Banner check paused after a rate limit. Try again in {left}s."
        ));
    }
    if gate.stamp != stamp {
        // Saved list or app version changed since the last check.
        return CheckAction::Run;
    }
    if gate.last_check > 0 && now.saturating_sub(gate.last_check) < ttl {
        let mins = (now - gate.last_check) / 60;
        let when = if mins == 0 {
            "just now".to_string()
        } else {
            format!("{mins}m ago")
        };
        return CheckAction::Cached(format!("You have the latest banners (checked {when})"));
    }
    CheckAction::Run
}

/// Current HSR banner IDs from the station's `warp_config` endpoint — the
/// list the TS uses (server/_services/hsr/banners.ts:64-86), preferred over
/// probing. A banner counts as current while `start_time <= now <= end_time`
/// (TS line 146). Returns `(banner_id, rateup asset id, kind)`.
pub fn hsr_current(json: &str, now: u64) -> Result<Vec<(String, u64, BannerKind)>, String> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|err| format!("warp_config is not JSON: {err}"))?;
    let banners = value
        .get("config")
        .and_then(|c| c.get("banners"))
        .and_then(|b| b.as_object())
        .ok_or("warp_config has no config.banners object")?;
    let mut out = Vec::new();
    for (id, entry) in banners {
        let start = entry.get("start_time").and_then(|t| t.as_u64()).unwrap_or(0);
        let end = entry.get("end_time").and_then(|t| t.as_u64()).unwrap_or(0);
        if start > now || now > end {
            continue;
        }
        // `31xx` regular light cones and `6001+` collab light cones; `21xx`
        // and `5001+` collab characters are characters.
        let kind = if id.starts_with('3') || id.starts_with('6') {
            BannerKind::LightCone
        } else {
            BannerKind::Character
        };
        let rateup = entry.get("rateup").and_then(|r| r.as_u64()).unwrap_or(0);
        out.push((id.clone(), rateup, kind));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

/// Kind for an ID outside any series (collabs, custom fetches): the prefix
/// shapes the TS config uses (HSR `3xx`/`6xxx` light cones, Genshin `4xx`
/// weapon, WuWa `2xxx` weapon).
pub fn kind_for_id(game: Game, id: &str) -> BannerKind {
    if let Some(rule) = config::series_of(game, id) {
        return rule.kind;
    }
    match game {
        Game::Hsr => {
            if id.starts_with('3') || id.starts_with('6') {
                BannerKind::LightCone
            } else {
                BannerKind::Character
            }
        }
        Game::Genshin => {
            if id.starts_with('4') {
                BannerKind::Weapon
            } else {
                BannerKind::Character
            }
        }
        Game::WuWa => {
            if id.starts_with('2') {
                BannerKind::Weapon
            } else {
                BannerKind::Character
            }
        }
    }
}

/// Tidy display label for a banner kind, used when the source gives no name
/// for a freshly seen ID. Never a bare "#id": the card and header append the
/// id themselves, so the label stays a clean type phrase.
pub fn fallback_label(kind: BannerKind) -> &'static str {
    match kind {
        BannerKind::Character => "Character Banner",
        BannerKind::Weapon => "Weapon Banner",
        BannerKind::LightCone => "Light Cone Banner",
    }
}

fn entry_for(id: &str, name: String, kind: BannerKind, image_url: String) -> Entry {
    Entry {
        id: id.to_string(),
        name,
        kind,
        image_url,
        is_new: false,
        re_resolved: false,
    }
}

/// Injectable dependencies for `run_check`, so the probing logic is unit
/// testable without network: `fetch` maps a URL to the page body, `parse`
/// verifies a page is a real banner (an ID that exists but does not parse is
/// a miss), and `wait` sleeps between probes (production: `thread::sleep`;
/// tests: no-op).
pub struct CheckDeps<'a> {
    pub fetch: &'a dyn Fn(&str) -> Result<String, fetch::FetchError>,
    pub parse: &'a dyn Fn(Game, &str, &str) -> Result<BannerStats, String>,
    pub wait: &'a dyn Fn(std::time::Duration),
    /// Image verification before a URL is stored (200 + image type + >= 200px
    /// decoded width). Production: `image_source::verify_url` with the
    /// source's origin as Referer; tests: a stub.
    pub verify: &'a dyn Fn(&str) -> Result<(), String>,
    /// `--no-manifest`: skip the manifest steps, scrape the sites only.
    pub no_manifest: bool,
    /// Overall budget for one check run. Every probe and re-resolve step
    /// checks it first, so a slow or black-holed network can never stretch a
    /// check into minutes of spinner (bug A: "stuck on Current banners").
    pub deadline: std::time::Instant,
}

/// One full "check for new banners" run. HSR prefers the source's own banner
/// list (`warp_config`, server/_services/hsr/banners.ts) over probing;
/// WuWa/Genshin probe forward from the highest known ID of each series, one
/// request at a time, at least 1 s apart, stopping at the first miss. Returns
/// only the NEW entries (the caller merges them), or an error string for
/// 429/403/transport failure (the caller keeps the saved list and backs off).
/// A 404 or an unparseable page is a miss, not an error: it just stops that
/// series.
pub fn run_check(
    game: Game,
    list: &SavedList,
    deps: &CheckDeps,
    store: &mut ResolvedStore,
) -> Result<Vec<Entry>, String> {
    if game == Game::Hsr {
        hsr_check(list, deps)
    } else {
        probe_check(game, list, deps, store)
    }
}

/// HSR: the station publishes the current banner list; nothing is probed.
/// New IDs get their name from StarRailRes metadata (the TS source) and
/// their portrait from the derived `hsrImage` URL — never invented.
fn hsr_check(list: &SavedList, deps: &CheckDeps) -> Result<Vec<Entry>, String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let url = format!("https://starrailstation.com/api/v1/warp_config?_t={}", now * 1000);
    let json = (deps.fetch)(&url).map_err(|err| err.to_string())?;
    let current = hsr_current(&json, now)?;
    let static_map: HashMap<String, (String, String)> = banners::current_banners(Game::Hsr)
        .into_iter()
        .map(|b| (b.banner_id, (b.name, b.image_url)))
        .collect();
    let mut found = Vec::new();
    // IDs whose name is not in the static config need a metadata lookup.
    let mut need_names: Vec<(String, BannerKind, String)> = Vec::new();
    for (id, rateup, kind) in &current {
        if list.has(id) {
            continue;
        }
        let image_url = banners::hsr_portrait(*kind, &rateup.to_string());
        match static_map.get(id) {
            Some((name, _)) => found.push(entry_for(id, name.clone(), *kind, image_url)),
            None => need_names.push((rateup.to_string(), *kind, id.clone())),
        }
    }
    if !need_names.is_empty() {
        // Fetched only when something new was found, one request per kind.
        let characters = (deps.fetch)(
            "https://raw.githubusercontent.com/Mar-7th/StarRailRes/master/index_new/en/characters.json",
        )
        .ok();
        let light_cones = (deps.fetch)(
            "https://raw.githubusercontent.com/Mar-7th/StarRailRes/master/index_new/en/light_cones.json",
        )
        .ok();
        for (asset, kind, id) in need_names {
            let meta = match kind {
                BannerKind::LightCone => light_cones.as_deref(),
                BannerKind::Character => characters.as_deref(),
                // HSR banners are character or light cone only; unreachable.
                BannerKind::Weapon => None,
            };
            let name = meta
                .and_then(|json| srr_name(json, &asset))
                // Never invent a title and never a bare "#id": a tidy type
                // label stands in until StarRailRes metadata names it.
                .unwrap_or_else(|| fallback_label(kind).to_string());
            found.push(entry_for(&id, name, kind, banners::hsr_portrait(kind, &asset)));
        }
    }
    Ok(found)
}

/// Name for a StarRailRes asset ID (`{"1204": {"name": "Jing Yuan"}, ...}`).
fn srr_name(json: &str, asset_id: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    value
        .get(asset_id)?
        .get("name")?
        .as_str()
        .map(String::from)
}

/// WuWa/Genshin: probe forward from the highest known ID of each series.
/// An ID is accepted when the page exists AND parses — even with 0 pulls
/// (the banner just started). The WuWa page carries the banner name in
/// `og:title`; Genshin's JSON has no title, so new IDs keep a tidy type
/// label (`fallback_label`), never a bare `#id`.
/// Images for unknown IDs go through the `image_source` chain (manifest,
/// RSC `portraitSrc`, generic scanner); WuWa's `og:image` is the site-wide
/// tracker image and is rejected there. Unresolved names are logged and keep
/// the placeholder. Never invented.
fn probe_check(
    game: Game,
    list: &SavedList,
    deps: &CheckDeps,
    store: &mut ResolvedStore,
) -> Result<Vec<Entry>, String> {
    let static_map: HashMap<String, (String, String, BannerKind)> = banners::current_banners(game)
        .into_iter()
        .map(|b| (b.banner_id, (b.name, b.image_url, b.kind)))
        .collect();
    // The user manifest is fetched at most once per run, only when a
    // discovered ID is not in the static config.
    let mut manifest: Option<image_source::Manifest> = None;
    let mut manifest_fetched = false;
    let mut found = Vec::new();
    let mut deadline_hit = false;
    for (rule, first) in probe_plan(game, list) {
        let mut id = first;
        // At most 3 IDs ahead of the highest known; stop at the first miss.
        for _ in 0..3 {
            // Overall budget: a slow site must not stretch the check into
            // minutes of spinner (bug A). Stop probing and skip re-resolve.
            if std::time::Instant::now() >= deps.deadline {
                deadline_hit = true;
                break;
            }
            let url = config::url(game, &id);
            let raw = match (deps.fetch)(&url) {
                Ok(raw) => raw,
                // 404: this ID does not exist; the series ends here.
                Err(fetch::FetchError::Http { code: 404, .. }) => break,
                // 429/403/transport: the whole check stops, caller backs off.
                Err(err) => return Err(err.to_string()),
            };
            // Exists AND parses: anything else is a miss. WuWa exception: the
            // site stopped server-rendering the histogram (Dec-2025), so a
            // real banner page (og:title) is accepted even without stats — the
            // card keeps the row current with name + image, and opening it
            // explains the site change. A page that is not a banner at all
            // (no og:title) is still a miss, so the series ends correctly.
            let accepted = (deps.parse)(game, &id, &raw).is_ok()
                || (game == Game::WuWa && crate::source::wuwa::og_title(&raw).is_some());
            if !accepted {
                break;
            }
            let (name, image_url) = match static_map.get(&id) {
                Some((name, image_url, _)) => (name.clone(), image_url.clone()),
                None => {
                    let lifted = if game == Game::WuWa {
                        crate::source::wuwa::og_title(&raw)
                    } else {
                        None
                    };
                    // The image lookup scores candidate URLs by the banner's
                    // own tokens: the lifted name when the page carries one,
                    // otherwise the bare ID. The saved name is never a bare
                    // "#id" (task rule): a tidy type label stands in until a
                    // real name arrives.
                    let lookup = lifted.clone().unwrap_or_else(|| format!("#{}", id));
                    let name = lifted.unwrap_or_else(|| fallback_label(rule.kind).to_string());
                    if !manifest_fetched {
                        manifest_fetched = true;
                        if !deps.no_manifest {
                            manifest = (deps.fetch)(image_source::MANIFEST_URL)
                                .ok()
                                .and_then(|json| image_source::Manifest::parse(&json));
                        }
                    }
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    match image_source::resolve(
                        &image_source::ResolveTarget {
                            game,
                            id: &id,
                            name: &lookup,
                            kind: rule.kind,
                            page_html: Some(&raw),
                            manifest: manifest.as_ref(),
                        },
                        store,
                        now,
                        deps.verify,
                        deps.no_manifest,
                    ) {
                        Some((url, strategy)) => {
                            log::info!("image strategy {strategy} for {game:?} #{id}");
                            (name, url)
                        }
                        None => {
                            log::warn!("no banner image URL for {game:?} #{id} ({name})");
                            (name, String::new())
                        }
                    }
                }
            };
            found.push(entry_for(&id, name, rule.kind, image_url));
            match rule.next(&id) {
                Some(next) => id = next,
                None => break,
            }
            // Be gentle with the IP: at least 1 s between probes.
            (deps.wait)(std::time::Duration::from_secs(1));
        }
    }
    // Re-resolve saved URLs that went stale: a 404 at display time marked the
    // record stale, or the 24h cache expired. One page fetch per entry, 1 s
    // apart, same verify rules; a changed URL comes back as `re_resolved`
    // and the caller updates the saved entry (rule 1b: re-resolve once).
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    for entry in &list.entries {
        if std::time::Instant::now() >= deps.deadline {
            deadline_hit = true;
            break;
        }
        if entry.image_url.is_empty() || static_map.contains_key(&entry.id) {
            continue;
        }
        if store.fresh_url(game, &entry.id, now).is_some()
            || store.recent_failure(game, &entry.id, now)
        {
            continue;
        }
        let raw = match (deps.fetch)(&config::url(game, &entry.id)) {
            Ok(raw) => raw,
            // Offline or blocked: keep the saved URL, try the next check.
            Err(_) => continue,
        };
        if !manifest_fetched {
            manifest_fetched = true;
            if !deps.no_manifest {
                manifest = (deps.fetch)(image_source::MANIFEST_URL)
                    .ok()
                    .and_then(|json| image_source::Manifest::parse(&json));
            }
        }
        match image_source::resolve(
            &image_source::ResolveTarget {
                game,
                id: &entry.id,
                name: &entry.name,
                kind: entry.kind,
                page_html: Some(&raw),
                manifest: manifest.as_ref(),
            },
            store,
            now,
            deps.verify,
            deps.no_manifest,
        ) {
            Some((new_url, strategy)) if new_url != entry.image_url => {
                log::info!(
                    "image source changed for {game:?} #{}: now using {strategy}",
                    entry.id
                );
                let mut updated = entry_for(&entry.id, entry.name.clone(), entry.kind, new_url);
                updated.re_resolved = true;
                found.push(updated);
            }
            _ => {}
        }
        (deps.wait)(std::time::Duration::from_secs(1));
    }
    // A deadline with nothing found is a failure, not a "latest" verdict:
    // say so honestly instead of claiming the list is current.
    if deadline_hit && found.is_empty() {
        return Err("the banner check ran out of time; try again".to_string());
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_labels_are_clean_type_phrases() {
        assert_eq!(fallback_label(BannerKind::Character), "Character Banner");
        assert_eq!(fallback_label(BannerKind::Weapon), "Weapon Banner");
        assert_eq!(fallback_label(BannerKind::LightCone), "Light Cone Banner");
    }

    fn entry(id: &str, kind: BannerKind) -> Entry {
        Entry {
            id: id.to_string(),
            name: format!("banner {id}"),
            kind,
            image_url: String::new(),
            is_new: false,
            re_resolved: false,
        }
    }

    fn wuwa_list(ids: &[&str]) -> SavedList {
        SavedList {
            updated_at: 100,
            entries: ids
                .iter()
                .map(|id| entry(id, BannerKind::Character))
                .collect(),
        }
    }

    #[test]
    fn series_rules_match_only_their_family() {
        let wuwa = config::series_of(Game::WuWa, "100046").expect("character series");
        assert_eq!(wuwa.prefix, "1000");
        assert_eq!(wuwa.kind, BannerKind::Character);
        let weapon = config::series_of(Game::WuWa, "200046").expect("weapon series");
        assert_eq!(weapon.kind, BannerKind::Weapon);
        // 7-digit collabs are never part of the +1 chain.
        assert!(config::series_of(Game::WuWa, "1000001").is_none());
        assert!(config::series_of(Game::WuWa, "1100001").is_none());
        assert!(config::series_of(Game::Hsr, "5001").is_none());
        assert!(config::series_of(Game::Hsr, "2143").is_some());
        assert!(config::series_of(Game::Genshin, "300110").is_some());
        assert!(config::series_of(Game::Genshin, "500008").is_some());
    }

    #[test]
    fn probe_plan_starts_after_the_highest_known_id() {
        let list = wuwa_list(&["100045", "200045"]);
        let plan = probe_plan(Game::WuWa, &list);
        assert_eq!(
            plan,
            vec![
                (config::series_of(Game::WuWa, "100045").copied().unwrap(), "100046".to_string()),
                (config::series_of(Game::WuWa, "200045").copied().unwrap(), "200046".to_string()),
            ]
        );
        // Collab-only list: nothing to probe from.
        let collabs = wuwa_list(&["1000001"]);
        assert!(probe_plan(Game::WuWa, &collabs).is_empty());
    }

    #[test]
    fn prune_superseded_only_touches_latest_only_series() {
        // WuWa: the newest character/weapon supersedes the older ones.
        let mut list = wuwa_list(&["100045", "100046", "200045"]);
        let removed = prune_superseded(&mut list, config::for_game(Game::WuWa), 300);
        // Only the 1000 series has two entries; the lone 200045 stays.
        assert_eq!(removed, ["100045"]);
        let mut ids: Vec<&str> = list.entries.iter().map(|e| e.id.as_str()).collect();
        ids.sort();
        assert_eq!(ids, ["100046", "200045"]);
        assert_eq!(list.updated_at, 300);
        // A single entry is never superseded; an empty series stays empty.
        let mut one = wuwa_list(&["100046"]);
        assert!(prune_superseded(&mut one, config::for_game(Game::WuWa), 300).is_empty());
        let mut collab = wuwa_list(&["1000001"]);
        assert!(prune_superseded(&mut collab, config::for_game(Game::WuWa), 300).is_empty());
        // HSR keeps concurrent phases: nothing is pruned.
        let mut hsr = SavedList {
            updated_at: 0,
            entries: vec![entry("2142", BannerKind::Character), entry("2143", BannerKind::Character)],
        };
        assert!(prune_superseded(&mut hsr, config::for_game(Game::Hsr), 300).is_empty());
        assert_eq!(hsr.entries.len(), 2);
    }

    #[test]
    fn merge_adds_one_two_and_four_new_banners() {
        // 1 new
        let mut list = wuwa_list(&["100045"]);
        let found = vec![entry("100046", BannerKind::Character)];
        assert_eq!(merge_new(&mut list, found, 200), 1);
        assert!(list.has("100046"));
        assert_eq!(list.updated_at, 200);
        // 2 new
        let found = vec![
            entry("100047", BannerKind::Character),
            entry("200046", BannerKind::Weapon),
        ];
        assert_eq!(merge_new(&mut list, found, 300), 2);
        // 4 new (a patch can add several at once)
        let found = vec![
            entry("2149", BannerKind::Character),
            entry("2150", BannerKind::Character),
            entry("3149", BannerKind::LightCone),
            entry("3150", BannerKind::LightCone),
        ];
        assert_eq!(merge_new(&mut list, found, 400), 4);
        // The seeded entry plus every accepted banner: 1 + (1 + 2 + 4).
        assert_eq!(list.entries.len(), 1 + 1 + 2 + 4);
        // Duplicates are not re-added, and an empty merge does not re-stamp.
        let before = list.updated_at;
        assert_eq!(merge_new(&mut list, vec![entry("100046", BannerKind::Character)], 500), 0);
        assert_eq!(list.updated_at, before);
    }

    #[test]
    fn merged_entries_are_tagged_new() {
        let mut list = wuwa_list(&["100045"]);
        merge_new(&mut list, vec![entry("100046", BannerKind::Character)], 200);
        assert!(list.entries.iter().find(|e| e.id == "100046").unwrap().is_new);
        assert!(!list.entries.iter().find(|e| e.id == "100045").unwrap().is_new);
    }

    /// Junk entries from the chrome-title probe bug never load back in.
    #[test]
    fn saved_list_load_drops_chrome_junk_entries() {
        let dir = std::env::temp_dir().join("svarog-tracer-tests").join("load_junk");
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("wuwa.json");
        let mut list = wuwa_list(&["100046"]);
        list.entries.push(entry("100048", BannerKind::Character));
        list.entries.last_mut().unwrap().name = "Global Statistics".to_string();
        list.save(&path).expect("save");
        let loaded = SavedList::load(&path).expect("load");
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.entries[0].id, "100046");
    }

    #[test]
    fn saved_list_round_trips_through_a_file() {
        let dir = std::env::temp_dir().join(format!(
            "svarog-discovery-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let path = dir.join("wuwa.json");
        let mut list = wuwa_list(&["100045"]);
        merge_new(&mut list, vec![entry("100046", BannerKind::Character)], 200);
        list.save(&path).expect("save");
        let loaded = SavedList::load(&path).expect("load");
        assert_eq!(loaded.updated_at, 200);
        assert_eq!(loaded.entries.len(), 2);
        // The "New" tag is session-only: it must not survive the save.
        assert!(!loaded.entries.iter().any(|e| e.is_new));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn check_action_window_backoff_and_run() {
        // Never checked: run.
        let never = CheckGate::default();
        assert_eq!(check_action(1000, &never, 7, CHECK_TTL_SECS), CheckAction::Run);
        // Inside the window: cached toast, no request.
        let gate = CheckGate {
            last_check: 1000,
            stamp: 7,
            backoff_until: 0,
        };
        let action = check_action(1000 + 60, &gate, 7, CHECK_TTL_SECS);
        assert!(matches!(action, CheckAction::Cached(_)));
        if let CheckAction::Cached(msg) = action {
            assert!(msg.contains("latest banners"), "{msg}");
        }
        // Window expired: run again.
        assert_eq!(
            check_action(1000 + CHECK_TTL_SECS, &gate, 7, CHECK_TTL_SECS),
            CheckAction::Run
        );
        // Backoff beats everything.
        let backed = CheckGate {
            backoff_until: 60,
            ..CheckGate::default()
        };
        let action = check_action(50, &backed, 7, CHECK_TTL_SECS);
        assert!(matches!(action, CheckAction::Paused(_)));
        assert_eq!(check_action(60, &backed, 7, CHECK_TTL_SECS), CheckAction::Run);
    }

    /// Bug #1: the saved list only knows 100045/200045 (the TS seed) while
    /// 100046/200046 already exist upstream. The check must probe forward
    /// and report both — the old shared `last_check` could answer "latest"
    /// without ever probing the selected game.
    #[test]
    fn regression_saved_45_with_existing_46_reports_found_2() {
        let list = wuwa_list(&["100045", "200045"]);
        // Real saved pages: 100046/200046 exist and parse; everything else
        // (including the manifest) 404s, so nothing is invented.
        let page_100046 = include_str!("../tests/fixtures/wuwa_100046.html");
        let page_200046 = include_str!("../tests/fixtures/wuwa_200046.html");
        let fetch = |url: &str| -> Result<String, fetch::FetchError> {
            if url.ends_with("/100046") {
                Ok(page_100046.to_string())
            } else if url.ends_with("/200046") {
                Ok(page_200046.to_string())
            } else {
                Err(fetch::FetchError::Http {
                    code: 404,
                    url: url.to_string(),
                })
            }
        };
        let deps = CheckDeps {
            fetch: &fetch,
            // The real parser: a page that exists must also parse to count.
            parse: &crate::source::parse,
            wait: &|_| {},
            verify: &|_| Ok(()),
            no_manifest: false,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(90),
        };
        let found = run_check(Game::WuWa, &list, &deps, &mut ResolvedStore::default())
            .expect("check ok");
        assert_eq!(found.len(), 2, "100046 and 200046 must both be found");
        assert_eq!(found[0].id, "100046");
        assert_eq!(found[0].kind, BannerKind::Character);
        assert_eq!(found[1].id, "200046");
        assert_eq!(found[1].kind, BannerKind::Weapon);
    }

    /// Bug A: the overall deadline bounds a check on a slow or black-holed
    /// network. A deadline already past means zero requests and an honest
    /// error - never a false "latest" verdict and never minutes of spinner.
    #[test]
    fn probe_deadline_stops_before_fetching() {
        let list = wuwa_list(&["100045", "200045"]);
        let fetches = std::cell::Cell::new(0);
        let fetch = |_: &str| -> Result<String, fetch::FetchError> {
            fetches.set(fetches.get() + 1);
            Err(fetch::FetchError::Http {
                code: 404,
                url: String::new(),
            })
        };
        let deps = CheckDeps {
            fetch: &fetch,
            parse: &crate::source::parse,
            wait: &|_| {},
            verify: &|_| Ok(()),
            no_manifest: false,
            deadline: std::time::Instant::now() - std::time::Duration::from_secs(1),
        };
        let err = run_check(Game::WuWa, &list, &deps, &mut ResolvedStore::default())
            .expect_err("a deadline with nothing found is a failure");
        assert!(err.contains("ran out of time"));
        assert_eq!(fetches.get(), 0, "no request may start past the deadline");
    }

    /// Bug A: when the deadline lands mid-probe, what was already found is
    /// kept (the rest retries on the next check) instead of being dropped.
    #[test]
    fn probe_deadline_keeps_what_was_found() {
        let list = wuwa_list(&["100045"]);
        let page = include_str!("../tests/fixtures/wuwa_100046.html");
        // Counts banner page probes only: the manifest fetch is a separate,
        // allowed request and must not mask a second probe.
        let pages = std::cell::Cell::new(0);
        let fetch = |url: &str| -> Result<String, fetch::FetchError> {
            if url.ends_with("/100046") {
                pages.set(pages.get() + 1);
                std::thread::sleep(std::time::Duration::from_millis(80));
                Ok(page.to_string())
            } else {
                Err(fetch::FetchError::Http {
                    code: 404,
                    url: url.to_string(),
                })
            }
        };
        let deps = CheckDeps {
            fetch: &fetch,
            parse: &crate::source::parse,
            wait: &|_| {},
            verify: &|_| Ok(()),
            no_manifest: false,
            deadline: std::time::Instant::now() + std::time::Duration::from_millis(30),
        };
        let found = run_check(Game::WuWa, &list, &deps, &mut ResolvedStore::default())
            .expect("partial results are kept");
        assert_eq!(found.len(), 1);
        assert_eq!(
            pages.get(),
            1,
            "the second probe must not start past the deadline"
        );
    }

    /// Bug #1: a list change (or app version change) invalidates the cached
    /// "latest" verdict even inside the cache window.
    #[test]
    fn stamp_mismatch_and_version_change_invalidate_the_cached_verdict() {
        let gate = CheckGate {
            last_check: 1000,
            stamp: 7,
            backoff_until: 0,
        };
        // Same stamp inside the window: cached.
        assert!(matches!(
            check_action(1000 + 60, &gate, 7, CHECK_TTL_SECS),
            CheckAction::Cached(_)
        ));
        // List changed (different stamp): run, even 1 s after the check.
        assert_eq!(
            check_action(1001, &gate, 8, CHECK_TTL_SECS),
            CheckAction::Run
        );
        // Identical lists share a stamp; any change (stamp, size) differs.
        // The app version is folded in at compile time (`env!`), so an
        // upgrade changes every stamp and invalidates persisted verdicts.
        let a = SavedList {
            updated_at: 5,
            entries: vec![entry("100045", BannerKind::Character)],
        };
        let stamp_a = list_stamp(&a);
        let b = a.clone();
        assert_eq!(stamp_a, list_stamp(&b), "identical lists share a stamp");
        let mut c = b.clone();
        c.entries.push(entry("200045", BannerKind::Weapon));
        assert_ne!(stamp_a, list_stamp(&c), "a grown list changes the stamp");
        let mut d = b.clone();
        d.updated_at = 6;
        assert_ne!(stamp_a, list_stamp(&d), "a re-stamped list changes the stamp");
    }

    #[test]
    fn hsr_current_filters_by_time_and_maps_kind() {
        // Observed warp_config shape (truncated fixture of the real payload).
        let json = r#"{
            "time": 1797652495,
            "config": {
                "banners": {
                    "2148": {"rateup": 1204, "start_time": 1797000000, "end_time": 1797969540},
                    "3148": {"rateup": 23010, "start_time": 1797000000, "end_time": 1797969540},
                    "2142": {"rateup": 1511, "start_time": 1700000000, "end_time": 1700969540},
                    "5001": {"rateup": 1014, "start_time": 1700000000, "end_time": 1797969540}
                }
            }
        }"#;
        let now = 1797652495;
        let current = hsr_current(json, now).expect("parses");
        // 2142 expired; the Fate collab 5001 is still listed as current and
        // keeps its character kind (collab light cones start at 6001).
        assert_eq!(
            current,
            vec![
                ("2148".to_string(), 1204, BannerKind::Character),
                ("3148".to_string(), 23010, BannerKind::LightCone),
                ("5001".to_string(), 1014, BannerKind::Character),
            ]
        );
    }

    fn stats(game: Game, id: &str) -> BannerStats {
        BannerStats {
            game,
            banner_id: id.to_string(),
            total_pulls_5: 0,
            users: 0,
            count_win_5: 0,
            count_lose_5: 0,
            pulls: Default::default(),
            chance: Default::default(),
            items: vec![],
            histogram_available: true,
            extra_totals: vec![],
        }
    }

    fn ok_parse(game: Game, id: &str, _raw: &str) -> Result<BannerStats, String> {
        Ok(stats(game, id))
    }

    #[test]
    fn run_check_wuwa_probes_forward_and_stops_at_first_miss() {
        let list = wuwa_list(&["100045", "200045"]);
        // 100046/200046 exist with an og:title; every other ID 404s.
        let fetch = |url: &str| -> Result<String, fetch::FetchError> {
            if url.ends_with("100046") || url.ends_with("200046") {
                let id = url.rsplit('/').next().unwrap_or("");
                Ok(format!(
                    r#"<html><head><meta property="og:title" content="Next Banner {id} | Global Statistics | WuWa Tracker"/><meta property="og:image" content="https://wuwatracker.com/img/og/tracker-stats.png"/></head></html>"#
                ))
            } else {
                Err(fetch::FetchError::Http {
                    code: 404,
                    url: url.to_string(),
                })
            }
        };
        let deps = CheckDeps {
            fetch: &fetch,
            parse: &ok_parse,
            wait: &|_| {},
            verify: &|_| Ok(()),
            no_manifest: false,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(90),
        };
        let found = run_check(Game::WuWa, &list, &deps, &mut ResolvedStore::default())
            .expect("check ok");
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].id, "100046");
        assert_eq!(found[0].kind, BannerKind::Character);
        // The name comes from og:title (up to the first " | "); the site-wide
        // og:image is NOT a banner image, so no URL is invented.
        assert_eq!(found[0].name, "Next Banner 100046");
        assert!(found[0].image_url.is_empty());
        assert_eq!(found[1].id, "200046");
        assert_eq!(found[1].kind, BannerKind::Weapon);
    }

    #[test]
    fn run_check_stops_a_series_on_an_unparseable_page() {
        let list = wuwa_list(&["100045"]);
        let fetch = |url: &str| -> Result<String, fetch::FetchError> {
            if url.ends_with("100046") {
                Ok("<html>not a banner page</html>".to_string())
            } else {
                Err(fetch::FetchError::Http {
                    code: 404,
                    url: url.to_string(),
                })
            }
        };
        // Not a banner page (no og:title) and it does not parse -> miss ->
        // series ends, nothing accepted.
        let bad_parse = |_g: Game, _id: &str, _raw: &str| Err("no data".to_string());
        let deps = CheckDeps {
            fetch: &fetch,
            parse: &bad_parse,
            wait: &|_| {},
            verify: &|_| Ok(()),
            no_manifest: false,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(90),
        };
        let found = run_check(Game::WuWa, &list, &deps, &mut ResolvedStore::default())
            .expect("check ok");
        assert!(found.is_empty());
    }

    /// Dec-2025 site update: the page exists and carries the banner og:title,
    /// but the histogram is gone, so the parser fails. The probe must still
    /// accept it (name + image keep the row current); opening the card then
    /// shows the site-change message instead of a bare parse failure.
    #[test]
    fn run_check_wuwa_accepts_banner_page_without_stats() {
        let list = wuwa_list(&["100045"]);
        let fetch = |url: &str| -> Result<String, fetch::FetchError> {
            if url.ends_with("100046") {
                Ok(
                    r#"<html><head><meta property="og:title" content="Fresh Banner 100046 | Global Statistics | WuWa Tracker"/></head></html>"#
                        .to_string(),
                )
            } else {
                Err(fetch::FetchError::Http {
                    code: 404,
                    url: url.to_string(),
                })
            }
        };
        // The real parser would fail here (no histogram in the page).
        let bad_parse = |_g: Game, _id: &str, _raw: &str| Err("no histogram".to_string());
        let deps = CheckDeps {
            fetch: &fetch,
            parse: &bad_parse,
            wait: &|_| {},
            verify: &|_| Ok(()),
            no_manifest: false,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(90),
        };
        let found = run_check(Game::WuWa, &list, &deps, &mut ResolvedStore::default())
            .expect("check ok");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "100046");
        assert_eq!(found[0].name, "Fresh Banner 100046");
    }

    #[test]
    fn run_check_rate_limit_stops_the_whole_check() {
        let list = wuwa_list(&["100045"]);
        let fetch = |url: &str| -> Result<String, fetch::FetchError> {
            Err(fetch::FetchError::Http {
                code: 429,
                url: url.to_string(),
            })
        };
        let deps = CheckDeps {
            fetch: &fetch,
            parse: &ok_parse,
            wait: &|_| {},
            verify: &|_| Ok(()),
            no_manifest: false,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(90),
        };
        let result = run_check(Game::WuWa, &list, &deps, &mut ResolvedStore::default());
        assert!(result.is_err());
        // The caller keeps the saved list untouched on error.
        assert_eq!(list.entries.len(), 1);
    }

    #[test]
    fn run_check_hsr_uses_warp_config_and_metadata_names() {
        let list = SavedList {
            updated_at: 100,
            entries: vec![entry("2148", BannerKind::Character)],
        };
        // 2148 is known; 2149 is new with rateup asset 1309.
        let json = r#"{
            "config": {
                "banners": {
                    "2148": {"rateup": 1204, "start_time": 1, "end_time": 9999999999},
                    "2149": {"rateup": 1309, "start_time": 1, "end_time": 9999999999}
                }
            }
        }"#;
        let fetch = |url: &str| -> Result<String, fetch::FetchError> {
            if url.contains("warp_config") {
                Ok(json.to_string())
            } else if url.contains("characters.json") {
                Ok(r#"{"1309": {"name": "Metadata Name"}}"#.to_string())
            } else {
                Ok("{}".to_string())
            }
        };
        let deps = CheckDeps {
            fetch: &fetch,
            // HSR never parses pages; the closure must not be needed.
            parse: &ok_parse,
            wait: &|_| {},
            verify: &|_| Ok(()),
            no_manifest: false,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(90),
        };
        let found = run_check(Game::Hsr, &list, &deps, &mut ResolvedStore::default())
            .expect("check ok");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "2149");
        assert_eq!(found[0].kind, BannerKind::Character);
        assert_eq!(found[0].name, "Metadata Name");
        assert_eq!(
            found[0].image_url,
            banners::hsr_portrait(BannerKind::Character, "1309")
        );
    }

    #[test]
    fn run_check_hsr_falls_back_to_type_label_without_metadata() {
        let list = SavedList::seed(Game::Hsr);
        let json = r#"{
            "config": {
                "banners": {
                    "9999": {"rateup": 99999, "start_time": 1, "end_time": 9999999999}
                }
            }
        }"#;
        let fetch = |url: &str| -> Result<String, fetch::FetchError> {
            if url.contains("warp_config") {
                Ok(json.to_string())
            } else {
                // Metadata unavailable: never invent a title.
                Err(fetch::FetchError::Net("offline".to_string()))
            }
        };
        let deps = CheckDeps {
            fetch: &fetch,
            parse: &ok_parse,
            wait: &|_| {},
            verify: &|_| Ok(()),
            no_manifest: false,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(90),
        };
        let found = run_check(Game::Hsr, &list, &deps, &mut ResolvedStore::default())
            .expect("check ok");
        assert_eq!(found.len(), 1);
        // Never a bare "#id": banner 9999 is a character banner (does not
        // start with 3/6), so the tidy type label stands in.
        assert_eq!(found[0].name, "Character Banner");
    }

    #[test]
    fn run_check_resolves_discovered_images_via_rsc_portrait() {
        let list = wuwa_list(&["100045"]);
        // The page carries the RSC payload with the banner's own portraitSrc;
        // the manifest has no matching entry, so the portrait strategy wins.
        let fetch = |url: &str| -> Result<String, fetch::FetchError> {
            if url.contains("manifest.json") {
                Ok("{}".to_string())
            } else if url.ends_with("100046") {
                Ok(r#"<html><head><meta property="og:title" content="Yangyang: Xuanling, Suisui, Hiyuki | Global Statistics | WuWa Tracker"/><meta property="og:image" content="https://wuwatracker.com/img/og/tracker-stats.png"/></head><body>{"bannerId\":100046,\"rateUp\":{\"5stars\":[{\"portraitSrc\":\"/api/character-portraits/file/yangyang-xuanling-portrait.webp\"}]}}</body></html>"#.to_string())
            } else {
                Err(fetch::FetchError::Http {
                    code: 404,
                    url: url.to_string(),
                })
            }
        };
        let deps = CheckDeps {
            fetch: &fetch,
            parse: &ok_parse,
            wait: &|_| {},
            verify: &|_| Ok(()),
            no_manifest: false,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(90),
        };
        let mut store = ResolvedStore::default();
        let found = run_check(Game::WuWa, &list, &deps, &mut store).expect("check ok");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "Yangyang: Xuanling, Suisui, Hiyuki");
        assert_eq!(
            found[0].image_url,
            "https://wuwatracker.com/api/character-portraits/file/yangyang-xuanling-portrait.webp"
        );
        // The resolved URL is recorded for the 24h TTL.
        assert!(store.fresh_url(Game::WuWa, "100046", 0).is_some());
    }

    fn now_secs() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    fn stale_list() -> SavedList {
        let mut e = entry("100046", BannerKind::Character);
        e.image_url =
            "https://wuwatracker.com/api/character-portraits/file/old-portrait.webp".to_string();
        SavedList {
            updated_at: 100,
            entries: vec![e],
        }
    }

    /// A saved URL with no fresh record (404 at display time marked it stale,
    /// or the 24h cache expired): the check re-resolves it once and reports
    /// the changed URL as `re_resolved` (rule 1b).
    #[test]
    fn run_check_reresolves_stale_saved_url() {
        let list = stale_list();
        let fetch = |url: &str| -> Result<String, fetch::FetchError> {
            if url.ends_with("100046") {
                Ok(r#"<html><body>{"bannerId\":100046,\"rateUp\":{\"5stars\":[{\"portraitSrc\":\"/api/character-portraits/file/new-portrait.webp\"}]}}</body></html>"#.to_string())
            } else {
                Err(fetch::FetchError::Http {
                    code: 404,
                    url: url.to_string(),
                })
            }
        };
        let deps = CheckDeps {
            fetch: &fetch,
            parse: &ok_parse,
            wait: &|_| {},
            verify: &|_| Ok(()),
            no_manifest: false,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(90),
        };
        let mut store = ResolvedStore::default();
        let found = run_check(Game::WuWa, &list, &deps, &mut store).expect("check ok");
        // The probe for 100047 404s (series ended); only the re-resolve hits.
        assert_eq!(found.len(), 1);
        assert!(found[0].re_resolved);
        assert_eq!(found[0].id, "100046");
        assert_eq!(
            found[0].image_url,
            "https://wuwatracker.com/api/character-portraits/file/new-portrait.webp"
        );
        // The new URL is recorded for the 24h TTL.
        assert_eq!(
            store.fresh_url(Game::WuWa, "100046", now_secs()),
            Some("https://wuwatracker.com/api/character-portraits/file/new-portrait.webp")
        );
    }

    /// A fresh URL (under 24h) or a recent failure (under 1h) is never
    /// re-resolved: no page request for the entry, nothing reported.
    #[test]
    fn run_check_skips_reresolve_when_url_fresh_or_failed() {
        let list = stale_list();
        let fetched = std::cell::RefCell::new(Vec::<String>::new());
        let fetch = |url: &str| -> Result<String, fetch::FetchError> {
            fetched.borrow_mut().push(url.to_string());
            Err(fetch::FetchError::Http {
                code: 404,
                url: url.to_string(),
            })
        };
        let deps = CheckDeps {
            fetch: &fetch,
            parse: &ok_parse,
            wait: &|_| {},
            verify: &|_| Ok(()),
            no_manifest: false,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(90),
        };
        // Fresh record: skipped.
        let mut store = ResolvedStore::default();
        let now = now_secs();
        store.record_ok(
            Game::WuWa,
            "100046",
            "https://wuwatracker.com/api/character-portraits/file/current.webp",
            "test",
            now,
        );
        let found = run_check(Game::WuWa, &list, &deps, &mut store).expect("check ok");
        assert!(found.is_empty());
        assert!(
            !fetched.borrow().iter().any(|u| u.ends_with("100046")),
            "a fresh URL must not be re-fetched"
        );
        // Recent failure: also skipped.
        fetched.borrow_mut().clear();
        let mut store = ResolvedStore::default();
        store.record_fail(Game::WuWa, "100046", now_secs());
        let found = run_check(Game::WuWa, &list, &deps, &mut store).expect("check ok");
        assert!(found.is_empty());
        assert!(
            !fetched.borrow().iter().any(|u| u.ends_with("100046")),
            "a recent failure must not be retried"
        );
    }
}