//! Discord new-banner notifier (Part B): pure logic, no UI, no images, no
//! stats. Reuses the app's own banner discovery (`discovery::run_check`) so
//! the desktop app and the bot share one code path. The bot is a separate
//! binary (`src/notify.rs`, cargo feature `notify`) built only in CI; the
//! desktop exe never contains this module's send path nor any token.
//!
//! Rules implemented here:
//! - state (`seen.json` on the `bot-state` branch) lives nowhere else;
//! - the first run records the current banners without sending anything;
//! - each banner is announced at most once, and only after Discord accepts
//!   the message (401/403 fails the whole run);
//! - a game whose check fails 2 runs in a row gets one
//!   "<game> check is failing: <reason>" message, repeated only after it
//!   recovers; a failed check is never treated as "no new banners";
//! - no guessed names: an entry whose name is only the tidy type label
//!   (`discovery::fallback_label`) is sent as game + ID + link.

use std::collections::BTreeMap;
use std::path::Path;

use crate::discovery::{self, CheckDeps, Entry, SavedList};
use crate::image_source::ResolvedStore;
use crate::model::Game;

/// Outcome of one Discord POST. `Discord` is a rejection the run must fail
/// on (401/403); anything else is a transport problem retried next run.
#[derive(Clone, Debug, PartialEq)]
pub enum SendFail {
    Discord(u16),
    Other(String),
}

/// Per-game notifier state: announced IDs, consecutive check failures and
/// whether the failure message was already sent for this streak.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct GameSeen {
    pub seen: Vec<String>,
    pub fail_streak: u32,
    pub fail_notified: bool,
    pub last_run: Option<u64>,
}

/// `seen.json`: one entry per game key (`hsr` / `genshin` / `wuwa`).
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct BotState {
    pub games: BTreeMap<String, GameSeen>,
}

impl BotState {
    pub fn load(path: &Path) -> Option<BotState> {
        serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let raw = serde_json::to_string_pretty(self)
            .map_err(|err| format!("cannot encode notifier state: {err}"))?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("cannot create state dir: {err}"))?;
        }
        std::fs::write(path, raw).map_err(|err| format!("cannot write state: {err}"))
    }

    fn entry_mut(&mut self, game: Game) -> &mut GameSeen {
        self.games
            .entry(game.as_str().to_string())
            .or_default()
    }
}

/// What one `run` did; the binary prints it, CI logs it.
#[derive(Clone, Debug, Default)]
pub struct RunReport {
    /// State file was absent: everything was baselined, nothing sent.
    pub first_run: bool,
    /// (game, entries baselined) on the first run.
    pub baselined: Vec<(Game, usize)>,
    /// (game, banner id) announced in the message below.
    pub announced: Vec<(Game, String)>,
    /// (game, reason) for checks that failed this run.
    pub failing: Vec<(Game, String)>,
    /// The single Discord message of this run, if any.
    pub message: Option<String>,
}

/// Hard failures: the run must exit non-zero and leave `seen` untouched for
/// anything not accepted by Discord.
#[derive(Clone, Debug)]
pub enum Fatal {
    /// Discord rejected the message (401/403) or the POST failed.
    Discord(SendFail),
    /// State could not be read/written.
    State(String),
}

/// Public page for a banner ID, for the message link. HSR has no per-ID page
/// on the station (the API is JSON-only), so all HSR links point at its warp
/// page; Genshin and WuWa accept an ID in the URL.
pub fn game_link(game: Game, id: &str) -> String {
    match game {
        Game::WuWa => format!("https://wuwatracker.com/tracker/stats/{id}"),
        Game::Genshin => format!("https://paimon.moe/wish?banner={id}"),
        Game::Hsr => "https://starrailstation.com/en/warp".to_string(),
    }
}

pub fn game_label(game: Game) -> &'static str {
    match game {
        Game::Hsr => "Honkai: Star Rail",
        Game::Genshin => "Genshin Impact",
        Game::WuWa => "WuWa",
    }
}

/// One line per new banner: name only when the source really gave one (a
/// tidy type label like "Character Event Wish" is not a name and is dropped).
pub fn banner_line(game: Game, entry: &Entry) -> String {
    let named = !entry.name.is_empty()
        && Some(entry.name.as_str())
            != Some(discovery::fallback_label(entry.kind));
    let name = if named { format!("{} ", entry.name) } else { String::new() };
    format!(
        "- **{}**: {name}#{} - {}",
        game_label(game),
        entry.id,
        game_link(game, &entry.id)
    )
}

/// Append `id` unless already present (dedup across runs).
fn push_unique(list: &mut Vec<String>, id: &str) {
    if !list.iter().any(|s| s == id) {
        list.push(id.to_string());
    }
}

/// Channel-ID secret hygiene: paste accidents (trailing newline, spaces)
/// turn into a malformed URL and a mystery HTTP 400 from Discord. Trim,
/// then require a plain numeric snowflake; anything else is a readable
/// configuration error, never a request.
pub fn validate_channel(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("DISCORD_CHANNEL_ID is empty".to_string());
    }
    if !trimmed.chars().all(|c| c.is_ascii_digit()) {
        return Err("DISCORD_CHANNEL_ID is not a numeric channel id".to_string());
    }
    Ok(trimmed.to_string())
}

/// Digits of a `DISCORD_MENTION` secret (user or role ID), with or without
/// the `<@…>` wrapper. `None` when the secret is absent or empty.
pub fn mention_digits(secret: Option<&str>) -> Option<String> {
    let digits: String = secret?.chars().filter(char::is_ascii_digit).collect();
    (!digits.is_empty()).then_some(digits)
}

/// The mention text to put in the message body (empty when no secret).
pub fn mention_text(secret: Option<&str>) -> Option<String> {
    mention_digits(secret).map(|digits| format!("<@{digits}>"))
}

/// One full notifier run over all three games. `state` is `None` on the very
/// first run (no `seen.json` yet): every current banner is then baselined
/// silently. `notify` performs the Discord POST; it is called at most once
/// per run (plus at most one failure message). `now` is Unix seconds.
pub fn run(
    state: Option<&BotState>,
    state_path: &Path,
    deps: &CheckDeps<'_>,
    notify: &mut dyn FnMut(&str) -> Result<(), SendFail>,
    mention: Option<&str>,
    now: u64,
) -> Result<RunReport, Fatal> {
    let first_run = state.is_none();
    let mut state: BotState = state.cloned().unwrap_or_default();
    let mut report = RunReport {
        first_run,
        ..Default::default()
    };
    let mut lines: Vec<String> = Vec::new();
    let mut new_ids: Vec<(Game, String)> = Vec::new();

    for game in Game::ALL {
        let list = SavedList::seed(game);
        let mut store = ResolvedStore::default();
        match discovery::run_check(game, &list, deps, &mut store) {
            Ok(entries) => {
                let seen = state.entry_mut(game);
                seen.fail_streak = 0;
                seen.fail_notified = false;
                seen.last_run = Some(now);
                if first_run {
                    for id in list.entries.iter().map(|e| e.id.as_str()) {
                        push_unique(&mut seen.seen, id);
                    }
                    report.baselined.push((game, entries.len()));
                    for entry in &entries {
                        push_unique(&mut seen.seen, &entry.id);
                    }
                } else {
                    for entry in entries {
                        if seen.seen.contains(&entry.id) {
                            continue;
                        }
                        lines.push(banner_line(game, &entry));
                        new_ids.push((game, entry.id));
                    }
                }
            }
            Err(reason) => {
                let seen = state.entry_mut(game);
                seen.fail_streak = seen.fail_streak.saturating_add(1);
                seen.last_run = Some(now);
                report.failing.push((game, reason.clone()));
                // One failure message per streak, never on the first miss.
                if seen.fail_streak >= 2 && !seen.fail_notified {
                    let msg = format!(
                        "**{}** check is failing: {}",
                        game_label(game),
                        reason.replace('\n', " ")
                    );
                    match notify(&msg) {
                        Ok(()) => seen.fail_notified = true,
                        Err(fail) => {
                            let _ = state.save(state_path);
                            return Err(Fatal::Discord(fail));
                        }
                    }
                }
            }
        }
    }

    if !lines.is_empty() {
        let mut message = String::from("**Svarog Tracer** - new banners\n\n");
        message.push_str(&lines.join("\n"));
        if let Some(mention) = mention_text(mention) {
            message.push('\n');
            message.push_str(&mention);
        }
        match notify(&message) {
            Ok(()) => {
                for (game, id) in &new_ids {
                    push_unique(&mut state.entry_mut(*game).seen, id);
                }
                report.announced = new_ids;
                report.message = Some(message);
            }
            Err(fail) => {
                // Not accepted by Discord: nothing is marked seen, retry next run.
                let _ = state.save(state_path);
                return Err(Fatal::Discord(fail));
            }
        }
    }

    state.save(state_path).map_err(Fatal::State)?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch::FetchError;
    use crate::model::BannerStats;
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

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

    const EMPTY_CONFIG: &str = r#"{"config":{"banners":{}}}"#;

    fn tmp_state(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("svarog-notify-test-{name}.json"));
        let _ = std::fs::remove_file(&path);
        path
    }

    fn wuwa_state(seen: &[&str]) -> BotState {
        let mut state = BotState::default();
        state.games.insert(
            Game::WuWa.as_str().to_string(),
            GameSeen {
                seen: seen.iter().map(|s| s.to_string()).collect(),
                ..Default::default()
            },
        );
        state
    }

    /// One full run with a fake network: `exists` IDs parse as banners,
    /// everything else is a miss; HSR's warp_config always answers with the
    /// empty config; `blocked` makes every request a 403.
    fn run_with(
        exists: &[&str],
        blocked: bool,
        state: Option<&BotState>,
        path: &Path,
        sent: &RefCell<Vec<String>>,
        discord_code: Option<u16>,
        now: u64,
    ) -> Result<RunReport, Fatal> {
        let exists: Vec<String> = exists.iter().map(|s| s.to_string()).collect();
        let hsr_config = EMPTY_CONFIG.to_string();
        let fetch = move |url: &str| -> Result<String, FetchError> {
            if blocked {
                return Err(FetchError::Http {
                    code: 403,
                    url: url.to_string(),
                });
            }
            if url.contains("warp_config") {
                return Ok(hsr_config.clone());
            }
            Ok(String::from("<html><body>page</body></html>"))
        };
        let parse = move |game: Game, id: &str, _raw: &str| -> Result<BannerStats, String> {
            if exists.iter().any(|e| e == id) {
                Ok(stats(game, id))
            } else {
                Err("not a banner page".to_string())
            }
        };
        let wait = |_d: Duration| {};
        let verify = |_u: &str| Ok(());
        let deps = CheckDeps {
            fetch: &fetch,
            parse: &parse,
            wait: &wait,
            verify: &verify,
            no_manifest: true,
            deadline: Instant::now() + Duration::from_secs(60),
        };
        let mut notify = |msg: &str| {
            if let Some(code) = discord_code {
                return Err(SendFail::Discord(code));
            }
            sent.borrow_mut().push(msg.to_string());
            Ok(())
        };
        run(state, path, &deps, &mut notify, None, now)
    }

    /// First run: no state file. Everything current is baselined silently.
    #[test]
    fn first_run_baselines_without_sending() {
        let path = tmp_state("first");
        let sent = RefCell::new(Vec::new());
        let report =
            run_with(&["100046", "200046"], false, None, &path, &sent, None, 100)
                .expect("run ok");
        assert!(report.first_run);
        assert!(sent.borrow().is_empty(), "first run must not post anything");
        assert!(report.message.is_none());
        assert!(
            report
                .baselined
                .iter()
                .any(|(g, n)| *g == Game::WuWa && *n == 2),
            "wuwa baselined both discovered ids: {:?}",
            report.baselined
        );
        let saved = BotState::load(&path).expect("state saved");
        let seen = &saved.games[Game::WuWa.as_str()].seen;
        assert!(seen.contains(&"100045".to_string()), "seed id baselined");
        assert!(
            seen.contains(&"100046".to_string()),
            "discovered id baselined"
        );
        std::fs::remove_file(&path).ok();
    }

    /// Announce once: ids outside `seen` produce one message with id+link and
    /// no guessed name; after Discord accepts, they are marked seen.
    #[test]
    fn announce_once_then_dedup() {
        let path = tmp_state("dedup");
        let sent = RefCell::new(Vec::new());
        let state = wuwa_state(&["100045", "200045"]);
        let report =
            run_with(&["100046", "200046"], false, Some(&state), &path, &sent, None, 100)
                .expect("run 1");
        assert_eq!(sent.borrow().len(), 1, "one message per run");
        let msg = &sent.borrow()[0];
        assert!(msg.contains("#100046") && msg.contains("#200046"));
        assert!(msg.contains("https://wuwatracker.com/tracker/stats/100046"));
        assert!(!msg.contains("Character"), "no guessed type-label names");
        assert_eq!(report.announced.len(), 2);
        let saved = BotState::load(&path).expect("state saved");
        let seen = &saved.games[Game::WuWa.as_str()].seen;
        assert!(seen.contains(&"100046".to_string()));

        // Second run, same discoveries: already seen, nothing posted.
        let saved = BotState::load(&path).expect("state reload");
        let report =
            run_with(&["100046", "200046"], false, Some(&saved), &path, &sent, None, 200)
                .expect("run 2");
        assert_eq!(sent.borrow().len(), 1, "dedup: no second message");
        assert!(report.announced.is_empty());
        assert!(report.message.is_none());
        std::fs::remove_file(&path).ok();
    }

    /// A Discord rejection (401/403) fails the run and marks nothing seen.
    #[test]
    fn failed_send_marks_nothing_seen() {
        let path = tmp_state("failed-send");
        let sent = RefCell::new(Vec::new());
        let state = wuwa_state(&["100045", "200045"]);
        let err =
            run_with(&["100046"], false, Some(&state), &path, &sent, Some(401), 100)
                .expect_err("401 must fail the run");
        assert!(matches!(err, Fatal::Discord(SendFail::Discord(401))));
        let saved = BotState::load(&path).expect("state saved");
        let seen = &saved.games[Game::WuWa.as_str()].seen;
        assert!(
            !seen.contains(&"100046".to_string()),
            "unaccepted ids stay unseen"
        );
        std::fs::remove_file(&path).ok();
    }

    /// Blocked site: a failed check is never "no new banners"; after 2
    /// consecutive failures one message per game, not repeated until recovery.
    #[test]
    fn blocked_site_message_sent_once() {
        let path = tmp_state("blocked");
        let sent = RefCell::new(Vec::new());
        let state = BotState::default();
        let r1 = run_with(&[], true, Some(&state), &path, &sent, None, 100).expect("run 1");
        assert_eq!(r1.failing.len(), 3, "all three games failed");
        assert!(sent.borrow().is_empty(), "first failure sends nothing");

        let state = BotState::load(&path).expect("state 1");
        let r2 = run_with(&[], true, Some(&state), &path, &sent, None, 200).expect("run 2");
        assert_eq!(r2.failing.len(), 3);
        assert_eq!(sent.borrow().len(), 3, "one failure message per game");
        assert!(
            sent
                .borrow()
                .iter()
                .any(|m| m.contains("WuWa") && m.contains("check is failing")),
            "messages: {:?}",
            sent.borrow()
        );

        let state = BotState::load(&path).expect("state 2");
        let _r3 = run_with(&[], true, Some(&state), &path, &sent, None, 300).expect("run 3");
        assert_eq!(sent.borrow().len(), 3, "failure message not repeated");

        // Recovery resets the streak and the notified flag.
        let state = BotState::load(&path).expect("state 3");
        let r4 = run_with(&[], false, Some(&state), &path, &sent, None, 400).expect("run 4");
        assert!(r4.failing.is_empty());
        let saved = BotState::load(&path).expect("state 4");
        let wuwa = &saved.games[Game::WuWa.as_str()];
        assert_eq!(wuwa.fail_streak, 0);
        assert!(!wuwa.fail_notified);
        std::fs::remove_file(&path).ok();
    }

    /// Mention handling: digits with or without the wrapper, empty secret.
    #[test]
    fn mention_parsing() {
        assert_eq!(mention_text(Some("<@123>")).as_deref(), Some("<@123>"));
        assert_eq!(mention_text(Some("123")).as_deref(), Some("<@123>"));
        assert_eq!(mention_text(Some("abc")), None);
        assert_eq!(mention_text(None), None);
        assert_eq!(mention_digits(Some("<@456!>")).as_deref(), Some("456"));
    }

    #[test]
    fn channel_validation_trims_paste_accidents_and_rejects_junk() {
        // Trailing newline from a pasted secret must not reach the URL.
        assert_eq!(
            validate_channel(" 123456789012345678\n").ok().as_deref(),
            Some("123456789012345678")
        );
        assert_eq!(validate_channel("456\t\r\n").ok().as_deref(), Some("456"));
        assert_eq!(validate_channel("").err().as_deref(), Some("DISCORD_CHANNEL_ID is empty"));
        assert_eq!(validate_channel("   \n ").err().as_deref(), Some("DISCORD_CHANNEL_ID is empty"));
        assert_eq!(
            validate_channel("#my-channel").err().as_deref(),
            Some("DISCORD_CHANNEL_ID is not a numeric channel id")
        );
        assert_eq!(
            validate_channel("123 456").err().as_deref(),
            Some("DISCORD_CHANNEL_ID is not a numeric channel id")
        );
    }

    /// Banner lines drop tidy type labels (never a guessed name) and keep
    /// real ones.
    #[test]
    fn banner_line_drops_guessed_names() {
        let kind = crate::banners::BannerKind::Character;
        let guessed = Entry {
            id: "400109".into(),
            name: discovery::fallback_label(kind).to_string(),
            kind,
            image_url: String::new(),
            is_new: false,
            re_resolved: false,
        };
        let line = banner_line(Game::Genshin, &guessed);
        assert!(!line.contains(discovery::fallback_label(kind)));
        assert!(line.contains("#400109"));
        let named = Entry {
            name: "Acheron".into(),
            ..guessed
        };
        assert!(banner_line(Game::Genshin, &named).contains("Acheron #400109"));
    }
}
