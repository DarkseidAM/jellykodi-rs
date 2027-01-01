"""End-to-end tests for library format version upgrades and guards.

Exercises the real ``jellykodi-rs`` daemon against the stateful fake Jellyfin
server across restarts to verify:

1. Legacy maps without ``library_format_version`` upgrade once and stay quiet
   on subsequent restarts.
2. Older ``library_format_version`` (``"0"``) upgrades and stamps ``"1"``.
3. Newer ``library_format_version`` (``"999"``) skips automatic rebuild.
4. Corrupt ``library_format_version`` (``"corrupt"``) skips automatic rebuild
   while keeping the daemon healthy.
5. Shrink guard blocks an upgrade, preserves existing DB rows, and caps hard
   failures at 3 attempts with ``library_upgrade_notice.kind == "failed"``.
6. Transient offline faults (HTTP 503) defer upgrades without burning the
   failure cap, then succeed once connectivity returns.
"""

from __future__ import annotations

import pathlib
import sqlite3
import time

import pytest

from e2e.harness.kodi_db import scalar
from e2e.harness.sidecar import build_sidecar
from e2e.tests.test_sync_full import (
    SHRINK_DROP,
    admin_post,
    live_db,
    map_db,
    table_counts,
    wait_full_synced,
    wait_status,
)


def _get_meta(db_path: pathlib.Path, key: str) -> str | None:
    conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    try:
        row = conn.execute("SELECT v FROM meta WHERE k = ?", (key,)).fetchone()
        return row[0] if row is not None else None
    finally:
        conn.close()


def _set_meta(db_path: pathlib.Path, key: str, value: str) -> None:
    conn = sqlite3.connect(db_path)
    try:
        conn.execute(
            "INSERT INTO meta (k, v) VALUES (?, ?) "
            "ON CONFLICT(k) DO UPDATE SET v = excluded.v",
            (key, value),
        )
        conn.commit()
    finally:
        conn.close()


def _delete_meta(db_path: pathlib.Path, key: str) -> None:
    conn = sqlite3.connect(db_path)
    try:
        conn.execute("DELETE FROM meta WHERE k = ?", (key,))
        conn.commit()
    finally:
        conn.close()


def _seed_library(repo_root, kodi_home, base_url: str) -> tuple[str, dict[str, int]]:
    """Run an initial full sync against the fake server and stop the sidecar."""
    sc = build_sidecar(repo_root=repo_root, kodi_home=kodi_home, fake_base_url=base_url)
    try:
        sc.wait_ready()
        status = wait_full_synced(sc.send)
        assert status["library_items"] == 13
        assert status["library_upgrade_gen"] == 0
        assert status["library_upgrade_notice"] is None
    finally:
        sc.stop()
    mdb = map_db(kodi_home)
    last_full_sync = _get_meta(mdb, "last_full_sync")
    assert last_full_sync
    assert _get_meta(mdb, "library_format_version") == "1"
    return last_full_sync, table_counts(live_db(kodi_home))


IDLE_CHECK_LOG_MARKER = "sync worker completed initial idle check"


def _assert_no_upgrade_on_restart(
    repo_root,
    kodi_home,
    base_url: str,
    *,
    expected_meta: str,
    prev_last_full_sync: str,
    expected_log_marker: str,
) -> None:
    """Restart the sidecar and verify no automatic format upgrade runs."""
    log_path = kodi_home.profile / "daemon.log"
    before_text = log_path.read_text(errors="replace") if log_path.exists() else ""
    classification_baseline = before_text.count(expected_log_marker)
    idle_baseline = before_text.count(IDLE_CHECK_LOG_MARKER)
    sc = build_sidecar(repo_root=repo_root, kodi_home=kodi_home, fake_base_url=base_url)
    try:
        sc.wait_ready()
        deadline = time.monotonic() + 30.0
        while time.monotonic() < deadline:
            assert sc.is_running(), f"sidecar exited before format check\n{sc._log_tail()}"
            text = sc.log_path.read_text(errors="replace") if sc.log_path.exists() else ""
            if (
                text.count(expected_log_marker) > classification_baseline
                and text.count(IDLE_CHECK_LOG_MARKER) > idle_baseline
            ):
                break
            time.sleep(0.1)
        else:
            raise AssertionError(
                f"timed out waiting for format-check log marker {expected_log_marker!r} "
                f"and idle-check marker {IDLE_CHECK_LOG_MARKER!r}\n"
                f"{sc._log_tail()}"
            )
        status = sc.send("STATUS")
        assert status["online"] is True
        assert status["library_upgrade_gen"] == 0
        assert status["library_upgrade_notice"] is None
        assert not status["syncing"]
    finally:
        sc.stop()
    mdb = map_db(kodi_home)
    assert scalar(mdb, "SELECT COUNT(*) FROM map") == 13
    assert _get_meta(mdb, "last_full_sync") == prev_last_full_sync
    assert _get_meta(mdb, "library_format_version") == expected_meta


def test_legacy_map_without_format_version_upgrades_once(
    repo_root, kodi_home, fake_jellyfin
):
    base = fake_jellyfin.base_url
    _seed_library(repo_root, kodi_home, base)

    mdb = map_db(kodi_home)
    _delete_meta(mdb, "library_format_version")
    assert _get_meta(mdb, "library_format_version") is None

    sc = build_sidecar(repo_root=repo_root, kodi_home=kodi_home, fake_base_url=base)
    try:
        sc.wait_ready()
        status = wait_status(
            sc.send,
            lambda s: s["library_upgrade_gen"] == 1
            and isinstance(s.get("library_upgrade_notice"), dict)
            and s["library_upgrade_notice"].get("kind") == "succeeded",
            timeout=60,
            what="legacy format version upgrade to complete",
        )
        notice = status["library_upgrade_notice"]
        assert notice["kind"] == "succeeded"
        assert notice["version"] == 1
        assert notice["items"] == 13
        assert status["last_error"] is None
    finally:
        sc.stop()

    assert _get_meta(mdb, "library_format_version") == "1"
    assert _get_meta(mdb, "untagged_playback_blocked") is None
    upgraded_sync = _get_meta(mdb, "last_full_sync")
    assert upgraded_sync

    _assert_no_upgrade_on_restart(
        repo_root,
        kodi_home,
        base,
        expected_meta="1",
        prev_last_full_sync=upgraded_sync,
        expected_log_marker="library format version is up to date",
    )


def test_older_format_version_upgrades_once(repo_root, kodi_home, fake_jellyfin):
    base = fake_jellyfin.base_url
    _seed_library(repo_root, kodi_home, base)

    mdb = map_db(kodi_home)
    _set_meta(mdb, "library_format_version", "0")

    sc = build_sidecar(repo_root=repo_root, kodi_home=kodi_home, fake_base_url=base)
    try:
        sc.wait_ready()
        status = wait_status(
            sc.send,
            lambda s: s["library_upgrade_gen"] == 1
            and isinstance(s.get("library_upgrade_notice"), dict)
            and s["library_upgrade_notice"].get("kind") == "succeeded",
            timeout=60,
            what="format version 0 upgrade to 1",
        )
        notice = status["library_upgrade_notice"]
        assert notice["kind"] == "succeeded"
        assert notice["version"] == 1
        assert notice["items"] == 13
        assert status["last_error"] is None
    finally:
        sc.stop()

    assert _get_meta(mdb, "library_format_version") == "1"


def test_newer_format_version_downgrade_skips_rebuild(
    repo_root, kodi_home, fake_jellyfin
):
    base = fake_jellyfin.base_url
    initial_sync, _ = _seed_library(repo_root, kodi_home, base)

    mdb = map_db(kodi_home)
    _set_meta(mdb, "library_format_version", "999")

    _assert_no_upgrade_on_restart(
        repo_root,
        kodi_home,
        base,
        expected_meta="999",
        prev_last_full_sync=initial_sync,
        expected_log_marker="library format version is newer than this binary; skipping automatic refresh",
    )


def test_corrupt_format_version_skips_rebuild(repo_root, kodi_home, fake_jellyfin):
    base = fake_jellyfin.base_url
    initial_sync, _ = _seed_library(repo_root, kodi_home, base)

    mdb = map_db(kodi_home)
    _set_meta(mdb, "library_format_version", "corrupt")

    _assert_no_upgrade_on_restart(
        repo_root,
        kodi_home,
        base,
        expected_meta="corrupt",
        prev_last_full_sync=initial_sync,
        expected_log_marker="library format version metadata is invalid or unreadable; skipping automatic refresh",
    )


@pytest.fixture
def clean_fake(fake_jellyfin):
    """Reset the shared fake and clear faults in both setup and teardown."""
    base = fake_jellyfin.base_url
    admin_post(base, "/__admin/faults/clear")
    admin_post(base, "/__admin/reset")
    try:
        yield fake_jellyfin
    finally:
        admin_post(base, "/__admin/faults/clear")
        admin_post(base, "/__admin/reset")


def test_shrink_guard_blocks_upgrade_and_hits_failure_cap(
    repo_root, kodi_home, clean_fake
):
    base = clean_fake.base_url
    _, pre_counts = _seed_library(repo_root, kodi_home, base)
    assert pre_counts["movie"] == 3 and pre_counts["episode"] == 6

    mdb = map_db(kodi_home)
    _set_meta(mdb, "library_format_version", "0")

    for item_id in SHRINK_DROP:
        admin_post(base, "/__admin/mutate", {"op": "remove_item", "id": item_id})
    # Freeze KodiSyncQueue so startup delta catch-up does not prune map
    # rows before the upgrade's shrink check evaluates the baseline.
    admin_post(
        base, "/__admin/fault", {"path_needle": "KodiSyncQueue", "status": 500}
    )

    sc = build_sidecar(
        repo_root=repo_root, kodi_home=kodi_home, fake_base_url=base
    )
    try:
        sc.wait_ready()
        status = wait_status(
            sc.send,
            lambda s: isinstance(s.get("library_upgrade_notice"), dict)
            and s["library_upgrade_notice"].get("kind") == "failed",
            timeout=90,
            what="library upgrade failure cap after shrink-guard blocks",
        )
        notice = status["library_upgrade_notice"]
        assert notice["kind"] == "failed"
        assert notice["version"] == 1
        assert notice["attempts"] == 3
        assert "aborted swap" in notice["reason"]
        assert status["online"] is True
    finally:
        sc.stop()

    assert table_counts(live_db(kodi_home)) == pre_counts
    assert _get_meta(mdb, "library_format_version") == "0"
    assert scalar(mdb, "SELECT COUNT(*) FROM map") == 13


def test_offline_upgrade_defers_without_burning_cap_then_succeeds(
    repo_root, kodi_home, clean_fake
):
    base = clean_fake.base_url
    _seed_library(repo_root, kodi_home, base)

    mdb = map_db(kodi_home)
    _set_meta(mdb, "library_format_version", "0")

    # Fault only item fetches so /System/Info/Public stays reachable, identity
    # resolves, and the format upgrade actually runs and hits transient 503s.
    # Count completed worker attempts in daemon.log (not raw HTTP retries,
    # because `items_page` retries up to 4 times within a single worker attempt).
    log_marker = "library format upgrade refresh deferred; will retry:"
    admin_post(base, "/__admin/fault", {"path_needle": "/Items", "status": 503})
    sc = build_sidecar(
        repo_root=repo_root, kodi_home=kodi_home, fake_base_url=base
    )
    baseline_deferred = (
        sc.log_path.read_text(errors="replace").count(log_marker)
        if sc.log_path.exists()
        else 0
    )

    def _deferred_upgrade_attempts() -> int:
        if not sc.log_path.exists():
            return 0
        return sc.log_path.read_text(errors="replace").count(log_marker)

    try:
        # Wait until at least 4 completed worker attempts defer on transient
        # 503s (> the 3-hard-failure cap), proving transient errors retry
        # without burning the cap.
        deadline = time.monotonic() + 120.0
        while time.monotonic() < deadline:
            assert sc.is_running(), "sidecar exited while /Items returned 503"
            try:
                st = sc.send("STATUS", timeout=5.0)
            except (OSError, ValueError):
                time.sleep(0.1)
                continue
            notice = st.get("library_upgrade_notice")
            assert notice is None or notice.get("kind") != "failed", (
                f"transient 503 prematurely tripped failure cap: {notice}"
            )
            if _deferred_upgrade_attempts() - baseline_deferred >= 4:
                break
            time.sleep(0.25)
        else:
            seen = _deferred_upgrade_attempts() - baseline_deferred
            raise AssertionError(
                f"expected >= 4 completed deferred upgrade attempts, saw {seen}\n"
                f"{sc._log_tail()}"
            )

        admin_post(base, "/__admin/faults/clear")

        status = wait_status(
            sc.send,
            lambda s: isinstance(s.get("library_upgrade_notice"), dict)
            and s["library_upgrade_notice"].get("kind") == "succeeded",
            timeout=60,
            what="deferred upgrade succeeds after /Items fault clears",
        )
        assert status["library_upgrade_gen"] == 1
        assert status["library_upgrade_notice"]["version"] == 1
        assert status["library_upgrade_notice"]["items"] == 13
        assert status["online"] is True
    finally:
        sc.stop()

    assert _get_meta(mdb, "library_format_version") == "1"
