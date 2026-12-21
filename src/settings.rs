//! Persistent app settings: `svarog-tracer/settings.json` in the local
//! app-data folder. Holds the update-dialog state (skipped version,
//! "remind me later", the 6-hour check cache) plus room for future user
//! preferences. Missing or corrupt file falls back to defaults; saving
//! failures are logged, never fatal.

use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::path::PathBuf;

thread_local! {
    /// Test-only override of the settings file location (see `use_test_dir`).
    static TEST_FILE: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

/// Point settings at a temp file for the current thread (tests only).
#[cfg(test)]
pub fn use_test_dir(name: &str) {
    let dir = std::env::temp_dir().join("svarog-tracer-tests").join(name);
    let _ = std::fs::remove_dir_all(&dir);
    if let Err(err) = std::fs::create_dir_all(&dir) {
        panic!("cannot create test dir {dir:?}: {err}");
    }
    TEST_FILE.with(|t| *t.borrow_mut() = Some(dir.join("settings.json")));
}

#[derive(Serialize, Deserialize, Default, Clone, PartialEq, Debug)]
pub struct CachedRelease {
    /// Version without the leading `v`, e.g. `0.2.0`.
    pub version: String,
    /// Release notes, trimmed to a few paragraphs.
    pub notes: String,
    /// URL of the windows-x64 zip asset.
    pub zip_url: String,
    /// URL of the matching `.sha256` asset.
    pub sha_url: String,
    /// Epoch seconds when this release was fetched.
    pub checked_at: u64,
}

#[derive(Serialize, Deserialize, Default, Clone, PartialEq, Debug)]
pub struct Settings {
    /// Version the user answered "Skip this version" to. Never asked again
    /// for it; a newer version asks again.
    #[serde(default)]
    pub skip_version: String,
    /// True when the user answered "Remind me later": ask again next launch.
    #[serde(default)]
    pub remind_later: bool,
    /// Epoch seconds of the last successful check (6 h cache window).
    #[serde(default)]
    pub update_check_at: u64,
    /// Latest release seen by the last successful check, for the 6 h cache.
    #[serde(default)]
    pub update_cached: Option<CachedRelease>,
    /// User paused the redeem-codes marquee (pause/play button).
    #[serde(default)]
    pub codes_scroll_paused: bool,
}

fn settings_file() -> Option<PathBuf> {
    TEST_FILE
        .with(|t| t.borrow().clone())
        .or_else(|| dirs::data_local_dir().map(|dir| dir.join("svarog-tracer").join("settings.json")))
}

pub fn load() -> Settings {
    let Some(path) = settings_file() else {
        return Settings::default();
    };
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Settings::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save(settings: &Settings) -> Result<(), String> {
    let Some(path) = settings_file() else {
        return Err("no app-data folder available".to_owned());
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let raw = serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?;
    std::fs::write(&path, raw).map_err(|e| format!("cannot write {}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip_and_defaults() {
        use_test_dir("settings_round_trip");
        // Missing file -> defaults.
        assert_eq!(load(), Settings::default());
        let mut s = load();
        s.skip_version = "0.2.0".into();
        s.remind_later = true;
        s.update_cached = Some(CachedRelease {
            version: "0.2.0".into(),
            notes: "notes".into(),
            zip_url: "https://example.invalid/a.zip".into(),
            sha_url: "https://example.invalid/a.zip.sha256".into(),
            checked_at: 123,
        });
        save(&s).expect("save");
        assert_eq!(load(), s);
    }
}