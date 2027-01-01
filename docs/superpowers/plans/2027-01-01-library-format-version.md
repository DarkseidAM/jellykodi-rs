# Library Format Versioning & Automatic Background Refresh Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add a manual integer `LIBRARY_FORMAT_VERSION` stamped atomically in `jellykodi_map.db` that triggers one non-destructive background full sync on version upgrade, bounds hard failures to 3 attempts per daemon run, and notifies the user in Kodi on success or failure.

**Architecture:** `src/sync/schema.rs` owns the `LIBRARY_FORMAT_VERSION` constant and writes `library_format_version` inside `MapDb::rebuild_and_finalize_inner`'s transaction so it publishes atomically with `MyVideos*.db`. `src/sync/mod.rs` adds a pure classifier (`classify_library_format_version`) and a small `FormatUpgradeState` kept separate from `force_rebuild` / `needs_full_sync` so delta sync, playback, and shrink protection remain active during upgrades. `src/state.rs` and `src/ipc.rs` expose `library_upgrade_gen` + `library_upgrade_notice` in `STATUS`, and `plugin.video.jellykodi/service.py` shows a single Kodi notification per daemon event (resetting on daemon PID change).

**Tech Stack:** Rust 2024 (`rusqlite`, `tokio`, `serde_json`), Python 3.12 (`pytest`, `unittest`), existing `e2e/` harness (`fakejellyfin`, `sidecar`, `ipc`).

**Spec:** [2027-01-01-library-format-version-design.md](file:///home/antigravity/DarkseidAM/jellykodi-rs/docs/superpowers/specs/2027-01-01-library-format-version-design.md)

## Global Constraints

- Manual integer `LIBRARY_FORMAT_VERSION: u32 = 1` (never tied to `Cargo.toml` version).
- `library_format_version` is written **only** inside `MapDb::rebuild_and_finalize_inner`'s transaction alongside `map`, `last_count`, `last_full_sync`, and `last_delta`.
- Upgrade refreshes are **non-destructive**: `force_rebuild = false`, `confirmed_rebuild = false`, `block_delta = false`, `skip_initial_delta = false`, never calls `mark_untagged_playback_blocked`.
- `LIBRARY_FORMAT_UPGRADE_MAX_FAILURES: u32 = 3` hard failures per daemon run; transient errors (`is_recoverable_sync_error`) retry with backoff without burning the hard-failure cap.
- Downgrade (`stored > current`) and unparseable/unreadable metadata must **not** trigger a rebuild.
- No real library data, tokens, user/item IDs, titles, or media paths in any test or fixture.
- Note: run both `cargo test` and `cargo test --all-features` (`tests/ipc_commands.rs` requires `--features test-util`).

## Review Focus

1. **Manual `RESYNC` or `force_rebuild` completes while `pending_format_upgrade` is true** — stamps `LIBRARY_FORMAT_VERSION` and clears `pending_format_upgrade` silently without emitting a duplicate upgrade toast.
2. **Transient failure interspersed between hard failures** (e.g., hard → offline → hard → hard) — transient error does not consume or reset the hard-failure count; cap still trips on the 3rd hard failure.
3. **Upgrade completes before `service.py`'s first `STATUS` poll** — because `seen_library_upgrade_gen` starts at `0` per daemon PID, the shim still shows the notification once on its first poll and never repeats it.
4. **Upgrade succeeds while `needs_restart` is true (rename fallback)** — notification shows the restart-required variant mentioning the format version and does not call `UpdateLibrary(video)`.
5. **Shrink guard aborts an upgrade swap** — live `MyVideos*.db` rows and the old `library_format_version` remain intact across all 3 attempts; daemon emits `Failed` notice and stays online with delta sync working.

---

### Task 1: `LIBRARY_FORMAT_VERSION` Constant & Atomic Rebuild Stamp

**Files:**
- Modify: `src/sync/schema.rs:4067-4146` (and add constants near the top of the `MapDb` section around line 3965)
- Test: `src/sync/schema.rs` (unit test module)

**Interfaces:**
- Consumes: `MapDb::rebuild_and_finalize_inner`, `stage_map_rebuild`
- Produces:
  - `pub const LIBRARY_FORMAT_VERSION: u32 = 1;`
  - `pub const LIBRARY_FORMAT_VERSION_META_KEY: &str = "library_format_version";`

- [ ] **Step 1: Write failing unit tests in `src/sync/schema.rs`**

Add tests covering:
- `rebuild_and_finalize_stamps_library_format_version`: call `MapDb::rebuild_and_finalize(...)` and assert `MapDb::get_meta_strict(&map_path, LIBRARY_FORMAT_VERSION_META_KEY)` equals `Some(LIBRARY_FORMAT_VERSION.to_string())`.
- `stage_map_rebuild_preserves_live_version_on_failure`: seed a live map with `library_format_version = "0"`, trigger a staging failure (or verify `stage_map_rebuild` writes the new version only to `staging` and leaves `live` at `"0"` until published).

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test library_format_version -- --nocapture`
Expected: FAIL (constants not defined).

- [ ] **Step 3: Implement constants and transactional stamp in `src/sync/schema.rs`**

Add `pub const LIBRARY_FORMAT_VERSION: u32 = 1;` (with doc comment mandating bumping whenever Kodi DB or map DB contents change) and `pub const LIBRARY_FORMAT_VERSION_META_KEY: &str = "library_format_version";`.
Inside `MapDb::rebuild_and_finalize_inner` (in the same `tx` as `last_count`, `last_full_sync`, `last_delta`), execute:
`INSERT OR REPLACE INTO meta (k,v) VALUES (?1, ?2)` with `(LIBRARY_FORMAT_VERSION_META_KEY, LIBRARY_FORMAT_VERSION.to_string())`.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test --lib sync::schema::tests::`
Expected: PASS (all schema tests green, including new stamp tests).

- [ ] **Step 5: Commit**

```bash
git add src/sync/schema.rs
git commit -m "feat(sync): add LIBRARY_FORMAT_VERSION and stamp atomically on map rebuild"
```

---

### Task 2: `LibraryUpgradeNotice` State & IPC `STATUS` Fields

**Files:**
- Modify: `src/state.rs:194-230` (and `AppState::new`, `status_snapshot`, plus helper methods)
- Modify: `src/ipc.rs:312-335`
- Test: `src/state.rs` (unit tests) and `tests/ipc_commands.rs` (integration test)

**Interfaces:**
- Consumes: nothing from Task 1
- Produces:
  - `pub enum LibraryUpgradeNotice { Succeeded { version: u32, items: u64 }, Failed { version: u32, attempts: u32, reason: String } }` (with `#[derive(Debug, Clone, PartialEq, Eq, Serialize)]` and `#[serde(tag = "kind", rename_all = "snake_case")]`)
  - `StatusSnapshot.library_upgrade_gen: u64`
  - `StatusSnapshot.library_upgrade_notice: Option<LibraryUpgradeNotice>`
  - `AppState::record_library_upgrade_notice(&self, notice: LibraryUpgradeNotice)` (async, stores notice and increments `library_upgrade_gen` with `Ordering::SeqCst`)
  - `STATUS` JSON keys: `"library_upgrade_gen"` (u64) and `"library_upgrade_notice"` (object or `null`)

- [ ] **Step 1: Write failing tests in `src/state.rs` and `tests/ipc_commands.rs`**

In `src/state.rs`:
- `library_upgrade_notice_starts_empty_and_increments_gen`: initial `status_snapshot()` has `library_upgrade_gen == 0` and `library_upgrade_notice == None`. Recording `Succeeded { version: 1, items: 42 }` sets `gen == 1` and notice; recording `Failed { version: 1, attempts: 3, reason: "boom".into() }` sets `gen == 2` and replaces notice.

In `tests/ipc_commands.rs`:
- `status_exposes_library_upgrade_fields`: asserts `STATUS` returns `"library_upgrade_gen": 0` and `"library_upgrade_notice": null`, and after calling `record_library_upgrade_notice` for both `Succeeded` and `Failed`, serializes the exact `{ "kind": "succeeded", "version": ..., "items": ... }` and `{ "kind": "failed", "version": ..., "attempts": ..., "reason": ... }` shapes.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test --all-features library_upgrade`
Expected: FAIL (`LibraryUpgradeNotice` not defined).

- [ ] **Step 3: Implement `LibraryUpgradeNotice`, `AppState` fields/method, and `STATUS` fields**

Update `src/state.rs` and `src/ipc.rs` per the Interfaces block above.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test --all-features library_upgrade`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/state.rs src/ipc.rs tests/ipc_commands.rs
git commit -m "feat(ipc): expose library_upgrade_gen and library_upgrade_notice in STATUS"
```

---

### Task 3: Format Version Classifier, Upgrade State Machine & `sync_worker` Integration

**Files:**
- Modify: `src/sync/mod.rs` (near retry helpers around line 455–510, and inside `sync_worker` lines 1338–1965)
- Test: `src/sync/mod.rs` (unit tests)

**Interfaces:**
- Consumes:
  - `schema::LIBRARY_FORMAT_VERSION`, `schema::LIBRARY_FORMAT_VERSION_META_KEY` (Task 1)
  - `state::LibraryUpgradeNotice`, `AppState::record_library_upgrade_notice` (Task 2)
- Produces:
  - `const LIBRARY_FORMAT_UPGRADE_MAX_FAILURES: u32 = 3;`
  - `enum LibraryFormatAction { UpToDate, UpgradeNeeded { stored: u32, target: u32 }, DowngradeDetected { stored: u32, current: u32 }, InvalidOrUnreadable }`
  - `fn classify_library_format_version(raw: Result<Option<String>>, current: u32) -> LibraryFormatAction`
  - `struct FormatUpgradeState` with methods for `mark_checked_result`, `record_success`, `record_error` (returning an enum indicating retry vs capped-failure vs recovery-pending), and `clear_silent` (for manual `RESYNC` / `force_rebuild` completion).

- [ ] **Step 1: Write failing unit tests in `src/sync/mod.rs`**

Add unit tests covering all cases from the spec:
- `classify_library_format_version_cases`: `Ok(None)` → `UpgradeNeeded { stored: 0, target: 1 }`; `Ok(Some("0"))` → `UpgradeNeeded { stored: 0, target: 1 }`; `Ok(Some("1"))` → `UpToDate`; `Ok(Some("2"))` → `DowngradeDetected { stored: 2, current: 1 }`; `Ok(Some(""))`, `Ok(Some("abc"))`, `Ok(Some("-1"))`, `Ok(Some("999999999999999999"))` → `InvalidOrUnreadable`; `Err(_)` → `InvalidOrUnreadable`.
- `evaluate_library_format_upgrade_reads_map_db`: missing key on populated DB → `UpgradeNeeded`; matching version → `UpToDate`; unreadable directory path → `InvalidOrUnreadable`.
- `format_upgrade_state_transient_errors_do_not_burn_cap`: `Offline`, `Deferred`, and SQLite busy/locked schedule backoff and keep `hard_failures == 0`.
- `format_upgrade_state_hard_failures_cap_at_three_even_with_interleaved_transient`: hard → transient (`Offline`) → hard → hard → clears `pending`, does not reset hard count on transient, returns `Capped { attempts: 3 }`.
- `format_upgrade_state_manual_resync_clears_silently`: `clear_silent()` clears `pending` and counters without emitting a notice.
- `format_upgrade_state_cancelled_and_recovery_pending_preserve_pending`: `Cancelled` and `RecoveryPending` keep `pending = true` without burning `hard_failures`.
- `format_upgrade_startup_does_not_fence_delta_or_playback`: verify the helper gating used by `sync_worker` leaves `block_delta == false`, `confirmed_rebuild == false`, and skips when `map_empty`, `force_rebuild_marker`, `recovery_pending`, or `recovery_resync_required`.

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test library_format`
Expected: FAIL (`classify_library_format_version` / `FormatUpgradeState` not defined).

- [ ] **Step 3: Implement classifier, `FormatUpgradeState`, and `sync_worker` wiring in `src/sync/mod.rs`**

Implementation details pinned by the spec:
- Check `evaluate_library_format_upgrade(&cfg)` once per daemon run (`format_upgrade_checked`) only when `!map_empty && !force_rebuild_marker && !recovery_pending && !recovery_resync_required && !force_identity_rebuild` and identity is `Ready` (either at startup or when `identity_unresolved` resolves to `Ready` in `idle_tick`).
- Do **not** set `block_delta`, `skip_initial_delta`, `untagged_playback_blocked`, or `confirmed_rebuild`.
- In `idle_tick`:
  - Manual `RESYNC` and `force_rebuild` take precedence over `pending_format_upgrade`. On manual `RESYNC` / `force_rebuild` `Ok(())`, call `format_upgrade.clear_silent()`.
  - When `format_upgrade.pending` and `!state.is_playing()` and `!state.has_pending_resync()` and `retry_ready` (and not `recovery_pending` / `identity_unresolved` / `force_identity_rebuild`):
    - Reuse the existing `busy_retry_pending` / `recover_unfinished_publication_async` guard before starting the attempt (so `Deferred(_)` recovery invariants stay intact).
    - Run `full_sync_with_options(&client, &cfg, &state, false, false, None).await`.
    - On `Ok(())`: read `items = *state.library_items.read().await`, clear `format_upgrade`, call `state.record_library_upgrade_notice(LibraryUpgradeNotice::Succeeded { version: schema::LIBRARY_FORMAT_VERSION, items }).await`.
    - On `Err(JellyError::Cancelled)`: log and leave `pending = true`.
    - On `Err(JellyError::RecoveryPending(_))`: set `recovery_pending = true`, `block_delta = true`, `state.set_library_transition_pending(true)`, leave `pending = true`.
    - On `Err(JellyError::Deferred(_))`: set `busy_retry_pending = true`, schedule transient backoff (no hard failure burned).
    - On other transient (`is_recoverable_sync_error(&e)`): log `warn!`, schedule transient backoff (no hard failure burned).
    - On hard failure: increment `hard_failures`, call `state.set_last_error(e.to_string()).await`. If `< 3`, schedule backoff with `retry_backoff_delay(hard_failures)`. If `>= 3`, clear `pending`, log `warn!`, and call `state.record_library_upgrade_notice(LibraryUpgradeNotice::Failed { version: schema::LIBRARY_FORMAT_VERSION, attempts, reason: e.to_string() }).await`.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test` and `cargo test --all-features`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/sync/mod.rs
git commit -m "feat(sync): trigger non-destructive background refresh on LIBRARY_FORMAT_VERSION upgrade"
```

---

### Task 4: Kodi Shim Upgrade Notifications & Daemon PID Tracking

**Files:**
- Modify: `plugin.video.jellykodi/service.py:117-143`, `plugin.video.jellykodi/service.py:900-945`, `plugin.video.jellykodi/service.py:1082-1115`
- Create: `tests/test_library_upgrade_notify.py`

**Interfaces:**
- Consumes: `STATUS` keys `pid`, `library_upgrade_gen`, `library_upgrade_notice`, `needs_restart`, `library_gen`, `last_full_sync` (Task 2)
- Produces:
  - `_handle_library_upgrade_notice(notice: dict, needs_restart: bool) -> None` in `plugin.video.jellykodi/service.py`
  - Poll tracking helper `_process_status_notifications(...)` (or minimal direct logic inside the loop, cleanly callable from `tests/test_library_upgrade_notify.py`)

- [ ] **Step 1: Write failing Python unit tests in `tests/test_library_upgrade_notify.py`**

Follow the style of `tests/test_kodi_playback.py` (stub `xbmc`, `xbmcgui`, `xbmcaddon`, `xbmcvfs` before importing `service.py`). Cover all 6 cases from the spec:
1. `library_upgrade_gen == 0` → no upgrade notification.
2. `library_upgrade_gen == 1`, `kind == "succeeded"`, `needs_restart == False` → info toast containing format version and item count, `UpdateLibrary(video)` called once, no duplicate generic full-sync toast on the same poll.
3. `library_upgrade_gen == 1`, `kind == "succeeded"`, `needs_restart == True` → restart-required toast mentioning format version, `UpdateLibrary(video)` **not** called.
4. `library_upgrade_gen == 1`, `kind == "failed"` → warning toast mentioning attempt count, full `reason` logged at `LOGWARNING`, `UpdateLibrary(video)` **not** called.
5. Subsequent polls with unchanged `library_upgrade_gen` do not repeat either toast.
6. New daemon `pid` resets `seen_library_upgrade_gen = 0`, so a notice (`gen == 1`) from the new daemon is shown once even on the first poll after restart/connect.

- [ ] **Step 2: Run tests to verify they fail**

Run: `python3 tests/test_library_upgrade_notify.py`
Expected: FAIL (`_handle_library_upgrade_notice` not defined).

- [ ] **Step 3: Implement upgrade notification handling in `plugin.video.jellykodi/service.py`**

- Track `seen_daemon_pid = None` and `seen_library_upgrade_gen = 0`.
- When `st.get("pid")` changes (including on first poll when `seen_daemon_pid is None`), set `seen_daemon_pid = cur_pid` and reset `seen_library_upgrade_gen = 0`.
- When `cur_upgrade_gen > seen_library_upgrade_gen` and `isinstance(upgrade_notice, dict)`:
  - Update `seen_library_upgrade_gen = cur_upgrade_gen` and update `seen_library_gen`/`seen_full_sync`/`seen_needs_restart` so the generic `_notify_kodi_library_updated` toast does not fire a duplicate on the same poll.
  - Call `_handle_library_upgrade_notice(upgrade_notice, cur_restart)`.
- For `kind == "succeeded"`: if `needs_restart`, log + toast `"Library updated (format v{version}) — restart Kodi to load"`; else call `UpdateLibrary(video)` + `_refresh_visible_container()` and toast `"Library updated (format v{version}, {items:,} items)"` (`NOTIFICATION_INFO`).
- For `kind == "failed"`: log full `reason` at `LOGWARNING`, toast `"Library update failed after {attempts} tries; keeping current library"` (`NOTIFICATION_WARNING`), do **not** call `UpdateLibrary(video)`.

- [ ] **Step 4: Run tests to verify they pass**

Run: `python3 -m py_compile plugin.video.jellykodi/service.py && python3 tests/test_library_upgrade_notify.py`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add plugin.video.jellykodi/service.py tests/test_library_upgrade_notify.py
git commit -m "feat(shim): show Kodi notification on library format upgrade success/failure"
```

---

### Task 5: End-to-End Tests (`e2e/tests/test_library_format_version.py`)

**Files:**
- Create: `e2e/tests/test_library_format_version.py`

**Interfaces:**
- Consumes: existing E2E fixtures (`fake_jellyfin`, `kodi_home`, `sidecar`, `ipc`) and helpers from `e2e/tests/test_sync_full.py` / `e2e/harness/`.
- Produces: 6 deterministic black-box E2E tests verifying the full daemon behavior across restarts.

- [ ] **Step 1: Write all 6 E2E tests in `e2e/tests/test_library_format_version.py`**

1. `test_legacy_map_without_format_version_upgrades_once`: initial full sync → stop sidecar → delete `library_format_version` from `meta` → restart sidecar → wait for `library_upgrade_gen == 1` & `kind == "succeeded"` → assert `library_format_version == "1"` and `untagged_playback_blocked` unset → restart again → assert `last_full_sync` unchanged and `library_upgrade_gen == 0`.
2. `test_older_format_version_upgrades_once`: set `library_format_version = "0"` → restart → assert sync ran, stamped `"1"`, `kind == "succeeded"`.
3. `test_newer_format_version_downgrade_skips_rebuild`: set `library_format_version = "999"` → restart → assert `last_full_sync` unchanged, `library_upgrade_gen == 0`, meta remains `"999"`.
4. `test_corrupt_format_version_skips_rebuild`: set `library_format_version = "corrupt"` → restart → assert `last_full_sync` unchanged, `library_upgrade_gen == 0`, daemon stays healthy.
5. `test_shrink_guard_blocks_upgrade_and_hits_failure_cap`: seed populated library → set `library_format_version = "0"` → shrink fake Jellyfin library below 50% → restart → wait for `library_upgrade_notice.kind == "failed"` with `attempts == 3` → assert existing DB rows intact, `library_format_version == "0"`, daemon online.
6. `test_offline_upgrade_defers_without_burning_cap_then_succeeds`: seed populated library → set `library_format_version = "0"` → inject offline fault → restart → assert daemon stays up and `library_upgrade_notice` is not `failed` → clear fault → wait for `library_upgrade_notice.kind == "succeeded"` and `library_format_version == "1"`.

- [ ] **Step 2: Build and run the new E2E tests**

Run: `cargo build && python3 -m pytest e2e/tests/test_library_format_version.py -v`
Expected: PASS (6 passed).

- [ ] **Step 3: Commit**

```bash
git add e2e/tests/test_library_format_version.py
git commit -m "test(e2e): add library format version upgrade, downgrade, corrupt, shrink, and offline tests"
```

---

### Task 6: Documentation Mandate & Full Verification Gate

**Files:**
- Modify: `AGENTS.md`
- Modify: `.github/pull_request_template.md`

**Interfaces:**
- None (docs + verification gate).

- [ ] **Step 1: Update `AGENTS.md` and `.github/pull_request_template.md`**

- In `AGENTS.md`, add a short **Library format versioning** section mandating bumping `LIBRARY_FORMAT_VERSION` in `src/sync/schema.rs` whenever a change alters rows, columns, tags, artwork, or mappings written to `MyVideos*.db` or `jellykodi_map.db`, noting the non-destructive refresh and 3-failure cap.
- In `.github/pull_request_template.md`, add:
  `- [ ] **LIBRARY_FORMAT_VERSION bumped** if this PR changes what gets written to MyVideos*.db or jellykodi_map.db.`

- [ ] **Step 2: Run full repository unit & E2E verification gate**

```bash
cargo test
cargo test --all-features
cargo clippy --all-targets --all-features -- -D warnings
cargo build --release
python3 -m py_compile plugin.video.jellykodi/default.py plugin.video.jellykodi/service.py \
  plugin.video.jellykodi/context.py plugin.video.jellykodi/version_match.py \
  plugin.video.jellykodi/addon_config.py plugin.video.jellykodi/setup_wizard.py
python3 tests/test_version_match.py
python3 tests/test_kodi_playback.py
python3 tests/test_setup_wizard.py
python3 tests/test_release_scripts.py
python3 tests/test_library_upgrade_notify.py
python3 -m pytest e2e/tests -q
python3 -m pytest e2e/parity -q
```

Expected: All pass with zero warnings/errors.

- [ ] **Step 3: Commit**

```bash
git add AGENTS.md .github/pull_request_template.md docs/superpowers/specs/2027-01-01-library-format-version-design.md docs/superpowers/plans/2027-01-01-library-format-version.md
git commit -m "docs: mandate LIBRARY_FORMAT_VERSION bumps and add design/plan docs"
```
