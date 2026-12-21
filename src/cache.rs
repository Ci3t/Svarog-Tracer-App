//! Raw response cache: one file per (game, id) under
//! dirs::data_local_dir()/svarog-tracer/.

use std::fs;
use std::path::PathBuf;
use std::time::SystemTime;

use crate::model::Game;

thread_local! {
    /// Test hook: per-thread override for the banner-list directory, so unit
    /// tests never read or poison the user's real appdata cache.
    static TEST_DIR: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Point this thread's banner-list I/O at an isolated temp directory.
#[cfg(test)]
pub fn use_test_dir(name: &str) {
    let dir = std::env::temp_dir().join("svarog-tracer-tests").join(name);
    // Fresh per run: a previous run's saves must not leak into this one.
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::create_dir_all(&dir);
    TEST_DIR.with(|t| *t.borrow_mut() = Some(dir));
}

fn cache_dir() -> Option<PathBuf> {
    // Respect the per-thread test override so unit tests never read or write
    // the user's real appdata cache (raw responses, resolved images, names).
    TEST_DIR
        .with(|t| t.borrow().clone())
        .or_else(|| dirs::data_local_dir().map(|dir| dir.join("svarog-tracer")))
}

/// Banner-list root: the test override when set, else the real appdata dir.
fn banners_root() -> Option<PathBuf> {
    TEST_DIR.with(|t| t.borrow().clone()).or_else(cache_dir)
}

/// One-time migration: older builds wrote raw image bytes to
/// `svarog-tracer/images/`. Images live in memory only now (URLs on disk,
/// bytes in an LRU), so the folder is removed on startup. Missing folder is
/// normal, not an error.
pub fn purge_legacy_image_cache() {
    if let Some(dir) = cache_dir() {
        let _ = fs::remove_dir_all(dir.join("images"));
    }
}

/// One-time folder rename (v0.1.0): app data moved from `warp-analyzer/` to
/// `svarog-tracer/`. When the old folder exists and the new one does not,
/// move it so caches, lists and settings survive the rename. Tests (TEST_DIR
/// set) never touch the real appdata folder.
pub fn migrate_legacy_dir() {
    let in_test = TEST_DIR.with(|t| t.borrow().is_some());
    if in_test {
        return;
    }
    if let Some(root) = dirs::data_local_dir() {
        migrate_legacy_dir_under(&root);
    }
}

/// The rename itself, with the appdata root injected so tests can exercise
/// it in a temp folder. Idempotent: a missing old folder or an existing new
/// folder is a no-op.
fn migrate_legacy_dir_under(root: &std::path::Path) {
    let old = root.join("warp-analyzer");
    let new = root.join("svarog-tracer");
    if old.is_dir() && !new.exists()
        && let Err(err) = fs::rename(&old, &new)
    {
        log::warn!("cannot migrate app data folder warp-analyzer -> svarog-tracer: {err}");
    }
}

/// Local app-data root for the log files (crash.log, warnings.log): the same
/// directory as every cache path, test override included.
pub fn app_data_dir() -> Option<PathBuf> {
    cache_dir()
}

/// Saved banner lists (discovery state), one JSON file per game under
/// `svarog-tracer/banners/`.
pub fn banners_file(game: Game) -> Option<PathBuf> {
    banners_root().map(|dir| dir.join("banners").join(format!("{}.json", game.as_str())))
}

/// One resolved image URL per `"{game}:{id}"`: which strategy worked, when,
/// and the last failure time (TTL logic lives in `image_source::ResolvedStore`).
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct ResolvedRecord {
    pub url: String,
    pub strategy: String,
    pub resolved_at: u64,
    pub failed_at: u64,
}

/// `svarog-tracer/resolved-images.json`: URLs only, never bytes.
pub fn resolved_file() -> Option<PathBuf> {
    cache_dir().map(|dir| dir.join("resolved-images.json"))
}

pub fn load_resolved() -> std::collections::HashMap<String, ResolvedRecord> {
    let Some(path) = resolved_file() else {
        return Default::default();
    };
    let Ok(text) = fs::read_to_string(path) else {
        return Default::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

pub fn save_resolved(
    map: &std::collections::HashMap<String, ResolvedRecord>,
) -> Result<(), String> {
    let path = resolved_file().ok_or("no data-local dir on this system")?;
    let text = serde_json::to_string(map).map_err(|err| format!("cannot encode resolved images: {err}"))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("cannot create cache dir: {err}"))?;
    }
    fs::write(&path, text).map_err(|err| format!("cannot write resolved-images.json: {err}"))
}

/// `svarog-tracer/banners/names.json`: display names resolved per
/// `"{game}:{id}"`, so a banner the user viewed keeps its name across
/// restarts without a new request. Names only - never URLs or bytes.
pub fn names_file() -> Option<PathBuf> {
    banners_root().map(|dir| dir.join("banners").join("names.json"))
}

pub fn load_names() -> std::collections::HashMap<String, String> {
    let Some(path) = names_file() else {
        return Default::default();
    };
    let Ok(text) = fs::read_to_string(path) else {
        return Default::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

pub fn save_names(map: &std::collections::HashMap<String, String>) -> Result<(), String> {
    let path = names_file().ok_or("no data-local dir on this system")?;
    let text =
        serde_json::to_string(map).map_err(|err| format!("cannot encode names: {err}"))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("cannot create cache dir: {err}"))?;
    }
    fs::write(&path, text).map_err(|err| format!("cannot write names.json: {err}"))
}

fn file_name(game: Game, id: &str) -> String {
    format!("{}_{}.txt", game.as_str(), id)
}

pub fn save(game: Game, id: &str, raw: &str) -> Result<(), String> {
    let dir = cache_dir().ok_or("no data-local dir on this system")?;
    fs::create_dir_all(&dir).map_err(|err| format!("cannot create cache dir: {err}"))?;
    let path = dir.join(file_name(game, id));
    fs::write(&path, raw).map_err(|err| format!("cannot write cache file: {err}"))
}

pub fn load(game: Game, id: &str) -> Option<String> {
    let dir = cache_dir()?;
    fs::read_to_string(dir.join(file_name(game, id))).ok()
}

/// Age of the cached raw response for (game, id), from the file's mtime:
/// `None` when there is no cached entry or its mtime is unreadable. Used for
/// the "last updated Xm ago" note when a fresh response lost its histogram
/// and the cached one is shown instead.
pub fn age(game: Game, id: &str) -> Option<std::time::Duration> {
    let dir = cache_dir()?;
    let meta = fs::metadata(dir.join(file_name(game, id))).ok()?;
    let modified = meta.modified().ok()?;
    Some(
        std::time::SystemTime::now()
            .duration_since(modified)
            .unwrap_or_default(),
    )
}

/// Cached (game, id) pairs, newest first by file modification time.
pub fn list() -> Vec<(Game, String)> {
    let Some(dir) = cache_dir() else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut rows: Vec<(SystemTime, Game, String)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("txt") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        let Some((game_key, id)) = stem.split_once('_') else {
            continue;
        };
        let Some(game) = Game::from_key(game_key) else {
            continue;
        };
        if id.is_empty() {
            continue;
        }
        let modified = entry.metadata().ok().and_then(|meta| meta.modified().ok());
        rows.push((
            modified.unwrap_or(SystemTime::UNIX_EPOCH),
            game,
            id.to_string(),
        ));
    }
    rows.sort_by(|a, b| b.0.cmp(&a.0));
    rows.into_iter().map(|(_, game, id)| (game, id)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrate_legacy_dir_moves_old_folder_when_new_absent() {
        let root = std::env::temp_dir().join("svarog-migrate-test").join("migrate");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("warp-analyzer").join("banners")).expect("old dir");
        fs::write(
            root.join("warp-analyzer").join("banners").join("wuwa.json"),
            "{}",
        )
        .expect("old file");
        migrate_legacy_dir_under(&root);
        assert!(!root.join("warp-analyzer").exists());
        assert!(root.join("svarog-tracer").join("banners").join("wuwa.json").is_file());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn migrate_legacy_dir_keeps_new_folder_when_both_exist() {
        let root = std::env::temp_dir().join("svarog-migrate-test").join("both");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("warp-analyzer")).expect("old dir");
        fs::create_dir_all(root.join("svarog-tracer")).expect("new dir");
        fs::write(root.join("svarog-tracer").join("keep.txt"), "x").expect("new file");
        migrate_legacy_dir_under(&root);
        // The new folder is untouched; the old one is left for manual cleanup.
        assert!(root.join("svarog-tracer").join("keep.txt").is_file());
        assert!(root.join("warp-analyzer").is_dir());
        let _ = fs::remove_dir_all(&root);
    }
}
