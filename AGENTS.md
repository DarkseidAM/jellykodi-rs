# AGENTS.md — jellykodi-rs

Hybrid Jellyfin 12 client for CoreELEC: Rust sidecar daemon (`jellykodi-rs`)
+ thin Python Kodi shim (`plugin.video.jellykodi`). This file covers the
testing/CI machinery; see `README.md` for install/architecture and
`e2e/README.md` for the full harness guide.

## E2E harness layout

```text
e2e/
  conftest.py            # fixtures: fake_jellyfin, kodi_home, sidecar, ipc, recorder, run_plugin
  harness/               # headless Kodi world (addon loader + ServiceRunner, sidecar runner,
                         #   IPC client, temp Kodi home, MyVideos150.db helpers, xbmc stubs, recorder)
  fakejellyfin/          # aiohttp fake Jellyfin 12 + fault injection + /__admin control plane
  fixtures/              # fabricated library + committed shape snapshots (shapes/ = strings only)
  tests/                 # Tier 0 host suite (72 tests)
  parity/                # capture_shapes.py (live) + test_parity.py (offline vs committed shapes)
  kodi_container/        # Dockerfile, run.sh, drive.py — real-Kodi-in-Docker JSON-RPC tier
  box/                   # deploy.sh, rollback.sh, smoke.py — live CoreELEC box tier
```

## Run commands

```bash
scripts/e2e.sh tier0    # cargo build + pytest e2e/tests (host black-box suite)
scripts/e2e.sh parity   # pytest e2e/parity (shape-only fake-vs-real parity)
scripts/e2e.sh kodi     # e2e/kodi_container/run.sh (real Kodi in Docker, fake Jellyfin on host)
scripts/e2e.sh box      # e2e/box/deploy.sh + e2e/box/smoke.py (live box, see procedure below)
scripts/e2e.sh all      # tier0 + parity
```

Unit gate (run all of these before claiming done):

```bash
cargo test
cargo test --all-features
cargo clippy --all-targets --all-features -- -D warnings
cargo build --release
python3 -m py_compile plugin.video.jellykodi/default.py plugin.video.jellykodi/service.py \
  plugin.video.jellykodi/context.py plugin.video.jellykodi/version_match.py
python3 tests/test_version_match.py
python3 tests/test_kodi_playback.py
python3 -m pytest e2e/tests -q
python3 -m pytest e2e/parity -q
```

## CI policy and jobs matrix

Two workflows: `.github/workflows/e2e.yml` (the suite) and `release.yml`
(packaging; calls `e2e.yml` on tags and gates on its `gate` job).

| Job | MR / push to main | `v*` tag | Notes |
| --- | --- | --- | --- |
| `rust` | ✅ blocking | ✅ blocking | `cargo test`, `cargo test --all-features`, clippy `-D warnings`, `cargo build` — on `ubuntu-latest` (x86_64) **and** `ubuntu-24.04-arm` (aarch64). |
| `python` | ✅ blocking | ✅ blocking | `py_compile` of the four shim files + `tests/test_version_match.py` + `tests/test_kodi_playback.py`. |
| `host` | ✅ blocking (both arches) | ✅ blocking | `cargo build` + `pytest e2e/tests -q`; on failure, failing tests' `daemon.log` (plus any `*.log` shim/service log in the temp profile) is stashed into `e2e-artifacts/` and uploaded. |
| `parity-offline` | ✅ blocking | ✅ blocking | `pytest e2e/parity -q` against committed shapes — no secrets. |
| `kodi-container` | ✅ runs, non-blocking | ✅ blocking | `continue-on-error` only outside tags; the `gate` job reads the step's real outcome and downgrades it to a warning on MRs. |
| `live-parity` | ❌ skipped | ✅ blocking | Re-captures shapes from the real server (`JF_*` secrets) into `E2E_SHAPES_DIR` and re-runs the parity suite. Also on the weekly schedule / manual dispatch (manual dispatch only from `main`, job behind the `live-parity` environment). Bounded by a 10-minute job timeout. |
| `box` | ❌ skipped | ✅ blocking | Deploy + smoke on the live CoreELEC box (`environment: e2e-box` = human approval gate; delete that line for unattended tag runs). Final qualification stage: runs only after every other tier passes, so a passing smoke commits the trial. Also on manual dispatch with `run_box` from `main` only. |
| `gate` | ✅ | ✅ | `if: always()`; enforces all of the above. On `v*` tags `release.yml`'s build/package/publish is `needs: [e2e]` on this gate — no green gate, no release. |

Policy invariants: only `live-parity` sets `timeout-minutes` (10) — it is
read-only and bounded; the `box` job deliberately has none so its
failure-only rollback step still runs after a failure. No tag-triggered job sets
`continue-on-error`. Release gating is scoped to release-tag runs: on `v*`
tags, `release.yml` packaging and publishing wait on the `e2e` workflow's
`gate` job; pushes to `main` (and PRs) build `-dev` packages ungated
(`test-and-build` whitelists a `skipped` e2e result) while the e2e suite runs
in its own workflow — publishing itself is tag-only.

## Config knobs (optional `config.json` fields, `src/config.rs`)

All `#[serde(default)]` — legacy configs parse unchanged.

| Field | Default | Purpose |
| --- | --- | --- |
| `widget_now_timeout_secs` | `25` | Interactive widget refresh (`REFRESH_WIDGETS`) timeout. |
| `widget_prime_timeout_secs` | `80` | Startup widget prime (`PRIME_WIDGETS`) timeout. |
| `ws_reconnect_initial_ms` | `1000` | Initial WebSocket reconnect backoff (1..3600000 ms). |
| `ws_reconnect_max_ms` | `60000` | Max WebSocket reconnect backoff (1..3600000 ms). |
| `kodisync_publish_delay_secs` | `5` | KodiSyncQueue publish delay subtracted from delta checkpoints (0..3600 s; E2E sets `0` for deterministic delta tests). |

Harness env knobs (names/purposes only, never values): `BOX_SSH_HOST`,
`KODI_RPC_USER`, `KODI_RPC_PASS`, `E2E_BOX_FULL`, `E2E_BOX_WIDGET_BUDGET_SECS`,
`JELLYKODI_E2E_KODI_PORT` (default 8080), `E2E_SHAPES_DIR`, `E2E_VERBOSE`,
`JF_URL`, `JF_TOKEN`, `JF_USER_ID` — full table in `e2e/README.md`.

## `test-util` feature

`tests/ipc_commands.rs` (in-process `ipc::dispatch` integration tests) compiles
only under `--features test-util` (guarded by `#![cfg(feature = "test-util")]`),
so plain `cargo test` stays green and `cargo test --all-features` is what
actually runs those tests. **Always run both.** The feature is off in release
builds; the `jellykodi_rs` lib target exists to support these tests.

## Required GitHub secrets (names only)

`TS_OAUTH_CLIENT_ID` + `TS_OAUTH_SECRET` (a Tailscale OAuth client with the
`auth_keys` write scope and tag `tag:ci`; unlike a 90-day auth key its secret
does not expire — each run mints a short-lived node key), `BOX_SSH_KEY`, `BOX_SSH_HOST`,
`BOX_SSH_HOST_KEY` (a known_hosts line for the box; the job installs it before
SSH and fails if it is missing), `KODI_RPC_USER`, `KODI_RPC_PASS` (box tier),
`JF_URL`, `JF_TOKEN`, `JF_USER_ID` (live parity capture). Never commit their
values.

## Box-tier procedure (backup / deploy / rollback)

Every run is bound to a **fresh** `E2E_DEPLOY_ID` (CI uses
`<run_id>-<run_attempt>`; `deploy.sh` refuses an id whose group directory
already exists) and an `E2E_DEPLOY_TOKEN` recorded in `deploying`; rollback
compares the token when the caller supplies it (manual recovery must too). A
box-wide lock at `/storage/backup/.jellykodi-e2e.lock` (plus a
`.jellykodi-e2e.rollback-claim` file while a rollback owns it) serializes
deploy, smoke and rollback across CI and local runs. Both are created
atomically with `ln`, and every decision runs under a kernel `flock` on
`.jellykodi-e2e.mutex`, so claim creation and removal cannot interleave; the
flock is released automatically if a shell dies. Acquisition uses a bounded
`flock -n` retry (BusyBox-compatible). The files are never reclaimed by age; a
crashed rollback claim requires manual removal. `flock` is required on the box.
A deploy that retains the lock for smoke writes `qualification-pending` into
its group; smoke or rollback removes it, and a cancelled run leaves it plus the
held lock for the next operator to reconcile. Qualification is against the live profile:
rollback discards unrelated library changes made during the trial, and smoke's
Jellyfin reports cannot be retracted. `E2E_HOLD_LOCK_FOR_SMOKE=1` keeps the lock through
smoke; smoke releases it on success, rollback takes it over on failure. Remove
the lock/claim only after confirming that no deploy, smoke or rollback is
active (a rollback can take over a killed run's lock), and suspend new CI and
local box operations until removal is complete. The box job also serializes on
the `e2e-box` concurrency group.

1. `e2e/box/deploy.sh` records the pre-deploy `VideoLibrary.GetMovies` count,
   then **stops Kodi and `killall -9 jellykodi-rs` before copying anything**, so
   the backup is quiescent in a fresh group directory
   `/storage/backup/jellykodi-e2e-<id>/` (`addon.tar`, `MyVideos150.db`
   (+`-wal`), `jellykodi_map.db` (+ sidecars; carries the delta checkpoint),
   `baseline`; `deploying` records the token, `complete` is written last). Then
   it copies the aarch64 binary + shim files (binary is refused unless ELF
   aarch64), starts Kodi, and any failure after the group exists runs
   `rollback.sh` for the same id/token.
2. `e2e/box/smoke.py` asserts behavior: JSON-RPC alive, sidecar up, on-box
   `STATUS` with delta-fresh evidence (sane `library_gen`/`widget_gen` — NOT
   `last_full_sync`-non-null, per the ruled amendment), widget latency within
   budget, movie count ≥ baseline, no new `[jellykodi]` ERROR lines. A present
   IPC tool whose STATUS never answers is a FAIL; the daemon-log fallback is
   only for the explicit no-tool case. The play/stop leg is opt-in via
   `E2E_BOX_FULL=1` (mutates playback on the TV; CI sets it unconditionally on
   `v*` tag runs and `run_box` manual dispatches, both of which mutate TV
   playback); it requires an idle device, correlates the playing file and the
   `reporting_stopped confirmed` log line to the item it opened, and stops only
   the player it started.
3. `e2e/box/rollback.sh` runs on failure (CI `if: failure()`): restores **only
   that deploy id's** group, and only when both `.complete` and `.deploying`
   exist — a build failure or an unrelated run never restores a historical
   backup. It validates the archive before stopping Kodi, restores the Kodi DB
   and mapping DB together (staging-extract + `mv` swap, stale `-wal`/`-shm`
   removed first), and restarts Kodi. Idempotent; a successful restore removes
   `.deploying`; missing group = box untouched, exit 0.

## Hard rule: no real data in git

No real library data, tokens, user ids, item ids, titles, or media file paths
may ever be committed. Parity shapes are `"<json.path>:<type>"` strings with
dynamic keys collapsed to `<key>`, guarded by layered leak checks (capture
aborts on hits; the parity suite self-tests the guard). Keep fixtures
fabricated.
