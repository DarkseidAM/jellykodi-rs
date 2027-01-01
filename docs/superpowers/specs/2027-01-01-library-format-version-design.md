# Design: Library Format Versioning & Automatic Background Refresh

**Date:** 2027-01-01  
**Status:** Draft (pending user approval)

## Intent and Why

When a change alters what `jellykodi-rs` writes to Kodi's `MyVideos*.db` or `jellykodi_map.db` (for example, adding season plots, new HDR/Dolby Vision tags, or new artwork rows), existing installs stay on the old database contents until the user manually triggers a library resync.

This design introduces a manual integer `LIBRARY_FORMAT_VERSION` stored atomically in `jellykodi_map.db`'s `meta` table. When a newer daemon starts against an older populated library, it automatically triggers a non-destructive background full sync, notifies the user in Kodi on success or failure, and bounds retries so unrelated issues never cause an endless rebuild loop.

## Goals

- Automatically refresh existing populated libraries once when `LIBRARY_FORMAT_VERSION` is bumped.
- Keep the existing library, delta sync, playback, and shrink protection active while an upgrade refresh is pending or failing.
- Never repeat an upgrade rebuild on unrelated releases, downgrades, corrupt metadata, or already-upgraded libraries.
- Never spin-loop on persistent failures (bounded retries per daemon run).
- Show a clear Kodi notification on upgrade success and when the upgrade stops after hitting the failure cap.
- Mandate version bumping in `src/sync/schema.rs`, `AGENTS.md`, and `.github/pull_request_template.md`.
- Cover all edge cases with Rust unit tests, Python shim unit tests, and E2E tests.

## Non-Goals

- Automatically deriving the version from `Cargo.toml` (would cause needless full rebuilds on non-DB releases).
- Per-feature incremental migration keys like `sibling_map_v` (existing `sibling_map_v` behavior stays untouched).
- Persisting a cross-restart failure suppression flag (user chose bounded retries per daemon run so a temporary outage doesn't permanently pin a user on an old DB format).
- Changing `force_rebuild` or `needs_full_sync` semantics.

## Anti-Goals

- Turning an upgrade refresh into a destructive/fenced rebuild (`block_delta = true`, `mark_untagged_playback_blocked`, or `confirmed_rebuild = true` bypassing shrink protection).
- Writing `library_format_version` separately outside the atomic map publication transaction.
- Flooding Kodi with repeated failure or duplicate success notifications on every status poll.
- Rebuilding when running an older daemon against a newer library (`stored > current`).

## Constraints

- Must fit cleanly into `sync_worker`'s existing startup and `idle_tick` loop in `src/sync/mod.rs`.
- Must follow the repository rule: no real library data, tokens, IDs, titles, or paths in tests or fixtures.
- Existing E2E tests that seed an empty map DB or run an initial full sync must continue passing; any new tests must be isolated and deterministic.
- `LIBRARY_FORMAT_VERSION` starts at `1` (so any existing populated map DB without the key is treated as version `0` and upgrades once to `1`).

## Approaches Considered

1. **Dedicated non-destructive upgrade state in `sync_worker` (Chosen)**
   - Tracks `pending_format_upgrade` and `format_upgrade_failures` separately from `force_rebuild` / `needs_full_sync`.
   - Leaves deltas, playback, and shrink protection active (`confirmed_rebuild = false`).
   - Cleanly separates upgrade success/failure notification state in `STATUS`.
   - *Trade-off:* Adds a small state struct/helpers in `sync_worker`, easy to reason about and test.
2. **Reuse `state.request_resync()` directly**
   - Checks `stored < LIBRARY_FORMAT_VERSION` and calls `state.request_resync()`.
   - *Trade-off:* Smaller diff, but mixes automatic upgrades with manual resyncs, has no clean place for the 3-failure cap, and cannot emit distinct upgrade success/failure notifications.
3. **Separate background task outside `sync_worker`**
   - Spawns an independent task calling `full_sync`.
   - *Trade-off:* Conflicts with `sync_worker`'s ownership of `state.syncing`, retry timers, and publication locking.

## Detailed Design

### 1. Version Constant & Atomic Stamp (`src/sync/schema.rs`)

- Add:
  ```rust
  /// Bump whenever a change alters rows, columns, tags, artwork, or mappings
  /// written to Kodi's `MyVideos*.db` or `jellykodi_map.db` so existing installs
  /// automatically run one non-destructive background full sync on upgrade.
  pub const LIBRARY_FORMAT_VERSION: u32 = 1;
  pub const LIBRARY_FORMAT_VERSION_META_KEY: &str = "library_format_version";
  ```
- In `MapDb::rebuild_and_finalize_inner`, inside the **same SQLite transaction** as `map`, `sibling_map`, `last_count`, `last_full_sync`, and `last_delta`, write:
  ```sql
  INSERT OR REPLACE INTO meta (k, v) VALUES ('library_format_version', ?1)
  ```
  with `LIBRARY_FORMAT_VERSION.to_string()`.
- Because `stage_map_rebuild` calls `rebuild_and_finalize_inner` and `commit_library_pair` publishes the staged video DB and staged map DB together, the version stamp only lands on the live map if the rebuilt video DB is actually published. Any aborted swap, shrink guard rejection, or crash leaves the old version intact.

### 2. Startup Evaluation Helper (`src/sync/mod.rs`)

Introduce a pure decision enum and helper:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LibraryFormatAction {
    /// Stored version matches `LIBRARY_FORMAT_VERSION` (or map is empty / fenced).
    UpToDate,
    /// Stored version is older (or missing on a populated map); schedule background refresh.
    UpgradeNeeded { stored: u32, target: u32 },
    /// Stored version is newer than this binary (downgrade); do not rebuild.
    DowngradeDetected { stored: u32, current: u32 },
    /// Meta value was unparseable or reading it failed; warn and skip to avoid loops.
    InvalidOrUnreadable,
}
```

Decision rules (checked via `MapDb::get_meta_strict(&cfg.map_db_path, LIBRARY_FORMAT_VERSION_META_KEY)`):
- `Ok(None)` on a populated map → `UpgradeNeeded { stored: 0, target: LIBRARY_FORMAT_VERSION }`.
- `Ok(Some(raw))` where `raw.trim().parse::<u32>()` succeeds as `v`:
  - `v == current` → `UpToDate`.
  - `v < current` → `UpgradeNeeded { stored: v, target: current }`.
  - `v > current` → `DowngradeDetected { stored: v, current }`.
- `Ok(Some(raw))` failing to parse as `u32` (empty, negative, text, overflow) → `InvalidOrUnreadable`.
- `Err(e)` (SQLite/IO read error) → `InvalidOrUnreadable`.

**When startup checks it:**
- Only when `!map_empty && !force_rebuild_marker && !recovery_pending && !recovery_resync_required && !force_identity_rebuild`.
- When `identity_unresolved` is true at startup (e.g. Jellyfin unreachable), evaluate the format check once `IdentityCheck::Ready` resolves in `idle_tick` (and only if it hasn't already been evaluated this run, or re-evaluated on Ready).
  - *Builder call:* Evaluate via a helper `evaluate_library_format_upgrade(&cfg)` once the library identity is confirmed `Ready` (either at startup or when `identity_unresolved` transitions to `Ready`), gated by a `format_upgrade_checked: bool` flag so it is checked at most once per daemon run.
- On `UpgradeNeeded { stored, target }`: log `info!`, set `pending_format_upgrade = true`, leave `block_delta = false`, `skip_initial_delta = false`, do **not** call `mark_untagged_playback_blocked`, and do **not** set `confirmed_rebuild = true`.
- On `DowngradeDetected { stored, current }`: log `warn!` ("map db library_format_version is newer than daemon; skipping automatic rebuild").
- On `InvalidOrUnreadable`: log `warn!` and do not schedule an upgrade (prevents looping on corrupt metadata).

### 3. Execution, Retry Policy & Failure Cap (`src/sync/mod.rs`)

Constants:
- `LIBRARY_FORMAT_UPGRADE_MAX_FAILURES: u32 = 3;`

Tracking state in `sync_worker`:
- `format_upgrade_checked: bool`
- `pending_format_upgrade: bool`
- `format_upgrade_hard_failures: u32`
- `format_upgrade_retry_at: Option<Instant>`
- `format_upgrade_transient_failures: u32`

Behavior in `idle_tick` (when `!state.syncing.load(Ordering::Relaxed)` and `!state.is_playing()` and not blocked by recovery/identity/manual resync):
- Manual `RESYNC` and `force_rebuild` take precedence over `pending_format_upgrade`.
  - If a manual `RESYNC` or `force_rebuild` succeeds, it calls `rebuild_and_finalize_inner` which stamps `LIBRARY_FORMAT_VERSION`, so `pending_format_upgrade` is automatically cleared (without emitting a separate upgrade-success toast since the user already got the manual full sync toast — or clears silently).
- When `pending_format_upgrade` is true, no manual resync is pending, and `format_upgrade_retry_at` has elapsed:
  - Run `full_sync_with_options(&client, &cfg, &state, false, false, None).await` (non-destructive: `force_rebuild = false`, `confirmed_rebuild = false`).
  - **On `Ok(())`:**
    - Clear `pending_format_upgrade = false`, reset counters and `format_upgrade_retry_at = None`.
    - Record a `LibraryUpgradeNotice::Succeeded { version: LIBRARY_FORMAT_VERSION, items }` in `AppState` (which increments `library_upgrade_gen`).
  - **On `Err(JellyError::Cancelled)`:**
    - Keep `pending_format_upgrade`? No action needed if shutting down; if cancelled while running, leave `pending_format_upgrade = true` with no failure burned.
  - **On transient/deferrable errors** (`is_recoverable_sync_error(&e)` — `Offline`, `Deferred(_)`, SQLite busy/locked, transient HTTP):
    - Do **not** increment `format_upgrade_hard_failures`.
    - Schedule backoff via `schedule_retry_backoff(&mut format_upgrade_transient_failures, &mut format_upgrade_retry_at)`.
    - Set `last_error` as normal? *Builder call:* log `warn!` and keep existing `last_error` handling minimal; do not block deltas.
  - **On `Err(JellyError::RecoveryPending(_))`:**
    - Transition to `recovery_pending = true` / `block_delta = true` as the existing loop does, and keep `pending_format_upgrade = true` so it can resume after recovery completes.
  - **On hard failures** (shrink guard rejection, non-transient HTTP/API error, non-busy SQLite/DB error, etc.):
    - Increment `format_upgrade_hard_failures`.
    - Update `state.set_last_error(e.to_string()).await`.
    - If `format_upgrade_hard_failures < LIBRARY_FORMAT_UPGRADE_MAX_FAILURES`:
      - Schedule backoff (e.g., `retry_backoff_delay(format_upgrade_hard_failures)`) and retry later in this daemon run.
    - If `format_upgrade_hard_failures >= LIBRARY_FORMAT_UPGRADE_MAX_FAILURES`:
      - Clear `pending_format_upgrade = false` for the rest of this daemon run (the stored `library_format_version` remains un-bumped so the next daemon restart or manual resync will try again).
      - Log `warn!` clearly stating the cap was reached and existing library/delta sync remains active.
      - Record `LibraryUpgradeNotice::Failed { version: LIBRARY_FORMAT_VERSION, attempts: format_upgrade_hard_failures, reason }` in `AppState` (incrementing `library_upgrade_gen`).

**Important:** Delta sync continues to run normally while `pending_format_upgrade` is waiting for playback to end, waiting on backoff, or after the failure cap is reached.

### 4. Status & Kodi Notifications (`src/state.rs`, `src/ipc.rs`, `plugin.video.jellykodi/service.py`)

In `src/state.rs`:
- Add a monotonic counter and optional notice payload on `AppState` / `StatusSnapshot`:
  ```rust
  #[derive(Debug, Clone, PartialEq, Eq, Serialize)]
  #[serde(tag = "kind", rename_all = "snake_case")]
  pub enum LibraryUpgradeNotice {
      Succeeded { version: u32, items: u64 },
      Failed { version: u32, attempts: u32, reason: String },
  }
  ```
  - `library_upgrade_gen: AtomicU64` (starts at `0`)
  - `last_library_upgrade_notice: RwLock<Option<LibraryUpgradeNotice>>`
- In `src/ipc.rs` `STATUS` response, add:
  ```json
  "library_upgrade_gen": snap.library_upgrade_gen,
  "library_upgrade_notice": snap.library_upgrade_notice
  ```
  (with `null` when none has occurred this daemon run).

In `plugin.video.jellykodi/service.py`:
- Track `seen_library_upgrade_gen` initialized on the first `STATUS` poll (so re-attaching doesn't replay old toasts, **except** if a daemon already finished an upgrade before the shim first polled? *Builder call:* initialize `seen_library_upgrade_gen = 0` so a brand-new shim sees a notice with `gen >= 1` emitted by this daemon run, OR track daemon PID so a new daemon resets `seen_library_upgrade_gen = 0`).
  - Better: track `seen_library_upgrade_gen = 0` when a daemon starts (reset alongside `force_widget_refresh` when `pid` changes). Then:
    - If no upgrade ran (`library_upgrade_gen == 0`), nothing shows.
    - If an upgrade succeeded or failed before the shim's first poll (or between polls), `cur_upgrade_gen > seen_library_upgrade_gen`, so the user is guaranteed to see the notification once!
    - On subsequent polls with the same `cur_upgrade_gen`, nothing repeats.
- For `kind == "succeeded"`:
  - Call `UpdateLibrary(video)` and `_refresh_visible_container()` (or skip duplicate toast from `_notify_kodi_library_updated` when `upgrade_notice` already fired on the same poll!).
  - If `needs_restart` is true, keep the restart message: `"Library updated (format v{version}) — restart Kodi to load"`.
  - Otherwise show `xbmcgui.Dialog().notification("JellyKodi", f"Library updated (format v{version}, {items:,} items)", xbmcgui.NOTIFICATION_INFO, 5000, False)`.
- For `kind == "failed"`:
  - Show `xbmcgui.Dialog().notification("JellyKodi", f"Library update failed after {attempts} tries; keeping current library", xbmcgui.NOTIFICATION_WARNING, 6000, False)` (log the full `reason` at `LOGWARNING`).
  - Do **not** call `UpdateLibrary(video)` for a failed upgrade.

### 5. Documentation & PR Mandate

- `src/sync/schema.rs`: clear doc comment on `LIBRARY_FORMAT_VERSION` stating the exact rule for when to bump it.
- `AGENTS.md`: add a concise "Library format versioning" section mandating bumping `LIBRARY_FORMAT_VERSION` in PRs that change Kodi DB or map DB contents, explaining the non-destructive refresh and retry cap.
- `.github/pull_request_template.md`: add a checklist item:
  `- [ ] **LIBRARY_FORMAT_VERSION bumped** if this PR changes what gets written to MyVideos*.db or jellykodi_map.db.`

## Comprehensive Test Plan

### A. Rust Unit Tests (`src/sync/schema.rs` & `src/sync/mod.rs`)

1. **MapDb stamp on rebuild:**
   - `rebuild_and_finalize_inner` writes `library_format_version = LIBRARY_FORMAT_VERSION.to_string()` inside the same transaction as `map`, `last_full_sync`, `last_delta`.
   - `stage_map_rebuild` produces a staged map containing `library_format_version`.
   - Aborted / failed staging leaves the live map's previous `library_format_version` (or absence) untouched.
2. **Pure decision helper `classify_library_format_version`:**
   - `Ok(None)` → `UpgradeNeeded { stored: 0, target: current }`.
   - `Ok(Some("0"))` → `UpgradeNeeded { stored: 0, target: current }` (when `current >= 1`).
   - `Ok(Some(current))` → `UpToDate`.
   - `Ok(Some(current + 1))` → `DowngradeDetected { stored: current + 1, current }`.
   - `Ok(Some(""))`, `Ok(Some("abc"))`, `Ok(Some("-1"))`, `Ok(Some("999999999999999999"))` → `InvalidOrUnreadable`.
   - `Err(_)` (e.g. map path is a directory / unreadable) → `InvalidOrUnreadable`.
3. **Startup gating / precedence:**
   - Empty map DB does not set `pending_format_upgrade` (normal initial full sync runs).
   - Populated map DB with missing key or older version sets `pending_format_upgrade` without setting `block_delta`, `untagged_playback_blocked`, or `confirmed_rebuild`.
   - Populated map DB with `force_rebuild` marker skips format upgrade (lets `force_rebuild` win).
   - Populated map DB with `needs_full_sync` / `recovery_pending` skips format upgrade until recovery completes.
   - Populated map DB with `stored == current` does not trigger upgrade.
   - Populated map DB with `stored > current` does not trigger upgrade.
   - Populated map DB with corrupt meta value does not trigger upgrade.
   - Identity-unresolved at startup defers format check until identity becomes `Ready`, and checks at most once per daemon run.
4. **Retry & failure cap state machine:**
   - Transient errors (`Offline`, `Deferred`, SQLite busy/locked) schedule backoff and do **not** increment `format_upgrade_hard_failures`.
   - Hard errors (non-transient API error, shrink guard abort) increment `format_upgrade_hard_failures` up to `LIBRARY_FORMAT_UPGRADE_MAX_FAILURES` (3), then clear `pending_format_upgrade` and record `LibraryUpgradeNotice::Failed`.
   - A transient failure interspersed between hard failures does not prematurely hit the cap and does not reset the hard-failure count.
   - Shrink protection stays active during upgrade refresh (50%+ drop aborts swap and leaves old DB + old version intact).
   - Manual `RESYNC` succeeding while `pending_format_upgrade` is true stamps the new version and clears `pending_format_upgrade` cleanly.
   - Playback active defers the upgrade rebuild until idle without burning failure attempts.
5. **AppState & IPC `STATUS` serialization:**
   - Initial `STATUS` has `library_upgrade_gen: 0` and `library_upgrade_notice: null`.
   - Recording `Succeeded` bumps `library_upgrade_gen` and serializes `{ "kind": "succeeded", "version": ..., "items": ... }`.
   - Recording `Failed` bumps `library_upgrade_gen` and serializes `{ "kind": "failed", "version": ..., "attempts": ..., "reason": ... }`.

### B. Python Shim Unit Tests (`tests/test_service_lifecycle.py` or new `tests/test_library_upgrade_notify.py`)

1. `library_upgrade_gen == 0` → no upgrade toast shown.
2. `library_upgrade_gen == 1` with `kind: "succeeded"` (and `needs_restart: False`) → shows info notification mentioning format version and item count, triggers `UpdateLibrary(video)` once, and does **not** also fire a duplicate generic full-sync toast on the same poll.
3. `library_upgrade_gen == 1` with `kind: "succeeded"` and `needs_restart: True` → shows restart-required notification mentioning format version.
4. `library_upgrade_gen == 1` with `kind: "failed"` → shows warning notification with attempt count, logs full reason, does **not** trigger `UpdateLibrary(video)`.
5. Subsequent polls with unchanged `library_upgrade_gen` do not repeat either toast.
6. New daemon PID resets `seen_library_upgrade_gen` so a notice from a newly started daemon is still shown once.

### C. E2E Tests (`e2e/tests/test_library_format_version.py`)

1. **Legacy map without `library_format_version` upgrades once:**
   - Seed a populated library via initial full sync, delete `library_format_version` from `meta`, restart sidecar.
   - Assert daemon runs one background full sync, stamps `library_format_version` to current, emits `library_upgrade_notice.kind == "succeeded"` (`library_upgrade_gen == 1`), and does not set `untagged_playback_blocked`.
   - Restart sidecar again → assert `last_full_sync` does **not** change and `library_upgrade_gen == 0`.
2. **Older version (`"0"`) upgrades once:**
   - Set `library_format_version = "0"` in `meta`, restart sidecar.
   - Assert upgrade runs, stamps current version, emits succeeded notice.
3. **Newer version (`"999"`) downgrade does not rebuild:**
   - Set `library_format_version = "999"` in `meta`, restart sidecar.
   - Assert `last_full_sync` unchanged, `library_upgrade_gen == 0`, meta remains `"999"`.
4. **Corrupt meta value (`"corrupt"`) does not rebuild or loop:**
   - Set `library_format_version = "corrupt"`, restart sidecar.
   - Assert `last_full_sync` unchanged, `library_upgrade_gen == 0`, daemon stays healthy.
5. **Shrink guard blocks upgrade & hits failure cap without destroying library:**
   - Seed populated library, set `library_format_version = "0"`, shrink fake Jellyfin library to <50% of previous items, restart sidecar.
   - Assert daemon attempts up to 3 times, stops retrying, keeps existing library rows intact, leaves `library_format_version == "0"`, emits `library_upgrade_notice.kind == "failed"` with `attempts == 3`, and stays online.
6. **Offline during upgrade defers cleanly without burning cap, then succeeds when online:**
   - Seed populated library, set `library_format_version = "0"`, inject offline fault at startup, restart sidecar.
   - Assert `library_upgrade_notice` is not `failed` and daemon remains up; clear offline fault and assert upgrade completes and stamps current version.

## What's Left to the Builder

- Exact wording of log lines and toast messages (keeping them concise and matching existing `service.py` style).
- Helper decomposition inside `src/sync/mod.rs` (keeping `sync_worker` readable by extracting small pure helper functions for decision and retry handling).
- Minor wiring calls verified against the current codebase:
  - `service.py` does not currently track `seen_daemon_pid` from `st.get("pid")`; add it alongside `seen_library_upgrade_gen = 0` so a new daemon resets the seen counter.
  - `full_sync_with_options` returns `Result<()>` and stores `total_seen` in `state.library_items`; read `items` for `LibraryUpgradeNotice::Succeeded` from `state.library_items`.
  - On `JellyError::Deferred(_)` during an upgrade attempt, reuse the existing `busy_retry_pending` / `recover_unfinished_publication_async` check before retrying so publication recovery invariants stay intact.
