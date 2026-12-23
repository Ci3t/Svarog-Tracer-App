//! `svarog-notify`: the Discord new-banner notifier (cargo feature `notify`).
//! CI-only binary: no UI, no images, no stats, no tokens in the repo. Reads
//! `DISCORD_CHANNEL_ID`, `DISCORD_BOT_TOKEN` and `DISCORD_MENTION` from the
//! environment (GitHub secrets in CI), posts at most one message per run and
//! keeps its dedup state in `seen.json` on the `bot-state` branch.
//!
//! Usage: `svarog-notify --state <path> [--dry-run]`

use std::time::{Duration, Instant};

use svarog_tracer::discovery::CheckDeps;
use svarog_tracer::fetch;
use svarog_tracer::model::Game;
use svarog_tracer::notifybot::{self, BotState, Fatal, SendFail};
use svarog_tracer::source;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut state_path = std::path::PathBuf::from("seen.json");
    let mut dry_run = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--state" => {
                i += 1;
                match args.get(i) {
                    Some(value) => state_path = std::path::PathBuf::from(value),
                    None => {
                        eprintln!("--state needs a path");
                        std::process::exit(2);
                    }
                }
            }
            "--dry-run" => dry_run = true,
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
        i += 1;
    }

    match run(&state_path, dry_run) {
        Ok(report) => {
            if report.first_run {
                println!(
                    "first run: baselined {:?}",
                    report.baselined.iter().map(|(g, n)| (g.as_str(), *n)).collect::<Vec<_>>()
                );
            }
            for (game, id) in &report.announced {
                println!("announced {} #{id}", game.as_str());
            }
            for (game, reason) in &report.failing {
                eprintln!("{} check failed: {reason}", game.as_str());
            }
            if report.announced.is_empty() && report.failing.is_empty() {
                println!("no new banners");
            }
        }
        Err(Fatal::Discord(SendFail::Discord(code))) => {
            eprintln!("discord rejected the message (HTTP {code}); nothing was marked seen");
            std::process::exit(1);
        }
        Err(Fatal::Discord(SendFail::Other(why))) => {
            eprintln!("discord send failed: {why}; nothing was marked seen");
            std::process::exit(1);
        }
        Err(Fatal::State(why)) => {
            eprintln!("state error: {why}");
            std::process::exit(1);
        }
    }
}

fn run(state_path: &std::path::Path, dry_run: bool) -> Result<notifybot::RunReport, Fatal> {
    // One production dependency set: real HTTP, real parsers, real 1 s probe
    // spacing, image verification stubbed (the bot never shows images) and a
    // hard overall budget so a slow site cannot hang the CI job.
    let fetch_fn = |url: &str| fetch::get(url);
    let parse_fn = |game: Game, id: &str, raw: &str| source::parse(game, id, raw);
    let wait_fn = |delay: Duration| std::thread::sleep(delay);
    let verify_fn = |_url: &str| Ok(());
    let deps = CheckDeps {
        fetch: &fetch_fn,
        parse: &parse_fn,
        wait: &wait_fn,
        verify: &verify_fn,
        no_manifest: true,
        deadline: Instant::now() + Duration::from_secs(180),
    };

    let state = BotState::load(state_path);
    let mention = std::env::var("DISCORD_MENTION").ok();

    let mut sender: &mut dyn FnMut(&str) -> Result<(), SendFail> = if dry_run {
        &mut |msg: &str| {
            println!("--- would post ---\n{msg}\n------------------");
            Ok(())
        }
    } else {
        &mut discord_post
    };

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    notifybot::run(state.as_ref(), state_path, &deps, &mut sender, mention.as_deref(), now)
}

/// `allowed_mentions` for the POST. Discord rejects `parse: ["users"]`
/// together with an explicit `users` list (error 50035, mutually exclusive),
/// so the two cases get different shapes: an explicit allowlist when we
/// mention someone, otherwise `parse: []` so a stray `@everyone` in a scraped
/// banner name can never ping the channel.
pub fn allowed_mentions(users: &[String]) -> serde_json::Value {
    if users.is_empty() {
        serde_json::json!({ "parse": [] })
    } else {
        serde_json::json!({ "users": users })
    }
}

/// POST one message to the configured channel. The token never leaves this
/// function: no logging, no state, no error text carrying it.
fn discord_post(content: &str) -> Result<(), SendFail> {
    let channel = std::env::var("DISCORD_CHANNEL_ID")
        .map_err(|_| SendFail::Other("DISCORD_CHANNEL_ID is not set".to_string()))?;
    // Pasted secrets keep trailing newlines; an untrimmed id turns the URL
    // into a malformed request and Discord answers a bare 400.
    let channel = notifybot::validate_channel(&channel).map_err(SendFail::Other)?;
    let token = std::env::var("DISCORD_BOT_TOKEN")
        .map_err(|_| SendFail::Other("DISCORD_BOT_TOKEN is not set".to_string()))?;
    let token = token.trim();
    if token.is_empty() {
        return Err(SendFail::Other("DISCORD_BOT_TOKEN is empty".to_string()));
    }
    let users: Vec<String> = notifybot::mention_digits(std::env::var("DISCORD_MENTION").ok().as_deref())
        .map(|digits| vec![digits])
        .unwrap_or_default();
    let body = serde_json::json!({
        "content": content,
        "allowed_mentions": allowed_mentions(&users),
    });
    let url = format!("https://discord.com/api/v10/channels/{channel}/messages");
    // Keep 4xx/5xx as Ok responses so Discord's own rejection body
    // ("Invalid Form Body" plus the field path) reaches the run log instead
    // of a bare status code. send_json sets Content-Type itself.
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder().http_status_as_error(false).build(),
    );
    let response = agent
        .post(&url)
        .header("Authorization", format!("Bot {token}"))
        .send_json(body);
    match response {
        Ok(res) => {
            let code = res.status().as_u16();
            if (200..300).contains(&code) {
                return Ok(());
            }
            if code == 401 || code == 403 {
                return Err(SendFail::Discord(code));
            }
            // The body is Discord's error JSON; it never echoes the token.
            let detail = res
                .into_body()
                .read_to_string()
                .map(|mut text| {
                    text.retain(|c| !c.is_control());
                    text.chars().take(240).collect::<String>()
                })
                .unwrap_or_default();
            Err(SendFail::Other(format!("http {code}: {detail}")))
        }
        Err(other) => Err(SendFail::Other(other.to_string())),
    }
}
#[cfg(test)]
mod tests {
    use super::allowed_mentions;

    /// Discord error 50035: `parse: ["users"]` together with an explicit
    /// `users` list is rejected as mutually exclusive. Each shape must carry
    /// exactly one of the two.
    #[test]
    fn allowed_mentions_never_combines_parse_and_users() {
        let empty = allowed_mentions(&[]);
        assert_eq!(empty, serde_json::json!({ "parse": [] }));
        assert!(empty.get("users").is_none());
        let with = allowed_mentions(&["123".to_string()]);
        assert_eq!(with, serde_json::json!({ "users": ["123"] }));
        assert!(with.get("parse").is_none());
    }
}
