# Svarog Tracer

Native Windows desktop app (pure Rust, `eframe`/`egui`) for tracking gacha banner
statistics across three games:

- **Honkai: Star Rail** — warp fetch history from `starrailstation.com`
- **Genshin Impact** — wish history from `api.paimon.moe`
- **Wuthering Waves** — tracker stats from `wuwatracker.com`

Pick a game, enter a banner ID (or click a current-banner card), and Svarog Tracer
shows a pull-strategy breakdown, a pity chart (total 5★ pulls per pity plus the
per-pity chance), and a copyable summary string. Banner lists, names and images are
discovered automatically; results are cached locally with a configurable TTL.

Everything runs client-side: there is no backend, no account, and no telemetry.
Raw responses are cached under `%LOCALAPPDATA%\svarog-tracer\`.

## Download

Grab the latest `svarog-tracer-vX.Y.Z-windows-x64.zip` from the
[Releases](https://github.com/Ci3t/Svarog-Tracer-App/releases) page, unzip, and run
`svarog-tracer.exe`. No installer, no dependencies.

The app checks GitHub Releases once per launch for a newer version and offers an
in-app update (download, SHA-256 verify, replace, restart). This check can be
ignored per version or deferred to the next launch.

## Build from source

Requires a stable Rust toolchain (edition 2024) and the Windows SDK resource
compiler for the exe icon (the build degrades gracefully without it).

```sh
cargo build --release
# binary: target/release/svarog-tracer.exe
```

Tests run fully offline against fixtures in `tests/fixtures/`:

```sh
cargo test
cargo clippy --all-targets
```

## How updates work

1. On launch, a background thread queries
   `https://api.github.com/repos/Ci3t/Svarog-Tracer-App/releases/latest`
   (no token, 5 s timeout) and compares semver with the running version.
2. If a newer release exists, a dialog offers **Update now**, **Remind me later**,
   or **Skip this version** (the choice is stored in `settings.json` in the app
   data folder).
3. *Update now* downloads the release zip (allow-listed to this repository's
   release URLs, capped at 100 MB), verifies its `.sha256`, replaces the running
   exe safely, and restarts. Any failure keeps the old executable intact.

## Making a release

1. Bump `version` in `Cargo.toml` (the exe metadata and the in-app footer read
   the same value).
2. Commit, then tag and push the tag:
   ```sh
   git tag v0.1.0
   git push origin v0.1.0
   ```
3. The `release.yml` workflow builds `svarog-tracer.exe` on `windows-latest`,
   zips it as `svarog-tracer-vX.Y.Z-windows-x64.zip`, generates the `.sha256`,
   and attaches both to a new GitHub Release.

## Data sources

- HSR: `https://starrailstation.com/api/v1/warp_fetch/{id}` (JSON)
- Genshin: `https://api.paimon.moe/wish?banner={id}` (JSON)
- WuWa: `https://wuwatracker.com/tracker/stats/{id}` (Next.js RSC HTML)

Banner discovery and images are scraped from the same sites. Requests are
rate-limited (at most 2 in flight, ≥1 s apart per host, 60 s back-off after
429/403).

## Disclaimer

Fan-made tool. Not affiliated with, endorsed by, or connected to HoYoverse,
Kuro Games, or any of the games listed. All game names, banner art and images
are property of their respective owners and are used for identification only.
Use of third-party APIs is subject to their own terms.