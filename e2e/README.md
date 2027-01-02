# E2E Simulation Harness

Three-tier end-to-end simulation for jellykodi-rs, plus a shape-parity check
against the real Jellyfin 12 server. Everything runs headless on the host
except the real-Kodi container tier; the box tier runs an isolated temp daemon
runtime on the CoreELEC box while faking both Kodi APIs and Jellyfin — the
candidate never writes to or controls the live Kodi install, profile,
databases, socket, service, or TV. Before/after the run it reads only live
Kodi service state/PID, the live addon binary checksum, and live DB stat
metadata (read access is required; missing addon binary or all DB stat
evidence fails the run) to prove the service PID/state and addon checksum are
unchanged; live DB stat changes are reported as possible user/Kodi activity
and tolerated.

## Tiers and commands

All tiers are driven by `scripts/e2e.sh <tier>` from the repo root:

| Command | What it runs | What it proves |
| --- | --- | --- |
| `scripts/e2e.sh tier0` | `cargo build` + `python3 -m pytest e2e/tests -q` | The **host black-box suite** (141 tests): the real daemon binary and the real addon Python (`default.py`/`service.py`) run headless against the fake Jellyfin. Covers full sync (`MyVideos150.db` correctness: multi-library series merged into one `tvshow`, multi-version rows in `videoversion`/`videoversiontype`, boxset links, `version.idVersion` 150), delta sync (`KodiSyncQueue` played/unplayed, additions, removals, lowercase `/getItems` fallback, 404-deletes-mapping, fast WebSocket reconnect), `EVENT stopped` optimistic Continue Watching, `PLAY` source resolution + Up Next payload, playback reporting with session guards, root browse menu + paged collections/favorites/libraries, daemon restart / offline / timeout resilience, widget behaviour, and every documented IPC command over the real Unix socket. |
| `scripts/e2e.sh parity` | `python3 -m pytest e2e/parity -q` | **Shape-only fake-vs-real parity** (23 tests): the fake Jellyfin must produce every shape entry the real Jellyfin 12 server produced (missing entries fail; extra fake entries only warn). Shapes are `"<json.path>:<type>"` strings — **never values**. |
| `scripts/e2e.sh kodi` | `bash e2e/kodi_container/run.sh` | **Real-Kodi-in-Docker tier**: builds a tier image, runs the fake Jellyfin and real Kodi as containers on a dedicated bridge network (only Kodi's webserver is published, on host loopback), waits (bounded) for `JSONRPC.Version`, then drives Kodi over JSON-RPC (`drive.py`). Teardown removes only the containers/network this run created; the machine's production Docker stack is untouched. |
| `scripts/e2e.sh box` | `scripts/e2e.sh box` (set `BINARY=<path>` to pin a binary; see below) | **Isolated CoreELEC box tier**: starts the candidate aarch64 daemon as a sandboxed `nobody` systemd transient unit in a fresh `/tmp` temp directory on the box, against a runner-hosted fake Jellyfin (SSH reverse tunnel) and fake Kodi APIs (existing `xbmc*` stubs), with temp config/socket/DB/staging/map paths. Proves the candidate runs on the real CoreELEC device without modifying or playing on the live Kodi installation. |
| `scripts/e2e.sh all` | tier0 + parity in one pytest pass | The host-provable subset (no Docker, no box). |

**Box tier binary selection:** `scripts/e2e.sh box` uses `$BINARY` when set. Otherwise it prefers an existing `target/aarch64-unknown-linux-gnu/release/jellykodi-rs`, falling back to `target/release/jellykodi-rs` only when that cross-target artifact is absent. An older cross-target artifact therefore wins over a newly built release binary — set `BINARY=/path/to/jellykodi-rs scripts/e2e.sh box` to test the exact artifact you intend (it must be an ELF aarch64 binary). You can also bypass the wrapper with `python3 e2e/box/isolated.py --binary <path>`.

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
  tests/                 # Tier 0 host suite (141 tests)
  parity/                # capture_shapes.py (live capture) + test_parity.py (offline comparison)
  kodi_container/        # Dockerfile, run.sh, drive.py — real-Kodi-in-Docker tier
  box/                   # isolated.py — isolated remote-daemon CoreELEC box tier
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
| `ws_reconnect_initial_ms` | `1000` | Initial WebSocket reconnect backoff (1..3600000 ms). |
| `ws_reconnect_max_ms` | `60000` | Maximum WebSocket reconnect backoff (1..3600000 ms). |
| `kodisync_publish_delay_secs` | `5` | KodiSyncQueue publish delay subtracted from delta checkpoints (0..3600 s). The E2E config sets it to `0` so delta tests are deterministic; production keeps the 5 s default via serde. |

## Harness environment variables

Names and purposes only — never commit real values:

| Variable | Read by | Purpose |
| --- | --- | --- |
| `BOX_SSH_HOST` | `e2e/box/isolated.py` | Tailscale address of the CoreELEC box (required for the box tier). |
| `BOX_SSH_USER` | `e2e/box/isolated.py` | SSH user for the box — must be `root` (default `root`); root is required for transient systemd units, chown, and the root-only `/run` global lock. |
| `JELLYKODI_E2E_KODI_PORT` | `e2e/kodi_container/run.sh` | Host loopback port for real-Kodi JSON-RPC in the container tier (default `8080`). |
| `JELLYKODI_E2E_NETWORK` | `e2e/kodi_container/run.sh` | Docker bridge network for the container tier (default `jellykodi-e2e-net`; the fake runs in a container on it, never on a host interface). |
| `JELLYKODI_E2E_FAKE_CONTAINER` | `e2e/kodi_container/run.sh` | Container name for the tier's fake Jellyfin (default `jellykodi-e2e-fake`; also the hostname the sidecar resolves). |
| `E2E_SHAPES_DIR` | `e2e/parity/test_parity.py` | Where to load real-server shapes from; unset means the committed `e2e/fixtures/shapes/`. Live re-capture writes via `capture_shapes.py --out` (CI passes `--out $E2E_SHAPES_DIR`, making the two coincide). |
| `E2E_VERBOSE` | `e2e/harness/sidecar.py` | `1` → `RUST_LOG=debug` on the spawned daemon. |
| `JF_URL` / `JF_TOKEN` / `JF_USER_ID` | `e2e/parity/capture_shapes.py` | Real Jellyfin server endpoint + credentials for live shape capture. `JF_URL` must be `https://` when `JF_TOKEN` is sent in the Authorization header. `JF_USER_ID` is optional (first `/Users` entry) but pins the sampled library. |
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
entirely fabricated for the same reason, and fabricated play history there is
how the fake reproduces real DTO *types* (for example the
`UserData.LastPlayedDate:str` leaf on a re-queued `/Shows/NextUp` item) without
ever using a real timestamp.

## Box tier: isolated remote-daemon test

`e2e/box/isolated.py` is a **non-mutating** CoreELEC check. It runs the candidate
aarch64 daemon as a separate temp process, never deploying into or driving the
live Kodi install:

0. Before starting the candidate it snapshots live Kodi service state/PID, the
   live addon binary checksum, and live DB stat metadata read-only (and repeats
   the snapshot after cleanup). It requires read access to those paths and fails
   if the addon binary or all live DB stat evidence is missing.
1. Allocates a fresh root-owned `mktemp -d /tmp/jellykodi-e2e-*` directory
   while immediately holding a global box-run lock (`/run/jellykodi-e2e-global.lock`
   in root-only `/run`; a second concurrent run fails `BUSY`, and admission also
   fails `BUSY` if any existing staging dir's daemon or bridge unit is active or
   its systemd status is unavailable, so a dropped holder cannot allow overlap)
   and an exclusive
   `flock` on the fresh
   directory through a persistent SSH holder during setup (released before the
   bridge starts; the bridge unit then atomically acquires the global lock for
   its lifetime), then copies the
   aarch64 binary, a generated `config.json`, and an empty generated
   `MyVideos150.db` into its `run/` subtree (`run/` is mode `0711` owned by
   nobody so the distinct bridge identity can traverse to the socket) and starts
   it as a sandboxed transient `systemd-run` unit as uid/gid 65534 with
   `ProtectSystem=strict`, `ProtectHome=yes`, `NoNewPrivileges=yes`,
   `PrivateTmp=yes`, `InaccessiblePaths=/storage/.kodi /storage/backup`,
   `BindPaths=<host-temp>/run:/tmp/run` (private `/tmp` + only this run's dir
   mounted at `/tmp/run`), `RuntimeMaxSec=300`, and `ExecStopPost` cleanup.
   Every daemon path (`socket_path`, `kodi_db_dir`, `staging_dir`, `map_db_path`,
   `daemon.log`) lives inside `/tmp/run`.
2. Starts fake Jellyfin on the runner (`enable_admin=False`, so no `/__admin`
   control plane is exposed) and exposes it to the box only through an SSH
   reverse tunnel bound to `127.0.0.1` on the box; the daemon's `server_url` is
   loopback-only (no real Jellyfin URL/token or library data).
3. Starts a sandboxed bridge unit under the distinct unprivileged identity
   `systemd-network` (`User=systemd-network`/`Group=systemd-network`, uid 193;
   not the candidate's uid 65534). Its Unix socket lives in a `0700` `bridge/`
   dir owned by `systemd-network` under the root-only temp tree the candidate
   cannot reach; the listener socket is mode `0600`. The bridge connects to the
   daemon's `0666` socket through the `0711` run dir, forwards the runner's SSH
   local socket to it, and atomically acquires the global run lock for its own
   lifetime (exiting if another run owns it). The daemon unit is
   bound with `After`/`BindsTo`/`Requisite` to the bridge unit so it cannot
   outlive or start without the bridge. The distinct UID, `InaccessiblePaths`,
   and atomic global lock mean a candidate cannot replace the SSH-facing
   endpoint (including via `/proc/<bridge-pid>/root`) or overlap another run's
   loopback fake Jellyfin.
   It then runs the candidate binary under its unit and waits for `STATUS` plus
   full-sync completion via the forwarded socket.
4. Imitates Kodi's Python APIs on the runner with `e2e.harness.kodi_stubs` and
   `e2e.harness.addon.run_plugin`, driving the real shim against the temp
   daemon: widget rendering and `PLAY` source resolution (including the exact
   stream URL) are exercised without Kodi JSON-RPC, `Player.Open`, or TV
   playback.
5. Reads `daemon.log` inside the same nobody sandbox via `systemd-run --pipe`
   (so candidate symlinks cannot reach live or root-only paths), and captures
   the temp `MyVideos150.db` as one SQLite-consistent snapshot inside that
   sandbox using `sqlite3.Connection.backup` (no separate DB/WAL copies), then
   asserts the fabricated fixture movies, series, seasons, episodes, and set
   synced, verifies the log has no ANSI-stripped `ERROR` lines, and compares
   validated read-only pre/post snapshots of the live Kodi service PID/state,
   live addon checksum, and live DB stat lines. Live DB stat changes are
   reported but tolerated (user/Kodi activity), since the temp daemon never
   references live paths.
6. Normally stops only this run's daemon and bridge transient units (each stop
   attempted independently and fail-closed, even if the other errors), removes
   only the host temp dir, closes the SSH tunnels, stops fake Jellyfin, and
   removes the local temp dir. If SSH fails during cleanup, the stop attempts
   can fail and the remote directory is left in place: the run reports the
   `cleanup.*` failure, the units self-expire via `RuntimeMaxSec`, and a later
   run may reclaim the old directory only after acquiring its flock (setup
   holds it) and confirming both the daemon and bridge units report recognized
   non-active, non-loaded `ActiveState`/`LoadState` values; failed or
   unavailable status queries leave the dir in place. SIGTERM/SIGINT are
   deferred during cleanup so a signal does not skip the stop attempts. The
   setup holder is released before launch; stopping the bridge releases the
   global box-run lock.

There is **no playback leg**, no `KODI_RPC_*` credential use, no Kodi
stop/start, no addon copy into `/storage/.kodi/addons`, and no backup/rollback step — a failed run
leaves the live installation unmodified. Manual release deployment
to the box remains a separate operator action outside CI.

## Shim fixes that landed with the harness

`plugin.video.jellykodi/*` is unmodified except for these two fixes the
harness surfaced:

1. Up Next notify is gated on `System.HasAddon(service.upnext)` — the whole
   round trip (send *and* payload consumption) is skipped when Up Next is not
   installed.
2. The daemon's output is pumped through a service-owned rotating writer
   (`_RotatingDaemonLog`); rotation never truncates output appended while the
   writer is active, and the handle is closed at service exit.
