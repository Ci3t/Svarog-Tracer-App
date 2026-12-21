//! User pity tracking + official import-URL discovery (feature-ownData).
//!
//! Two pieces, both read-only against the user's machine:
//!
//! * `pity.json` in the local app-data folder: per-`(game, banner)` pity
//!   state the user tracks (manually, or seeded from a scan).
//! * a scanner that looks for the *official* history-import URL in known
//!   local game log/cache locations, validates it against a per-game
//!   allowlist, and redacts tokens before anything is shown, logged or
//!   copied. The URL itself stays in memory only while the import panel is
//!   open; only the redacted form reaches the UI.
//!
//! Safety: known directories only, read-only file access, no game binary is
//! patched, no ExecutionPolicy/registry/env mutation, no elevation, and no
//! remote script is ever run. Reference mechanisms (read-only): the
//! Star-Rail-Station / MadeBaruna PowerShell grabbers (Unity `Player.log`
//! -> install dir -> `webCaches/<version>/Cache/Cache_Data/data_2`, split on
//! `1/0/`, `http`+`getGachaLog` lines, NUL-terminated, newest first) and the
//! wuwatracker `import.ps1` (`Client\Saved\Logs\Client.log`, convene URL
//! regex `https://aki-gm-resources(-oversea)?\.aki-game\.(net|com)/aki/
//! gacha/index\.html#/record...`, XOR-decode for obfuscated logs: odd bytes
//! `^ 0xA5`, even bytes `^ 0xEF`).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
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

/// Per-`(game, banner)` pity state. Tokens are never stored here or
/// anywhere else: only counters and booleans.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
pub struct PityState {
    /// Pulls since the last 5★.
    pub pity_5: u32,
    /// Hard pity for the banner type (90 HSR/Genshin, 80 WuWa).
    pub hard_pity_5: u32,
    /// Pulls since the last 4★; `None` when the user does not track it.
    pub pity_4: Option<u32>,
    /// Hard pity for 4★ (10).
    pub hard_pity_4: u32,
    /// `Some(true)` when the user knows a 5★ is guaranteed.
    pub guaranteed_5: Option<bool>,
    pub guaranteed_4: Option<bool>,
    /// Epoch seconds when saved.
    pub updated_at: u64,
    /// `"manual"` or `"scan"`; never a path or token.
    pub source: String,
}

impl Default for PityState {
    fn default() -> Self {
        Self {
            pity_5: 0,
            hard_pity_5: 90,
            pity_4: None,
            hard_pity_4: 10,
            guaranteed_5: None,
            guaranteed_4: None,
            updated_at: 0,
            source: "manual".to_string(),
        }
    }
}

/// Store key: `"<game>:<banner id>"`.
pub fn pity_key(game: Game, banner_key: &str) -> String {
    format!("{}:{}", game.as_str(), banner_key)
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

pub fn get_pity(game: Game, banner_key: &str) -> Option<PityState> {
    load_map().get(&pity_key(game, banner_key)).cloned()
}

pub fn set_pity(game: Game, banner_key: &str, mut state: PityState) -> Result<(), String> {
    state.updated_at = now_secs();
    let mut map = load_map();
    map.insert(pity_key(game, banner_key), state);
    save_map(&map)
}

/// `"5★ 20/90"` and `"4★ 3/10"` (or `"4★ —"` when not tracked).
pub fn pity_line(state: &PityState) -> (String, String) {
    let five = format!("5★ {}/{}", state.pity_5, state.hard_pity_5);
    let four = match state.pity_4 {
        Some(p) => format!("4★ {}/{}", p, state.hard_pity_4),
        None => "4★ —".to_string(),
    };
    (five, four)
}

/// Guarantee chips, e.g. `["5★ guaranteed"]`.
pub fn guarantee_tags(state: &PityState) -> Vec<String> {
    let mut tags = Vec::new();
    if state.guaranteed_5 == Some(true) {
        tags.push("5★ guaranteed".to_string());
    }
    if state.guaranteed_4 == Some(true) {
        tags.push("4★ guaranteed".to_string());
    }
    tags
}

// ---------------------------------------------------------------- allowlist

/// Exact hosts + paths accepted as an import URL, per game. Anything else
/// is refused: the scanner shows the redacted form only as "not offered".
pub struct ImportRule {
    pub hosts: &'static [&'static str],
    pub paths: &'static [&'static str],
}

pub fn import_rule(game: Game) -> ImportRule {
    match game {
        // HoYoverse webview gacha-log endpoints (shared by HSR + Genshin).
        Game::Hsr | Game::Genshin => ImportRule {
            hosts: &[
                "hk4e-api-os.hoyoverse.com",
                "hk4e-api.mihoyo.com",
            ],
            paths: &[
                "/event/gacha_info/api/getGachaLog",
                "/event/gacha_info/api/getLdGachaLog",
            ],
        },
        // Kuro convene-history webview page (wuwatracker import.ps1 regex).
        Game::WuWa => ImportRule {
            hosts: &[
                "aki-gm-resources.aki-game.net",
                "aki-gm-resources.aki-game.com",
                "aki-gm-resources-oversea.aki-game.net",
                "aki-gm-resources-oversea.aki-game.com",
            ],
            paths: &["/aki/gacha/index.html"],
        },
    }
}

/// `Ok(())` when the URL is https with an allowlisted host + exact path.
/// The reason text never contains the URL or any token.
pub fn validate_import_url(game: Game, url: &str) -> Result<(), String> {
    let rule = import_rule(game);
    let Some(i) = url.find("://") else {
        return Err("not a URL".to_string());
    };
    if !url[..i].eq_ignore_ascii_case("https") {
        return Err("only https import URLs are accepted".to_string());
    }
    let rest = &url[i + 3..];
    let (authority, path_part) = match rest.find('/') {
        Some(j) => (&rest[..j], &rest[j..]),
        None => (rest, "/"),
    };
    let path = path_part.split(['?', '#']).next().unwrap_or("/");
    if !rule.hosts.iter().any(|h| h.eq_ignore_ascii_case(authority)) {
        return Err(format!("host \"{authority}\" is not in the allowlist"));
    }
    if !rule.paths.contains(&path) {
        return Err(format!("path \"{path}\" is not in the allowlist"));
    }
    Ok(())
}

/// `scheme://host/path` with query and fragment dropped: no authkey, no
/// signed params, ever reaches logs, toasts or the UI text.
pub fn redact_url(url: &str) -> String {
    let Some(i) = url.find("://") else {
        return "[unparseable url]".to_string();
    };
    let rest = &url[i + 3..];
    let cut = rest.find(['?', '#']).unwrap_or(rest.len());
    url[..i + 3 + cut].to_string()
}

// ------------------------------------------------------------------ scanner

/// One allowlist-validated import URL found in a local game file.
#[derive(Clone)]
pub struct FoundImport {
    /// Local file the URL came from (shown so the user can inspect it).
    pub path: PathBuf,
    /// Full URL, in memory only while the import panel is open.
    pub url: String,
    /// `false` when the URL failed allowlist validation (not offered).
    pub allowed: bool,
}

#[derive(Clone, Default)]
pub struct ScanReport {
    pub found: Vec<FoundImport>,
    /// Human-readable explanations when nothing usable was found.
    pub notes: Vec<String>,
}

/// Cap for one scanned file: a 64 MB read is already far beyond any real
/// `data_2`/`Client.log` and keeps a scan synchronous without stutter.
const MAX_LOG_BYTES: u64 = 64 << 20;

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn read_capped(path: &Path) -> Result<Vec<u8>, String> {
    let meta = std::fs::metadata(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if meta.len() > MAX_LOG_BYTES {
        return Err(format!("{} is too large to scan safely", path.display()));
    }
    std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))
}

/// `%USERPROFILE%\AppData\LocalLow` (Unity player logs live there).
fn locallow_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .map(|p| PathBuf::from(p).join("AppData").join("LocalLow"))
}

/// Scan the current machine for the selected game's import URL.
pub fn scan(game: Game) -> ScanReport {
    match game {
        Game::Hsr | Game::Genshin => {
            let folder = locallow_dir().map(|root| match game {
                Game::Hsr => root.join("Cognosphere").join("Star Rail"),
                _ => root.join("miHoYo").join("Genshin Impact"),
            });
            match folder {
                Some(dir) => scan_mihoyo(game, &dir),
                None => {
                    let mut report = ScanReport::default();
                    report.notes.push(
                        "No LocalLow folder found; set pity manually."
                            .to_string(),
                    );
                    report
                }
            }
        }
        Game::WuWa => scan_wuwa(&wuwa_roots()),
    }
}

/// Usual WuWa install roots (Steam/Epic/manual), probed read-only.
fn wuwa_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    for base in [
        std::env::var_os("ProgramFiles"),
        std::env::var_os("ProgramFiles(x86)"),
    ] {
        let Some(base) = base else { continue };
        let base = PathBuf::from(base);
        roots.push(base.join("Wuthering Waves"));
        roots.push(base.join("Steam").join("steamapps").join("common").join("Wuthering Waves"));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        roots.push(PathBuf::from(local).join("Wuthering Waves"));
    }
    roots
}

/// Unity player log -> install dir -> newest versioned `webCaches` folder ->
/// `Cache/Cache_Data/data_2` -> `1/0/`-split chunks, newest first.
pub fn scan_mihoyo(game: Game, game_dir: &Path) -> ScanReport {
    let mut report = ScanReport::default();
    let Some(install) = find_install_dir(game_dir) else {
        report.notes.push(format!(
            "No Unity player log under {} — is the game installed there?",
            game_dir.display()
        ));
        return report;
    };
    let Some(cache_file) = newest_data2(&install.join("webCaches")) else {
        report.notes.push(
            "No warp-history cache found. Open the Warp page in game once, \
             then scan again — or set pity manually."
                .to_string(),
        );
        return report;
    };
    let bytes = match read_capped(&cache_file) {
        Ok(b) => b,
        Err(e) => {
            report.notes.push(format!("Cannot read the warp cache: {e}"));
            return report;
        }
    };
    let text = String::from_utf8_lossy(&bytes);
    // Newest entry first: the game appends, so the last chunk wins.
    let chunks: Vec<&str> = text.split("1/0/").collect();
    for chunk in chunks.into_iter().rev() {
        let Some(pos) = chunk.find("http") else { continue };
        let candidate = &chunk[pos..];
        let end = candidate
            .find(|c: char| c == '\0' || c.is_whitespace())
            .unwrap_or(candidate.len());
        let url = &candidate[..end];
        if !(url.contains("getGachaLog") || url.contains("getLdGachaLog")) {
            continue;
        }
        let allowed = validate_import_url(game, url).is_ok();
        report.found.push(FoundImport {
            path: cache_file,
            url: url.to_string(),
            allowed,
        });
        return report;
    }
    report.notes.push(
        "No warp-history URL in the local web cache. Open the Warp page in \
         game once, then scan again — or set pity manually."
            .to_string(),
    );
    report
}

/// First `Player.log`/`Player-prev.log`/`output_log.txt` line with
/// "Loading player data from " gives the install dir (grabber-script logic).
fn find_install_dir(game_dir: &Path) -> Option<PathBuf> {
    for name in ["Player.log", "Player-prev.log", "output_log.txt"] {
        let Ok(bytes) = read_capped(&game_dir.join(name)) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines() {
            let Some(pos) = line.find("Loading player data from ") else {
                continue;
            };
            let mut p = line[pos + "Loading player data from ".len()..]
                .trim()
                .to_string();
            if let Some(idx) = p.to_lowercase().rfind("data.unity3d") {
                p.truncate(idx);
            }
            while p.ends_with('\\') || p.ends_with('/') {
                p.pop();
            }
            if p.to_lowercase().ends_with("_data") {
                p.truncate(p.len() - "_data".len());
            }
            if !p.is_empty() {
                return Some(PathBuf::from(p));
            }
        }
    }
    None
}

/// Highest `x.y.z.w` version folder under `webCaches`, its `data_2` file.
fn newest_data2(webcaches: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(webcaches).ok()?;
    let mut best: Option<(Vec<u64>, PathBuf)> = None;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        // Only dotted-quad version folders; anything else is not a cache.
        let parts: Option<Vec<u64>> = name
            .split('.')
            .map(|p| p.parse::<u64>().ok())
            .collect();
        let Some(parts) = parts else { continue };
        if parts.len() != 4 || !entry.path().is_dir() {
            continue;
        }
        let better = match &best {
            None => true,
            Some((b, _)) => parts > *b,
        };
        if better {
            best = Some((parts, entry.path()));
        }
    }
    best.map(|(_, dir)| dir.join("Cache").join("Cache_Data").join("data_2"))
}

/// WuWa: newest `Client.log` across install roots, plain first then the
/// community XOR decode (wuwatracker import.ps1); `debug.log` is plain.
pub fn scan_wuwa(roots: &[PathBuf]) -> ScanReport {
    let mut report = ScanReport::default();
    let mut candidates: Vec<(std::time::SystemTime, PathBuf, bool)> = Vec::new();
    for root in roots {
        let client = root.join("Client").join("Saved").join("Logs").join("Client.log");
        let alt = root.join("Saved").join("Logs").join("Client.log");
        let debug = root
            .join("Client")
            .join("Binaries")
            .join("Win64")
            .join("ThirdParty")
            .join("KrPcSdk_Global")
            .join("KRSDKRes")
            .join("KRSDKWebView")
            .join("debug.log");
        let ini = root
            .join("Client")
            .join("Saved")
            .join("Config")
            .join("WindowsNoEditor")
            .join("Engine.ini");
        if let Ok(bytes) = read_capped(&ini) {
            let text = String::from_utf8_lossy(&bytes);
            if text.contains("[Core.Log]")
                && (text.contains("Global=off") || text.contains("Global=none"))
            {
                report.notes.push(
                    "Game logging is disabled in Engine.ini; the import needs \
                     it on."
                        .to_string(),
                );
            }
        }
        for (path, is_client) in [(client, true), (alt, true), (debug, false)] {
            if let Ok(meta) = std::fs::metadata(&path)
                && let Ok(mtime) = meta.modified()
            {
                candidates.push((mtime, path, is_client));
            }
        }
    }
    if candidates.is_empty() {
        report.notes.push(
            "No Wuthering Waves install found in the usual places — set pity \
             manually."
                .to_string(),
        );
        return report;
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, path, is_client) in &candidates {
        let Ok(bytes) = read_capped(path) else { continue };
        let plain = String::from_utf8_lossy(&bytes).to_string();
        let urls = extract_convene_urls(&plain);
        let urls = if urls.is_empty() && *is_client {
            // Obfuscated Client.log: community XOR decode, in memory only.
            let mut decoded = bytes;
            xor_decode(&mut decoded);
            extract_convene_urls(&String::from_utf8_lossy(&decoded))
        } else {
            urls
        };
        if let Some(url) = urls.last() {
            let allowed = validate_import_url(Game::WuWa, url).is_ok();
            report.found.push(FoundImport {
                path: path.clone(),
                url: url.clone(),
                allowed,
            });
            return report;
        }
    }
    report.notes.push(
        "Client.log found but no convene URL. Open Convene History in game \
         once, then scan again — or set pity manually."
            .to_string(),
    );
    report
}

/// Every convene-history URL in `text` (wuwatracker import.ps1 pattern),
/// in file order.
fn extract_convene_urls(text: &str) -> Vec<String> {
    const MARKER: &str = "https://aki-gm-resources";
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(pos) = rest.find(MARKER) {
        let after = &rest[pos..];
        let end = after
            .find(|c: char| c.is_whitespace() || c == '"' || c == '\'')
            .unwrap_or(after.len());
        out.push(after[..end].to_string());
        rest = &rest[pos + MARKER.len()..];
    }
    out
}

/// import.ps1 `ClientLogXorDecoderV1`: odd bytes `^ 0xA5`, even `^ 0xEF`.
fn xor_decode(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        let x = *b;
        *b = x ^ if x & 1 != 0 { 0xA5 } else { 0xEF };
    }
}

// ------------------------------------------------------------------ advisor

/// One-line next move relative to the banner's strategy steps.
///
/// * no steps -> fallback line;
/// * `pity >= hard` -> guaranteed line;
/// * inside an x1 block -> singles left in the block;
/// * inside an x10 block -> singles to the next ten-pull boundary, then the
///   remaining tens (or "continue the strategy" when the block ends there).
pub fn next_move(pity: u32, hard: u32, steps: &[Step]) -> String {
    if steps.is_empty() {
        return "No strategy steps for this banner yet — pull freely and keep \
                tracking pity manually."
            .to_string();
    }
    if pity >= hard {
        return format!(
            "Pity {pity}/{hard}: a 5★ is guaranteed on your next pull — pull now."
        );
    }
    let Some(step) = steps.iter().find(|s| pity <= s.to) else {
        let last = &steps[steps.len() - 1];
        return format!(
            "Past the last calculated block (→{}); site odds apply from here \
             — pull as you prefer.",
            last.to
        );
    };
    if pity < step.from {
        return format!(
            "At {pity}/{hard}: before the first block ({range}); pull x1 \
             singles until {}, then follow the strategy.",
            step.from,
            range = step.range()
        );
    }
    match step.kind {
        Kind::X1 => {
            let left = step.to - pity;
            format!(
                "At {pity}/{hard}: inside the x1×{} block {range}; do {left} \
                 single pulls to {}, then continue the strategy from there.",
                step.count,
                step.to,
                range = step.range()
            )
        }
        Kind::X10 => {
            let span = step.to - step.from;
            if span.is_multiple_of(10) && (pity - step.from).is_multiple_of(10) {
                let tens = (step.to - pity) / 10;
                return format!(
                    "At {pity}/{hard}: on a ten-pull boundary of the x10×{} \
                     block {range}; do {tens} x10 pulls to {}.",
                    step.count,
                    step.to,
                    range = step.range()
                );
            }
            let k = ((pity - step.from) / 10) + 1;
            let next = step.from + 10 * k;
            let singles = next - pity;
            let tens = (step.to - next) / 10;
            if tens == 0 {
                format!(
                    "At {pity}/{hard}: past {}, approaching {} inside the \
                     x10 block {range}; do {singles} x1 pulls to {}, then \
                     continue the strategy from there.",
                    step.from,
                    step.to,
                    step.to,
                    range = step.range()
                )
            } else {
                format!(
                    "At {pity}/{hard}: inside the x10×{} block {range}; do \
                     {singles} x1 pulls to {next}, then {tens} x10 pulls to \
                     {}.",
                    step.count,
                    step.to,
                    range = step.range()
                )
            }
        }
    }
}

/// Age string for "updated Nm ago" notes.
pub fn updated_ago(state: &PityState) -> String {
    let now = now_secs();
    let age = now.saturating_sub(state.updated_at);
    match age {
        s if s < 60 => format!("updated {s}s ago"),
        s if s < 3600 => format!("updated {}m ago", s / 60),
        s if s < 86_400 => format!("updated {}h ago", s / 3600),
        s => format!("updated {}d ago", s / 86_400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(kind: Kind, from: u32, to: u32, count: u32) -> Step {
        Step { kind, from, to, count, chance: "0.00".into() }
    }

    #[test]
    fn redact_drops_query_and_fragment() {
        let url = "https://hk4e-api-os.hoyoverse.com/event/gacha_info/api/\
                   getGachaLog?authkey_ver=1&authkey=***&gacha_type=301#frag";
        assert_eq!(
            redact_url(url),
            "https://hk4e-api-os.hoyoverse.com/event/gacha_info/api/getGachaLog"
        );
        assert!(!redact_url(url).contains("authkey"));
        assert_eq!(
            redact_url("https://example.com/path"),
            "https://example.com/path"
        );
        assert_eq!(redact_url("not a url"), "[unparseable url]");
    }

    #[test]
    fn allowlist_accepts_official_hosts_only() {
        assert!(validate_import_url(
            Game::Genshin,
            "https://hk4e-api-os.hoyoverse.com/event/gacha_info/api/\
             getGachaLog?authkey=***"
        )
        .is_ok());
        assert!(validate_import_url(
            Game::Hsr,
            "https://hk4e-api.mihoyo.com/event/gacha_info/api/getLdGachaLog?x=1"
        )
        .is_ok());
        let err = validate_import_url(
            Game::Genshin,
            "https://evil.example.com/event/gacha_info/api/getGachaLog"
        )
        .unwrap_err();
        assert!(err.contains("allowlist"), "{err}");
        assert!(validate_import_url(
            Game::Genshin,
            "http://hk4e-api-os.hoyoverse.com/event/gacha_info/api/getGachaLog"
        )
        .is_err());
        assert!(validate_import_url(
            Game::Genshin,
            "https://hk4e-api-os.hoyoverse.com/other/getGachaLog"
        )
        .is_err());
        // WuWa convene page (wuwatracker import.ps1 pattern).
        assert!(validate_import_url(
            Game::WuWa,
            "https://aki-gm-resources-oversea.aki-game.net/aki/gacha/\
             index.html#/record?authkey=***"
        )
        .is_ok());
        assert!(validate_import_url(
            Game::WuWa,
            "https://hk4e-api-os.hoyoverse.com/event/gacha_info/api/getGachaLog"
        )
        .is_err());
    }

    #[test]
    fn pity_line_marks_untracked_four_star() {
        let mut state = PityState { pity_5: 20, hard_pity_5: 90, ..Default::default() };
        let (five, four) = pity_line(&state);
        assert_eq!(five, "5★ 20/90");
        assert_eq!(four, "4★ —");
        state.pity_4 = Some(3);
        assert_eq!(pity_line(&state).1, "4★ 3/10");
        assert!(guarantee_tags(&state).is_empty());
        state.guaranteed_5 = Some(true);
        state.guaranteed_4 = Some(false);
        assert_eq!(guarantee_tags(&state), vec!["5★ guaranteed"]);
    }

    #[test]
    fn advisor_bridge_example_a() {
        // 20/90 with x10 (15->25): 5 singles to 25, then continue.
        let steps = vec![step(Kind::X1, 2, 7, 5), step(Kind::X10, 15, 25, 1)];
        let text = next_move(20, 90, &steps);
        assert!(text.contains("5 x1 pulls to 25"), "{text}");
        assert!(text.contains("past 15, approaching 25"), "{text}");
        assert!(text.contains("continue the strategy"), "{text}");
    }

    #[test]
    fn advisor_offset_example_b() {
        // 35/90 with x10x4 (33->73): 8 singles to 43, then 3 tens to 73.
        let steps = vec![step(Kind::X10, 33, 73, 4)];
        let text = next_move(35, 90, &steps);
        assert!(text.contains("8 x1 pulls to 43"), "{text}");
        assert!(text.contains("3 x10 pulls to 73"), "{text}");
    }

    #[test]
    fn advisor_boundary_and_edges() {
        let steps = vec![step(Kind::X10, 33, 73, 4)];
        // Exactly on a ten-pull boundary: straight to the tens.
        let text = next_move(43, 90, &steps);
        assert!(text.contains("on a ten-pull boundary"), "{text}");
        assert!(text.contains("3 x10 pulls to 73"), "{text}");
        // Before the first block.
        let text = next_move(2, 90, &steps);
        assert!(text.contains("before the first block"), "{text}");
        // Past every block.
        let text = next_move(74, 90, &steps);
        assert!(text.contains("Past the last calculated block"), "{text}");
        // Guaranteed at hard pity.
        let text = next_move(90, 90, &steps);
        assert!(text.contains("guaranteed"), "{text}");
        // Partial mode (WuWa without histogram): no steps.
        let text = next_move(20, 80, &[]);
        assert!(text.contains("No strategy steps"), "{text}");
    }

    #[test]
    fn advisor_x1_block() {
        let steps = vec![step(Kind::X1, 2, 7, 5)];
        let text = next_move(4, 90, &steps);
        assert!(text.contains("3 single pulls to 7"), "{text}");
    }

    #[test]
    fn pity_store_roundtrip() {
        use_test_dir("pity-roundtrip");
        let state = PityState { pity_5: 35, pity_4: Some(2), ..Default::default() };
        set_pity(Game::WuWa, "100046", state).unwrap();
        let got = get_pity(Game::WuWa, "100046").expect("stored state");
        assert_eq!((got.pity_5, got.pity_4, got.hard_pity_5, got.hard_pity_4), (35, Some(2), 90, 10));
        assert!(got.updated_at > 0, "set_pity stamps updated_at");
        assert_eq!(get_pity(Game::Hsr, "100046"), None);
        assert_eq!(pity_key(Game::WuWa, "100046"), "wuwa:100046");
    }

    #[test]
    fn mihoyo_scan_reads_newest_cache_entry() {
        use_test_dir("pity-scan-hsr");
        let dir = std::env::temp_dir().join("svarog-tracer-tests").join("pity-scan-hsr");
        let install = dir.join("install");
        std::fs::create_dir_all(dir.join("game").join("x")).unwrap();
        std::fs::write(
            dir.join("game").join("Player.log"),
            format!("Loading player data from {}\n", install.display()),
        )
        .unwrap();
        let cache = install.join("webCaches").join("1.2.3.4").join("Cache").join("Cache_Data");
        std::fs::create_dir_all(&cache).unwrap();
        let older = "https://hk4e-api-os.hoyoverse.com/event/gacha_info/api/\
                     getGachaLog?authkey=***";
        let newer = "https://hk4e-api-os.hoyoverse.com/event/gacha_info/api/\
                     getGachaLog?authkey=***";
        std::fs::write(
            cache.join("data_2"),
            format!("junk\0{older}\0more junk\01/0/{newer}\0tail\0"),
        )
        .unwrap();
        let report = scan_mihoyo(Game::Hsr, &dir.join("game"));
        assert_eq!(report.found.len(), 1);
        // Newest chunk (the last one) wins.
        assert_eq!(report.found[0].url, newer);
        assert!(report.found[0].allowed);
        assert!(!redact_url(&report.found[0].url).contains("authkey"));
    }

    #[test]
    fn mihoyo_scan_notes_missing_cache() {
        use_test_dir("pity-scan-empty");
        let dir = std::env::temp_dir().join("svarog-tracer-tests").join("pity-scan-empty");
        std::fs::create_dir_all(&dir).unwrap();
        let report = scan_mihoyo(Game::Genshin, &dir);
        assert!(report.found.is_empty());
        assert!(!report.notes.is_empty());
    }

    #[test]
    fn wuwa_scan_decodes_xor_client_log() {
        use_test_dir("pity-scan-wuwa");
        let dir = std::env::temp_dir().join("svarog-tracer-tests").join("pity-scan-wuwa");
        let root = dir.join("wuwa-install");
        std::fs::create_dir_all(root.join("Client").join("Saved").join("Logs")).unwrap();
        let url = "https://aki-gm-resources-oversea.aki-game.net/aki/gacha/\
                   index.html#/record?authkey=***";
        // XOR-obfuscated as Kuro writes it: key by plaintext parity (odd ^0xEF,
        // even ^0xA5), so the decoder can key off the cipher byte's low bit.
        let plain = format!("log line\nconvene url: {url}\n");
        let obf: Vec<u8> = plain
            .bytes()
            .map(|b| b ^ if b & 1 != 0 { 0xEF } else { 0xA5 })
            .collect();
        std::fs::write(root.join("Client").join("Saved").join("Logs").join("Client.log"), obf)
            .unwrap();
        let report = scan_wuwa(&[root]);
        assert_eq!(report.found.len(), 1);
        assert_eq!(report.found[0].url, url);
        assert!(report.found[0].allowed);
    }

    #[test]
    fn wuwa_scan_reports_missing_install() {
        use_test_dir("pity-scan-wuwa-missing");
        let report = scan_wuwa(&[Path::new("/nonexistent/wuwa-root").to_path_buf()]);
        assert!(report.found.is_empty());
        assert!(report.notes[0].contains("No Wuthering Waves install"));
    }

    #[test]
    fn convene_urls_take_file_order() {
        let text = "x https://aki-gm-resources.aki-game.net/aki/gacha/index.html#/record?a=1 \
                    y https://aki-gm-resources.aki-game.com/aki/gacha/index.html#/record?a=2";
        let urls = extract_convene_urls(text);
        assert_eq!(urls.len(), 2);
        assert!(urls[1].ends_with("a=2"));
    }
}