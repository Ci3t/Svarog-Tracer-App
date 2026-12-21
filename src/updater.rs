//! GitHub Releases update checker + installer.
//!
//! - Check: `GET .../releases/latest` (no token, UA set by `fetch`), semver
//!   compare against `CARGO_PKG_VERSION`. One check per launch; the result is
//!   cached 6 h in `settings.json` so relaunches do not spam the API.
//! - Dialog state: "Skip this version" remembers the version, "Remind me
//!   later" asks again on the next launch. Both persist in settings.json.
//! - Install: download the windows-x64 zip (URL allow-list, 100 MB cap),
//!   verify the `.sha256` asset, extract `svarog-tracer.exe`, then
//!   rename the running exe to `.old`, write the new one in place, spawn
//!   it and exit. The `.old` file is deleted on the next start. Any failure
//!   keeps the old exe and shows a readable error.
//!
//! Debug-only test hook: with the `mock-updater` cargo feature, the API URL
//! can be pointed at a local mock server via `SVAROG_UPDATE_MOCK_API`.

use crate::fetch;
use crate::settings::{CachedRelease, Settings};
use semver::Version;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

pub const REPO: &str = "Ci3t/Svarog-Tracer-App";
/// Hard cap on the release zip download.
pub const MAX_ZIP_BYTES: u64 = 100 * 1024 * 1024;
/// How long a successful check result is reused without a new request.
pub const CHECK_CACHE_SECS: u64 = 6 * 60 * 60;
/// Only download from here; anything else is refused.
const DOWNLOAD_PREFIX: &str = "https://github.com/Ci3t/Svarog-Tracer-App/releases/download/";
/// The exe name inside the release zip and on disk.
pub const EXE_NAME: &str = "svarog-tracer.exe";

/// One parsed release: version without the `v`, trimmed notes, asset URLs.
#[derive(Debug, Clone, PartialEq)]
pub struct ReleaseInfo {
    pub version: String,
    pub notes: String,
    pub zip_url: String,
    pub sha_url: String,
}

/// What the dialog should do with a freshly fetched (or cached) release.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// Running version is the newest (or newer): no dialog.
    UpToDate,
    /// The user skipped exactly this version: no dialog.
    Skipped,
    /// Show the update dialog.
    Show(ReleaseInfo),
}

/// The running version, from the single source of truth (Cargo.toml).
pub fn current_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or_else(|_| Version::new(0, 0, 0))
}

/// `releases/latest` API URL. The `mock-updater` feature (debug only) lets
/// `SVAROG_UPDATE_MOCK_API` point the checker at a local mock server.
pub fn latest_api_url() -> String {
    #[cfg(feature = "mock-updater")]
    if let Ok(url) = std::env::var("SVAROG_UPDATE_MOCK_API") {
        if !url.is_empty() {
            return url;
        }
    }
    format!("https://api.github.com/repos/{REPO}/releases/latest")
}

/// Parse the GitHub `releases/latest` JSON. Only fields that exist are read;
/// a release without a semver tag or without the windows-x64 zip asset is
/// `None` (nothing to offer).
pub fn parse_latest_release(json: &str) -> Option<ReleaseInfo> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let tag = value.get("tag_name")?.as_str()?;
    let version = tag.strip_prefix('v').unwrap_or(tag);
    let parsed = Version::parse(version).ok()?;
    let version = parsed.to_string();

    let assets = value.get("assets")?.as_array()?;
    let zip_url = assets.iter().find_map(|a| {
        let name = a.get("name")?.as_str()?;
        let url = a.get("browser_download_url")?.as_str()?;
        (name == format!("{EXE_NAME}.zip") || name.ends_with("-windows-x64.zip"))
            .then(|| url.to_owned())
    })?;
    let sha_url = assets.iter().find_map(|a| {
        let name = a.get("name")?.as_str()?;
        let url = a.get("browser_download_url")?.as_str()?;
        name.ends_with(".sha256").then(|| url.to_owned())
    })?;

    // Notes: first paragraphs only, capped so the dialog stays readable.
    let body = value.get("body").and_then(|b| b.as_str()).unwrap_or("");
    let notes = trim_notes(body);

    Some(ReleaseInfo {
        version,
        notes,
        zip_url,
        sha_url,
    })
}

fn trim_notes(body: &str) -> String {
    let mut out = String::new();
    for para in body.split("\n\n") {
        let para = para.trim();
        if para.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(para);
        if out.chars().count() > 500 {
            // Truncate at a char boundary at or before byte 500.
            let mut byte = 500.min(out.len());
            while !out.is_char_boundary(byte) {
                byte -= 1;
            }
            out.truncate(byte);
            out.push('…');
            break;
        }
    }
    out
}

/// Pure dialog decision from settings and the latest release.
pub fn decide(settings: &Settings, latest: &ReleaseInfo) -> Decision {
    let current = current_version();
    let latest_v = Version::parse(&latest.version).unwrap_or(current.clone());
    if latest_v <= current {
        return Decision::UpToDate;
    }
    if !settings.skip_version.is_empty() && settings.skip_version == latest.version {
        return Decision::Skipped;
    }
    Decision::Show(latest.clone())
}

/// Download URLs must come from this repo's release downloads.
pub fn allowed_zip_url(url: &str) -> bool {
    url.starts_with(DOWNLOAD_PREFIX)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Verify zip bytes against a `.sha256` asset body (`hash  name` or bare
/// hash, case-insensitive).
pub fn verify_sha256(zip: &[u8], sha_file: &str) -> bool {
    let expected = sha_file
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    !expected.is_empty() && expected == sha256_hex(zip)
}

/// Extract `svarog-tracer.exe` from the release zip bytes.
pub fn extract_exe(zip_bytes: &[u8]) -> Result<Vec<u8>, String> {
    let reader = std::io::Cursor::new(zip_bytes);
    let mut archive =
        zip::ZipArchive::new(reader).map_err(|e| format!("release zip is unreadable: {e}"))?;
    let mut file = archive
        .by_name(EXE_NAME)
        .map_err(|e| format!("release zip has no {EXE_NAME}: {e}"))?;
    let mut exe = Vec::new();
    use std::io::Read;
    file.read_to_end(&mut exe)
        .map_err(|e| format!("cannot read {EXE_NAME} from the zip: {e}"))?;
    if exe.is_empty() {
        return Err("release zip contains an empty exe".to_owned());
    }
    Ok(exe)
}

/// Download + verify + extract in one step. `on_progress(done, total)` is
/// called from the worker thread; `total` is 0 when the server sends none.
pub fn download_and_verify(
    zip_url: &str,
    sha_url: &str,
    on_progress: impl FnMut(u64, u64),
) -> Result<Vec<u8>, String> {
    if !allowed_zip_url(zip_url) {
        return Err(format!("refusing to download from {zip_url}"));
    }
    if !allowed_zip_url(sha_url) {
        return Err(format!("refusing to download from {sha_url}"));
    }
    let zip = fetch::get_bytes_capped(zip_url, MAX_ZIP_BYTES, on_progress)
        .map_err(|e| e.to_string())?;
    let sha_file = fetch::get(sha_url).map_err(|e| e.to_string())?;
    if !verify_sha256(&zip, &sha_file) {
        return Err("checksum mismatch: the download is corrupt or tampered with".to_owned());
    }
    extract_exe(&zip)
}

/// Replace the running exe: rename it to `<name>.old`, write the new bytes
/// to the original path. If the write fails, the old exe is restored, so a
/// failure never leaves a broken install. The caller spawns the new exe and
/// exits; the `.old` file is cleaned up on the next start.
pub fn replace_exe(running: &Path, new_bytes: &[u8]) -> Result<(), String> {
    let old = old_path(running);
    // A leftover .old from an earlier attempt must not block the rename.
    if old.exists() {
        let _ = std::fs::remove_file(&old);
    }
    std::fs::rename(running, &old)
        .map_err(|e| format!("cannot move the current exe aside: {e}"))?;
    if let Err(err) = std::fs::write(running, new_bytes) {
        // Restore before giving up.
        let _ = std::fs::rename(&old, running);
        return Err(format!("cannot write the new exe: {err}"));
    }
    Ok(())
}

pub fn old_path(running: &Path) -> PathBuf {
    let mut name = running
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| EXE_NAME.to_owned());
    name.push_str(".old");
    running.with_file_name(name)
}

/// Spawn the replacement exe detached. The caller exits right after.
pub fn spawn_replacement(running: &Path) -> Result<(), String> {
    std::process::Command::new(running)
        .spawn()
        .map_err(|e| format!("cannot start the updated app: {e}"))?;
    Ok(())
}

/// Delete the leftover `.old` exe from a completed update (start-up call).
pub fn cleanup_old(exe: &Path) {
    let old = old_path(exe);
    if old.exists() {
        let _ = std::fs::remove_file(&old);
    }
}

/// Convert a fetched release into the settings cache record.
pub fn to_cached(info: &ReleaseInfo, checked_at: u64) -> CachedRelease {
    CachedRelease {
        version: info.version.clone(),
        notes: info.notes.clone(),
        zip_url: info.zip_url.clone(),
        sha_url: info.sha_url.clone(),
        checked_at,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(version: &str) -> ReleaseInfo {
        ReleaseInfo {
            version: version.into(),
            notes: String::new(),
            zip_url: format!("{DOWNLOAD_PREFIX}v{version}/{EXE_NAME}.zip"),
            sha_url: format!("{DOWNLOAD_PREFIX}v{version}/{EXE_NAME}.zip.sha256"),
        }
    }

    /// Real GitHub `releases/latest` shape (field names from the API docs).
    const API_JSON: &str = r###"{
        "tag_name": "v0.2.0",
        "body": "## What's changed\n\n- New banner filter\n- Fixed chart scaling\n\nSecond paragraph.",
        "assets": [
            {"name": "svarog-tracer.exe.zip", "browser_download_url": "https://github.com/Ci3t/Svarog-Tracer-App/releases/download/v0.2.0/svarog-tracer.exe.zip"},
            {"name": "svarog-tracer.exe.zip.sha256", "browser_download_url": "https://github.com/Ci3t/Svarog-Tracer-App/releases/download/v0.2.0/svarog-tracer.exe.zip.sha256"}
        ]
    }"###;

    #[test]
    fn parse_latest_release_reads_real_fields() {
        let info = parse_latest_release(API_JSON).expect("parse");
        assert_eq!(info.version, "0.2.0");
        assert!(info.notes.contains("New banner filter"));
        assert!(info.zip_url.ends_with("/svarog-tracer.exe.zip"));
        assert!(info.sha_url.ends_with(".zip.sha256"));
    }

    #[test]
    fn parse_latest_release_rejects_bad_shapes() {
        // No assets, no tag, bad semver: all None, never a panic.
        assert!(parse_latest_release(r#"{"tag_name": "v0.2.0"}"#).is_none());
        assert!(parse_latest_release("{}").is_none());
        assert!(parse_latest_release(r#"{"tag_name": "not-semver", "assets": []}"#).is_none());
        assert!(parse_latest_release("not json").is_none());
    }

    #[test]
    fn decide_compares_versions_and_skips() {
        let current = current_version(); // 0.1.0
        let mut settings = Settings::default();

        // Older or equal -> up to date.
        assert_eq!(decide(&settings, &release("0.1.0")), Decision::UpToDate);
        assert_eq!(decide(&settings, &release("0.0.9")), Decision::UpToDate);

        // Newer -> show.
        assert!(matches!(decide(&settings, &release("0.2.0")), Decision::Show(_)));

        // Skipped version -> silent, a newer one asks again.
        settings.skip_version = "0.2.0".into();
        assert_eq!(decide(&settings, &release("0.2.0")), Decision::Skipped);
        assert!(matches!(decide(&settings, &release("0.3.0")), Decision::Show(_)));
        assert!(current.pre.is_empty());
    }

    #[test]
    fn download_allow_list() {
        assert!(allowed_zip_url(&format!("{DOWNLOAD_PREFIX}v0.2.0/svarog-tracer.exe.zip")));
        assert!(!allowed_zip_url("https://evil.example.com/svarog-tracer.exe.zip"));
        assert!(!allowed_zip_url("http://github.com/Ci3t/Svarog-Tracer-App/releases/download/x.zip"));
    }

    #[test]
    fn sha256_verify_accepts_both_formats() {
        let data = b"svarog tracer".to_vec();
        let hash = sha256_hex(&data);
        assert!(verify_sha256(&data, &hash));
        assert!(verify_sha256(&data, &format!("{hash}  svarog-tracer.exe.zip")));
        assert!(verify_sha256(&data, &hash.to_uppercase()));
        assert!(!verify_sha256(&data, "0000000000000000000000000000000000000000000000000000000000000000"));
        assert!(!verify_sha256(&data, ""));
    }

    #[test]
    fn extract_exe_from_zip() {
        use std::io::Write;
        // Build a zip with the exe inside, then extract it back.
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut cursor);
            writer
                .start_file(EXE_NAME, zip::write::SimpleFileOptions::default())
                .expect("start");
            writer.write_all(b"fake exe bytes").expect("write");
            writer.finish().expect("finish");
        }
        let exe = extract_exe(&cursor.into_inner()).expect("extract");
        assert_eq!(exe, b"fake exe bytes");
        // A zip without the exe is an error, not a panic.
        let mut cursor = std::io::Cursor::new(Vec::new());
        {
            let mut writer = zip::ZipWriter::new(&mut cursor);
            writer.start_file("other.txt", zip::write::SimpleFileOptions::default()).expect("start");
            writer.write_all(b"x").expect("write");
            writer.finish().expect("finish");
        }
        assert!(extract_exe(&cursor.into_inner()).is_err());
    }

    #[test]
    fn replace_exe_swaps_and_restores() {
        let dir = std::env::temp_dir().join("svarog-tracer-tests").join("replace_exe");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let running = dir.join(EXE_NAME);
        std::fs::write(&running, b"old exe").expect("write old");

        replace_exe(&running, b"new exe").expect("replace");
        assert_eq!(std::fs::read(&running).expect("read"), b"new exe");
        assert_eq!(std::fs::read(old_path(&running)).expect("read old"), b"old exe");

        // cleanup_old removes the .old file.
        cleanup_old(&running);
        assert!(!old_path(&running).exists());

        // A leftover .old does not block the next replace.
        std::fs::write(old_path(&running), b"stale").expect("stale old");
        replace_exe(&running, b"newer exe").expect("replace 2");
        assert_eq!(std::fs::read(&running).expect("read"), b"newer exe");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn notes_are_trimmed() {
        let long = "para one\n\n".repeat(60);
        let notes = trim_notes(&long);
        assert!(notes.chars().count() <= 502);
        assert!(notes.ends_with('…'));
    }
}