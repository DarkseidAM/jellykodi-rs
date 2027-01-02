<p align="center">
  <img src="plugin.video.jellykodi/resources/icon.png" width="140" alt="jellykodi-rs logo" />
</p>

# jellykodi-rs

[![E2E](https://github.com/DarkseidAM/jellykodi-rs/actions/workflows/e2e.yml/badge.svg)](https://github.com/DarkseidAM/jellykodi-rs/actions/workflows/e2e.yml)
[![Release](https://github.com/DarkseidAM/jellykodi-rs/actions/workflows/release.yml/badge.svg)](https://github.com/DarkseidAM/jellykodi-rs/actions/workflows/release.yml)
[![Latest Release](https://img.shields.io/github/v/release/DarkseidAM/jellykodi-rs)](https://github.com/DarkseidAM/jellykodi-rs/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](#license)

Hybrid **Jellyfin 12** client for **CoreELEC** (`aarch64`): a Rust sidecar daemon (`jellykodi-rs`) syncs a native Kodi `MyVideos` library and pre-warms home widgets in RAM, while a thin Python add-on (`plugin.video.jellykodi`) serves instant `ListItem`s and handles playback over a Unix socket.

> [!NOTE]
> Not a fork of [jellyfin-kodi](https://github.com/jellyfin/jellyfin-kodi) or [JellyCon](https://github.com/jellyfin/jellycon). Uses its own add-on ID (`plugin.video.jellykodi`) and does not touch legacy add-on data.

## Highlights

- **Native Kodi Library Sync** — Dynamically clones the live schema to stage and atomically swap `MyVideos` databases (Kodi 21 `MyVideos131`, Kodi 22 `MyVideos149`/`150`, Kodi 23 `MyVideos154`; movies, multi-library series merge, boxsets, multi-version `videoversion` rows) tracked via `jellykodi_map.db`, with incremental `KodiSyncQueue` + WebSocket delta updates.
- **Instant RAM-Cached Widgets** — Startup widget priming (`PRIME_WIDGETS`) + background refresh keep home rows responsive, with optimistic stop-time updates to **Continue Watching** before the server poll catches up.
- **Modern Playback Experience** — Resolves `PlaybackInfo` streams, filters out bitmap subtitles from `setSubtitles` to avoid Kodi curl stalls, integrates with **Up Next** (`service.upnext`) plus a built-in next-episode fallback, skips intros, and preserves sticky version selection across episodes.
- **Premature-EOF Protection** — Guards `onPlayBackEnded` against truncated HTTP streams so failed reads do not falsely mark unwatched media complete or skip to the next episode.

## Requirements

- **Jellyfin 12.x** server (tested against **12.4.0**)
- **CoreELEC** on `aarch64` with **Kodi 21** (Omega), **Kodi 22** (Piers), or **Kodi 23** (dynamic `MyVideos131` / `149` / `150` / `154`, Python 3.14-safe) — e.g. Homatics Box R 4K Plus
- **Modern auth only** — `Authorization: MediaBrowser …` (legacy `X-Emby-Token` and `api_key` query auth are **not** used)

## Install (CoreELEC)

### Recommended (auto-updates via repository)

1. Download [`repository.jellykodi-1.0.0.zip`](https://github.com/DarkseidAM/jellykodi-rs/releases/latest) from the latest GitHub Release (or from the [GitHub Pages feed](https://darkseidam.github.io/jellykodi-rs/)).
2. In Kodi: **Add-ons → Install from zip file** → install `repository.jellykodi-1.0.0.zip` once.
3. **Add-ons → Install from repository → JellyKodi Repository → Video add-ons → jellykodi**.
4. Open **jellykodi** settings and run **Setup wizard (discover server / sign in)**:
   - Pick a server found by UDP discovery on the LAN or enter the server URL manually.
   - Sign in with **Quick Connect** (open **Settings → Quick Connect** in an already signed-in Jellyfin client such as Jellyfin Web and enter the code shown in Kodi), or with username/password.
   - Plain `http://` on a private LAN is allowed only after a warning; the password is used once and not saved, so the daemon will not auto-reauthenticate over that server. For password sign-in over HTTPS (and loopback HTTP), credentials are kept for reactive re-auth. Quick Connect stores only a token (no username or app password); if that token is revoked, re-run the setup wizard.
   - The wizard writes `config.json` and restarts `jellykodi-rs` immediately.
   - Manual fields remain available: **Server URL** (e.g. `https://jellyfin.example`, no `/emby` prefix), **User ID**, **Access token** (can be copied from JellyCon `auth.json` if migrating), optional **Device ID**, then **Save and restart service**.
5. Optional **Playback** toggles in settings: **Skip intros**, **Play next episode**, **Ask before resuming**, and **Ask to select version**.

> [!IMPORTANT]
> On a fresh install, **Server URL** defaults to the placeholder `https://jellyfin.example.com`. The service waits for a complete config instead of crash-looping; use the setup wizard (or fill the manual fields and select **Save and restart service**) before sync or playback will work.

Changing the server address in the setup wizard keeps the existing library database. If the server ID and user match, stored art URLs are rewritten to the new address and normal delta sync continues. If a different server or user is selected, the wizard asks for confirmation first and the current library stays in place until a staged full resync succeeds; the existing `.jellykodi.bak` backup is kept.

Kodi automatically pulls newer `plugin.video.jellykodi` releases from `https://darkseidam.github.io/jellykodi-rs/` on update checks.

### One-shot zip (no auto-update)

Install `plugin.video.jellykodi-<version>.zip` directly from [Releases](https://github.com/DarkseidAM/jellykodi-rs/releases) instead of steps 1–3.

## Widgets, Actions & Context Menu

Point Arctic / `skinshortcuts` widget paths at `plugin://plugin.video.jellykodi/?mode=widget&type=<name>`:

```text
plugin://plugin.video.jellykodi/?mode=widget&type=continue_watching
plugin://plugin.video.jellykodi/?mode=widget&type=next_up
plugin://plugin.video.jellykodi/?mode=widget&type=recently_added_movies
plugin://plugin.video.jellykodi/?mode=widget&type=recently_added_episodes
```

> [!TIP]
> Snapshot your `skinshortcuts` JSON before editing widget paths so you can roll back easily.

<details>
<summary>All supported widget types, plugin routes, and context actions</summary>

| Widget `type=` | Description / Aliases |
| --- | --- |
| `continue_watching` | Merged resume + next up (`resume`) |
| `next_up` | TV Next Up (`tv_next_up`) |
| `in_progress_movies` | In-progress movies (`movies_in_progress`) |
| `in_progress_episodes` | In-progress episodes (`tv_in_progress`) |
| `recently_added_movies` | Recently added movies (`recent_movies`) |
| `recently_added_episodes` | Recently added episodes (`recent_episodes`) |
| `recent_all` | Combined recent items |
| `favorites_movies`, `favorites_shows` | Favorite movies / TV shows |
| `favorites_all`, `favorite_collections` | All favorites (`favorites`) / favorite collections |
| `movie_recommendations` | Jellyfin movie recommendations (falls back to random picks when empty) |
| `random_movies`, `random_tvshows`, `random_all` | Random picks |
| `unplayed_movies` | Unplayed movies |
| `collections`, `cast` | Boxsets / cast recommendations |

| Plugin URL | Action |
| --- | --- |
| `plugin://plugin.video.jellykodi/` or `?mode=root` | Root browse menu (libraries, collections, favorites, recent/continue/next up, search) |
| `plugin://plugin.video.jellykodi/?mode=browse&type=collections&start=0&limit=100` | Paged list of all collections (BoxSets) |
| `plugin://plugin.video.jellykodi/?mode=browse&type=favorites&kind=all\|movies\|shows\|collections` | Paged favorites list |
| `plugin://plugin.video.jellykodi/?mode=browse&type=library&id=<view-id>` | Paged contents of a Jellyfin library view |
| `plugin://plugin.video.jellykodi/?mode=browse&id=<id>` | Browse a Jellyfin folder / series / season |
| `plugin://plugin.video.jellykodi/?mode=setup_wizard` | Discover server / Quick Connect / username-password setup |
| `plugin://plugin.video.jellykodi/?mode=resync` | Queue a full `MyVideos` library resync |
| `plugin://plugin.video.jellykodi/?mode=refresh_widgets` | Rebuild cached widgets immediately |
| `plugin://plugin.video.jellykodi/?mode=search` | Search Jellyfin items (`&q=` optional) |
| `plugin://plugin.video.jellykodi/?mode=status` | Display daemon `STATUS` JSON dialog |
| `plugin://plugin.video.jellykodi/?mode=reload_skin` | Trigger Kodi `ReloadSkin()` |

Right-clicking a `plugin.video.jellykodi` item opens **JellyKodi actions** ([`context.py`](plugin.video.jellykodi/context.py)): **Play version...**, **Mark watched**, and **Add favorite**.

</details>

## Architecture

```mermaid
flowchart LR
    Kodi["Kodi UI / Skin"] -->|"plugin:// calls"| Default["default.py / context.py"]
    Service["service.py (supervises daemon + xbmc.Player)"] <-->|"Unix socket (jellykodi.sock)"| Daemon["jellykodi-rs (Tokio)"]
    Default <-->|"Unix socket (WIDGET, PLAY, BROWSE...)"| Daemon
    Daemon <-->|"HTTP/1.1 + WebSocket + KodiSyncQueue"| JF["Jellyfin 12 Server"]
    Daemon -->|"Atomic stage & swap"| DB["MyVideos131/149/150/154.db + jellykodi_map.db"]
```

| Component | Role |
| --- | --- |
| `jellykodi-rs` (`src/`) | Rust sidecar: HTTP/1.1 + WebSocket (`MediaBrowser` auth + KeepAlive), `KodiSyncQueue` delta poll, RAM widget cache, staging `MyVideos` builder, `PlaybackInfo` resolver, session progress reporting. |
| `plugin.video.jellykodi` (`default.py`, `service.py`, `context.py`, `version_match.py`) | Thin Python shim: renders `ListItem`s, supervises `jellykodi-rs`, owns the single `xbmc.Player` + `UpNextMonitor`, handles intro skip and sticky multi-version playback. |
| [`systemd/jellykodi-rs.service`](systemd/jellykodi-rs.service) | Optional systemd unit to pre-start the daemon before `kodi.service` (by default `service.py` launches and supervises the binary). |

Daemon paths and optional tuning knobs (`widget_now_timeout_secs`, `widget_prime_timeout_secs`, `ws_reconnect_initial_ms`, `ws_reconnect_max_ms`, `reauth_initial_backoff_ms`, `reauth_max_backoff_ms`, `username`, `app_password`, `token_cache_path`, `kodisync_publish_delay_secs`, `ipc_allow_other_uid`) live in `config.json` inside the add-on profile directory (`/storage/.kodi/userdata/addon_data/plugin.video.jellykodi/config.json`) — see [`src/config.rs`](src/config.rs) and [`e2e/README.md`](e2e/README.md#config-knobs-all-optional-backward-compatible).

## Development & Testing

[`rust-toolchain.toml`](rust-toolchain.toml) automatically pins Rust **1.100.0** (edition 2024) with `clippy`, `rustfmt`, `aarch64-unknown-linux-gnu`, and `x86_64-unknown-linux-gnu`:

```bash
# Build native or CoreELEC aarch64 release binary
cargo build --release
cargo build --release --target aarch64-unknown-linux-gnu
```

### Unit & E2E verification

End-to-end verification lives in `e2e/` — a simulation harness plus shape-only Jellyfin parity checks. See [`e2e/README.md`](e2e/README.md) for fixture layout, config knobs, and the **no-real-data** rule.

```bash
# Unit & lint gate
cargo test
cargo test --all-features          # includes test-util-gated IPC integration tests
cargo clippy --all-targets --all-features -- -D warnings
python3 -m py_compile plugin.video.jellykodi/default.py plugin.video.jellykodi/service.py \
  plugin.video.jellykodi/context.py plugin.video.jellykodi/version_match.py
python3 tests/test_version_match.py
python3 tests/test_kodi_playback.py
python3 tests/test_release_scripts.py

# End-to-end suites (requires: pip install -r e2e/requirements.txt)
scripts/e2e.sh tier0    # host black-box suite: real daemon + real addon Python vs fake Jellyfin
scripts/e2e.sh parity   # offline shape-only fake-vs-real Jellyfin parity (no values, no secrets)
scripts/e2e.sh kodi     # real Kodi in Docker JSON-RPC tier
scripts/e2e.sh box      # isolated temp-process CoreELEC box check (no live Kodi/TV mutation)
scripts/e2e.sh all      # tier0 + parity
```

### CI & Release Policy

| Trigger | Checks Run | Packaging / Release |
| --- | --- | --- |
| **PR / push to `main`** | Rust + clippy (`x86_64` & `aarch64`), Python unit, host E2E (`x86_64` & `aarch64`), offline parity, `kodi-container` (warning-only outside tags) | Builds `-dev` add-on & repository artifacts (`release.yml`) |
| **`v*` tag** | All of the above **blocking** + `live-parity` (re-captures real-server shapes) + `box` (isolated CoreELEC check) via `e2e.yml`'s `gate` job | Publishes GitHub Release + deploys repository feed to GitHub Pages |
| **Weekly schedule / `workflow_dispatch`** | `live-parity` (weekly & `main` dispatch); `box` (`main` dispatch with `run_box=true`) | Optional GitHub Pages publish via `publish_pages=true` |

## License

MIT
