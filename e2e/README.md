# E2E Simulation Harness

Three-tier end-to-end simulation for jellykodi-rs, plus a shape-parity check
against the real Jellyfin 12 server. Everything runs headless on the host
except the two tiers that explicitly say otherwise (real-Kodi container, live
CoreELEC box).

## Tiers and commands

All tiers are driven by `scripts/e2e.sh <tier>` from the repo root:

| Command | What it runs | What it proves |
| --- | --- | --- |
| `scripts/e2e.sh tier0` | `cargo build` + `python3 -m pytest e2e/tests -q` | The **host black-box suite** (61 tests): the real daemon binary and the real addon Python (`default.py`/`service.py`) run headless against the fake Jellyfin. Covers full sync (`MyVideos150.db` correctness: multi-library series merged into one `tvshow`, multi-version rows in `videoversion`/`videoversiontype`, boxset links, `version.idVersion` 150), delta sync (`KodiSyncQueue` played/unplayed, additions, removals, lowercase `/getItems` fallback, 404-deletes-mapping, fast WebSocket reconnect), `EVENT stopped` optimistic Continue Watching, `PLAY` source resolution + Up Next payload, playback reporting with session guards, daemon restart / offline / timeout resilience, widget behaviour, and every documented IPC command over the real Unix socket. |
| `scripts/e2e.sh parity` | `python3 -m pytest e2e/parity -q` | **Shape-only fake-vs-real parity** (13 tests): the fake Jellyfin must produce every shape entry the real Jellyfin 12 server produced (missing entries fail; extra fake entries only warn). Shapes are `"<json.path>:<type>"` strings — **never values**. |
| `scripts/e2e.sh kodi` | `bash e2e/kodi_container/run.sh` | **Real-Kodi-in-Docker tier**: builds a tier image, runs the fake Jellyfin and real Kodi as containers on a dedicated bridge network (only Kodi's webserver is published, on host loopback), waits (bounded) for `JSONRPC.Version`, then drives Kodi over JSON-RPC (`drive.py`). Teardown removes only the containers/network this run created; the machine's production Docker stack is untouched. |
| `scripts/e2e.sh box` | `bash e2e/box/deploy.sh` + `python3 e2e/box/smoke.py` (one `E2E_DEPLOY_ID`) | **Live CoreELEC box tier**: backup-then-deploy of the add-on onto the real set-top box over SSH, then behavioral smoke checks. Any deploy/smoke failure runs `e2e/box/rollback.sh` for that same deploy id. |
| `scripts/e2e.sh all` | tier0 + parity in one pytest pass | The host-provable subset (no Docker, no box). |

Unit-level checks that gate every change (also run in CI):

```bash
cargo test
cargo test --all-features
cargo clippy --all-targets --all-features -- -D warnings
python3 -m py_compile plugin.video.jellykodi/default.py plugin.video.jellykodi/service.py \
  plugin.video.jellykodi/context.py plugin.video.jellykodi/version_match.py
python3 tests/test_version_match.py
python3 tests/test_kodi_playback.py
```

### `test-util` cargo feature

`tests/ipc_commands.rs` exercises `ipc::dispatch` in-process (the same
commands Tier 0 asserts over the real socket). It compiles only with the
`test-util` feature (guarded by `#![cfg(feature = "test-util")]`), so plain
`cargo test` stays green — and `cargo test --all-features` is required to
actually run it. In CI both are always run.

## Layout

```text
e2e/
  conftest.py            # fixtures: fake_jellyfin, kodi_home, sidecar, ipc, recorder, run_plugin
  harness/               # headless Kodi world
    addon.py             #   fresh-module addon loader + ServiceRunner (real service.py, real Popen)
    sidecar.py           #   builds & runs the real jellykodi-rs daemon against the fake
    ipc.py               #   IPC client for the daemon's Unix socket
    kodi_home.py         #   temp Kodi profile layout (userdata/Database/temp/addons)
    kodi_db.py           #   MyVideos150.db creation + read-only query helpers
    kodi_stubs/          #   fake xbmc/xbmcaddon/xbmcgui/xbmcplugin/xbmcvfs
    recorder.py          #   behaviour records (items rendered, dialogs shown, settings read)
  fakejellyfin/          # aiohttp fake Jellyfin 12 + fault injection + /__admin control plane
  fixtures/
    library.py           # fabricated library (movies, multi-library series, multi-version, boxsets…)
    shapes/              # committed real-server shape snapshots (shape strings only)
  tests/                 # Tier 0 host suite (61 tests)
  parity/                # capture_shapes.py (live capture) + test_parity.py (offline comparison)
  kodi_container/        # Dockerfile, run.sh, drive.py — real-Kodi-in-Docker tier
  box/                   # deploy.sh, rollback.sh, smoke.py — live CoreELEC box tier
```

## How to add a test

Put it in `e2e/tests/` (Tier 0) and compose the standard fixtures:

- `fake_jellyfin` (session-scoped) — the running fake server; `.base_url` is
  what the sidecar talks to.
- `kodi_home` — a fresh temp Kodi profile per test with a schema-correct
  `MyVideos150.db` already created (short-lived temp root: Unix sockets cap
  `sun_path` at 108 bytes, so pytest's deep `tmp_path` cannot host the
  socket path).
- `sidecar` — a real `jellykodi-rs` process, built and started against the
  fake, stopped on teardown. `E2E_VERBOSE=1` turns its `RUST_LOG` to debug.
- `ipc` — send an IPC command over the daemon's real socket
  (`ipc("STATUS")`, `ipc("WIDGET continue_watching")`, …).
- `recorder` — what the addon actually did (plain lists/dicts, deliberately
  not `unittest.mock`).
- `run_plugin` — runs `default.py` headless with a query string. It loads a
  **fresh module per invocation** because `default.py` binds `HANDLE` and
  `ADDON` at import time.

**Failure artifacts:** when a test fails, `e2e/conftest.py` copies that test's
`daemon.log` (plus any other `*.log` in the temp profile, e.g. a shim/service
log when present) into `e2e-artifacts/<test-id>/` *before* the temp Kodi home
is deleted. `e2e-artifacts/` is gitignored and cleared at session start; the
CI `host` job uploads exactly that directory (`actions/upload-artifact`) on
failure.

**Mutating the fake:** use the `/__admin` control plane (`/__admin/reset`,
`/__admin/mutate`, `/__admin/ws`, `/__admin/ws/close`, `/__admin/fault`,
`/__admin/faults/clear`, `/__admin/requests`, `/__admin/state`). The fake is
shared across the session, so **reset hygiene matters**: a test that mutates
state must `POST /__admin/reset` (and `/__admin/faults/clear` if it injected
faults) in fixture setup *and* teardown so nothing leaks into the next test.

**Asserting on the databases:** use the read-only helpers in
`e2e/harness/kodi_db.py` — `rows(db, sql, params)` / `scalar(db, sql, params)`
open the DB in `mode=ro`. Assert library state on
`kodi_home.database / "MyVideos150.db"` and daemon mapping state on
`kodi_home.profile / "jellykodi_map.db"` (the `map` table: item ↔ Kodi ids).

## Config knobs (all optional, backward compatible)

Five optional `Config` fields (`src/config.rs`) tune harness-relevant
behaviour. They are `#[serde(default)]` — a legacy `config.json` without them
parses unchanged and gets the production defaults:

| `config.json` field | Default | Purpose |
| --- | --- | --- |
| `widget_now_timeout_secs` | `25` | Timeout for the interactive widget refresh (`REFRESH_WIDGETS`). |
| `widget_prime_timeout_secs` | `80` | Timeout for the startup widget prime (`PRIME_WIDGETS`). |
| `ws_reconnect_initial_ms` | `1000` | Initial WebSocket reconnect backoff. |
| `ws_reconnect_max_ms` | `60000` | Maximum WebSocket reconnect backoff. |
| `kodisync_publish_delay_secs` | `5` | KodiSyncQueue publish delay subtracted from delta checkpoints. The E2E config sets it to `0` so delta tests are deterministic; production keeps the 5 s default via serde. |

## Harness environment variables

Names and purposes only — never commit real values:

| Variable | Read by | Purpose |
| --- | --- | --- |
| `BOX_SSH_HOST` | `e2e/box/deploy.sh`, `rollback.sh`, `smoke.py` | Tailscale address of the CoreELEC box (required for the box tier). |
| `E2E_DEPLOY_ID` | `e2e/box/*`, `scripts/e2e.sh box` | Binds one run's backup group directory, smoke baseline and rollback. CI uses `<run_id>-<run_attempt>`; local runs default to a timestamp. `deploy.sh` refuses an id whose group already exists, and `rollback.sh` requires the id (no "newest backup" selection). |
| `E2E_DEPLOY_TOKEN` | `e2e/box/deploy.sh`, `rollback.sh`, `scripts/e2e.sh box` | Per-invocation token written into `deploying`. `rollback.sh` compares it only when supplied; manual recovery should pass the value from the group's `deploying` file. `scripts/e2e.sh box` regenerates it every run. |
| `E2E_HOLD_LOCK_FOR_SMOKE` | `e2e/box/deploy.sh`, `smoke.py`, `scripts/e2e.sh box` | `1` keeps the box lock held after a successful deploy; a passing smoke releases it, a failing smoke leaves it for rollback to take over. Set by CI and `scripts/e2e.sh box`. |
| `KODI_RPC_USER` / `KODI_RPC_PASS` | `e2e/box/*` | Kodi webserver JSON-RPC credentials (box tier). |
| `E2E_BOX_FULL` | `e2e/box/smoke.py` | `1` enables the play/stop leg, which mutates playback on the user's TV (opt-in for local runs; the read-only subset runs alone by default). CI sets it unconditionally on `v*` tag runs **and** `run_box` manual dispatches — both mutate TV playback. |
| `E2E_BOX_WIDGET_BUDGET_SECS` | `e2e/box/smoke.py` | Widget latency budget for the box smoke (default `10`). |
| `JELLYKODI_E2E_KODI_PORT` | `e2e/kodi_container/run.sh` | Host loopback port for real-Kodi JSON-RPC in the container tier (default `8080`). |
| `JELLYKODI_E2E_NETWORK` | `e2e/kodi_container/run.sh` | Docker bridge network for the container tier (default `jellykodi-e2e-net`; the fake runs in a container on it, never on a host interface). |
| `JELLYKODI_E2E_FAKE_CONTAINER` | `e2e/kodi_container/run.sh` | Container name for the tier's fake Jellyfin (default `jellykodi-e2e-fake`; also the hostname the sidecar resolves). |
| `E2E_SHAPES_DIR` | `e2e/parity/test_parity.py` | Where to load real-server shapes from; unset means the committed `e2e/fixtures/shapes/`. Live re-capture writes via `capture_shapes.py --out` (CI passes `--out $E2E_SHAPES_DIR`, making the two coincide). |
| `E2E_VERBOSE` | `e2e/harness/sidecar.py` | `1` → `RUST_LOG=debug` on the spawned daemon. |
| `JF_URL` / `JF_TOKEN` / `JF_USER_ID` | `e2e/parity/capture_shapes.py` | Real Jellyfin server endpoint + credentials for live shape capture. `JF_USER_ID` is optional (first `/Users` entry) but pins the sampled library. |
| `E2E_SEGMENT_SCAN_LIMIT` | `e2e/parity/capture_shapes.py` | Episodes probed for a segmented one (default `50`). Jellyfin exposes segments only per item, so a full scan is one request per episode; the fallback is recorded on stderr. |

## The hard rule: no real data, ever

**No real library data, tokens, user ids, item ids, titles, or media file
paths may ever be committed.** The parity tier captures **shapes only**: a key
is collapsed to a `<key>` placeholder whenever its name or value looks
dynamic, and committed shapes are `"<json.path>:<type>"` strings — never
values. Layered leak guards enforce this: the capture script runs a denylist
leak check that aborts on any hit (`assert_no_leaks`), and `test_parity.py`
ends with a leak-guard self-test on fabricated data so the machinery cannot
rot silently offline. The Tier 0 fake library (`e2e/fixtures/library.py`) is
entirely fabricated for the same reason.

## Box tier: backup, deploy, smoke, rollback

`e2e/box/deploy.sh` is **backup-then-deploy**, bound to one `E2E_DEPLOY_ID`, in
this order:

1. Record the pre-deploy `VideoLibrary.GetMovies` count (JSON-RPC baseline).
2. Claim a **fresh** group directory
   `/storage/backup/jellykodi-e2e-<id>/` (an existing directory is a hard
   error, so ids are single-use), write the invocation token to `deploying`,
   then stop Kodi and `killall -9 jellykodi-rs` (the running binary is held
   open — without this, `scp` fails with "Text file busy") and copy, while both
   writers are stopped: `addon.tar`, `MyVideos150.db` (+`-wal`), the daemon's
   `jellykodi_map.db` (+ sidecars, carrying the delta checkpoint), and
   `baseline`. Artifacts are assembled in an empty hidden directory and
   `complete` is written last.
3. Copy the new binary + `addon.xml` + the four `.py` files, `chmod +x`, start
   Kodi, wait (bounded) for the unit to go active. The binary is refused early
   unless it is ELF aarch64. Any failure after the group exists restores that
   same id/token automatically.

`e2e/box/smoke.py` then asserts behaviour, never versions: SSH auth works,
`JSONRPC.Version` answers, Kodi is active and the sidecar is up, on-box `STATUS`
reports `online=true` / `last_error=null` / `needs_restart=false` plus
**delta-fresh evidence** (sane `library_gen`/`widget_gen` — a non-null
`last_full_sync` is deliberately *not* required: that timestamp lives in daemon
memory and a deploy restart runs delta catch-up), `WIDGET continue_watching`
answers within the latency budget, the movie count is not below the recorded
baseline, and no new `[jellykodi]` ERROR lines appear. A present IPC tool that
cannot produce a valid `STATUS` reply is a FAIL; the daemon-log fallback only
covers the explicit no-tool case. With `E2E_BOX_FULL=1` it requires an idle
device, plays one item discovered from the box's own library, correlates the
playing file to that item, stops only that player, and confirms a
`Sessions/Playing/Stopped` report for that item and play session reached
Jellyfin. A missing baseline for a named deployment is a FAIL, and `STATUS` is
polled until the daemon reports ready (bounded by `--status-timeout`).

`e2e/box/rollback.sh` is the **failure safety net** (the CI `if: failure()` step
and the local `scripts/e2e.sh box` handler): it restores **only the group for
the given `E2E_DEPLOY_ID`**, and only when both `complete` and `deploying`
exist — a build failure, a reused id or an unrelated run never rewinds a
historical backup. The invocation token is compared **only when
`E2E_DEPLOY_TOKEN` is supplied**; the automatic paths always supply it, and
manual recovery must too:

```bash
E2E_DEPLOY_ID=<id> \
E2E_DEPLOY_TOKEN="$(ssh <box> cat /storage/backup/jellykodi-e2e-<id>/deploying)" \
  bash e2e/box/rollback.sh
```

It stages and verifies the add-on archive and DB files before stopping Kodi,
installs them with `mv` (no truncated destination), drops stale `-wal`/`-shm`,
and starts Kodi only after the consistent set is in place. If live files were
already changed when a restore fails, Kodi is left stopped with the marker
retained (rerun to retry). An incomplete group only restarts Kodi and is
removed; a missing group exits 0.

`deploy.sh` and `rollback.sh` also take a **box-wide lock**
(`/storage/backup/.jellykodi-e2e.lock`, plus a
`/storage/backup/.jellykodi-e2e.rollback-claim` file while a rollback owns it)
so CI and local runs cannot interleave writers on one box. Both files are
created atomically with `ln`, and every lock/claim decision runs under a kernel
`flock` (`/storage/backup/.jellykodi-e2e.mutex`), so claim creation and lock
removal cannot interleave and the flock is released automatically if a shell
dies. Acquisition uses a bounded `flock -n` retry, so BusyBox's applet is
sufficient; `flock` must exist on the box. The files are never reclaimed by
age; a claim left by a crashed rollback requires manual removal. The automated
paths (CI and `scripts/e2e.sh box`) set
`E2E_HOLD_LOCK_FOR_SMOKE=1`, so deploy retains the lock through smoke; a passing
smoke releases it, and a failing smoke leaves it for rollback to take over via
the same id/token. For a direct `deploy.sh` + `smoke.py` pair, export the same
nonempty `E2E_DEPLOY_ID` and `E2E_DEPLOY_TOKEN` **and** export
`E2E_HOLD_LOCK_FOR_SMOKE=1` before both commands (deploy's generated defaults
stay inside its own process), or use `scripts/e2e.sh box`, which exports all
three. If a run is killed and leaves the lock/claim behind, remove them only
after confirming that no deploy, smoke or rollback is still active (a rollback
can take over a killed run's lock), and suspend new CI and local box operations
until removal is complete. The `.jellykodi-e2e.mutex` file can stay in place;
it holds no state.

A deploy that retains the lock for smoke writes `qualification-pending` into
its group; a passing smoke (or a rollback) removes it. If a run is cancelled
after deploy, the lock stays held and the marker remains: run `rollback.sh`
with that id/token to restore the group (it removes the marker), or — after
verifying the candidate — remove the marker and lock manually. A new deployment
is blocked until then.

Qualification runs against the **live profile**: rollback restores the
pre-trial Kodi DB and mapping DB, so unrelated library changes made during the
trial are discarded. Full smoke's playback reports reach Jellyfin and cannot be
retracted. Use an idle device and avoid library changes during the run.

## Shim fixes that landed with the harness

`plugin.video.jellykodi/*` is unmodified except for these three fixes the
harness surfaced:

1. Version-dialog cancel now ends the directory via `_fail_dir()` — never
   `Dialog()` from a widget/plugin directory context (SIGSEGV on Back).
2. Up Next notify is gated on `System.HasAddon(service.upnext)` — the whole
   round trip (send *and* payload consumption) is skipped when Up Next is not
   installed.
3. The daemon respawn path closes its log handles (`_close_daemon_log`) —
   exactly one live `daemon.log` handle per daemon spawn, closed before a
   respawn reassigns it and at service exit.
