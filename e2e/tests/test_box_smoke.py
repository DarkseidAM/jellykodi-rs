"""Unit tests for the box smoke helpers (no live box required)."""

from __future__ import annotations

import subprocess

from e2e.box import smoke


class _LocalBox:
    """Minimal Box stand-in: run the remote shell command locally."""

    def ssh(self, cmd: str, timeout: float = 30.0, input_text: str | None = None) -> str:
        proc = subprocess.run(
            ["bash", "-c", cmd],
            capture_output=True,
            text=True,
            timeout=timeout,
            input=input_text,
        )
        if proc.returncode != 0:
            raise RuntimeError(
                f"ssh {cmd!r} exited {proc.returncode}: {proc.stderr.strip() or proc.stdout.strip()}"
            )
        return proc.stdout.strip()


def test_item_id_parsing_is_exact_for_colliding_ids():
    assert smoke.playing_file_item_id(
        "plugin://plugin.video.jellykodi/?mode=play&id=1&resume=false"
    ) == "1"
    assert smoke.playing_file_item_id(
        "http://box/Videos/10/stream?Static=true&MediaSourceId=ms-10"
    ) == "10"
    assert smoke.playing_file_item_id(
        "http://box/Videos/1/stream?Static=true"
    ) != "10"
    assert smoke.playing_file_item_id(
        "http://box/videos/AbC-123/stream?Static=true"
    ) == "AbC-123"
    assert smoke.playing_file_item_id(
        "http://box/VIDEOS/10/stream"
    ) != "1"
    line_for_10 = (
        "2026-12-20 INFO ipc event=started item=10 psid=psid-10 pos=0.0s dur=10.0s"
    )
    assert smoke.started_event_item_id(line_for_10) == "10"
    assert smoke.started_event_item_id(line_for_10) != "1"
    assert smoke.started_event_item_id(
        "2026-12-20 INFO ipc event=progress item=10 psid=psid-10 pos=0.0s"
    ) == ""


def _prepare_box(tmp_path, monkeypatch, deploy_id="123-1", token="tok-a"):
    backup = tmp_path / "backup"
    group = backup / f"jellykodi-e2e-{deploy_id}"
    group.mkdir(parents=True)
    monkeypatch.setattr(smoke, "BACKUP_DIR", str(backup))
    monkeypatch.setattr(smoke, "BOX_LOCK", str(backup / ".jellykodi-e2e.lock"))
    monkeypatch.setattr(smoke, "BOX_CLAIM", str(backup / ".jellykodi-e2e.rollback-claim"))
    monkeypatch.setattr(smoke, "BOX_MUTEX", str(backup / ".jellykodi-e2e.mutex"))
    monkeypatch.setattr(smoke, "RESULTS", [])
    monkeypatch.setenv("E2E_HOLD_LOCK_FOR_SMOKE", "1")
    monkeypatch.setenv("E2E_DEPLOY_ID", deploy_id)
    monkeypatch.setenv("E2E_DEPLOY_TOKEN", token)
    return group


def test_release_lock_rejects_foreign_owner_without_removing_pending(tmp_path, monkeypatch):
    group = _prepare_box(tmp_path, monkeypatch, token="tok-b")
    pending = group / "qualification-pending"
    pending.write_text("123-1:tok-a\n", encoding="utf-8")
    lock = tmp_path / "backup" / ".jellykodi-e2e.lock"
    lock.write_text("123-1:tok-a\n", encoding="utf-8")

    smoke.release_inherited_box_lock(_LocalBox())

    assert pending.exists(), "a foreign invocation must not remove another run's marker"
    assert lock.exists(), "a foreign invocation must not remove the held lock"
    assert smoke.RESULTS[-1][0] == "FAIL"
    assert smoke.RESULTS[-1][1] == "box.lock_released"
    assert "different invocation" in smoke.RESULTS[-1][2]


def test_release_lock_removes_same_owner_marker_and_lock(tmp_path, monkeypatch):
    group = _prepare_box(tmp_path, monkeypatch)
    pending = group / "qualification-pending"
    pending.write_text("123-1:tok-a\n", encoding="utf-8")
    lock = tmp_path / "backup" / ".jellykodi-e2e.lock"
    lock.write_text("123-1:tok-a\n", encoding="utf-8")

    smoke.release_inherited_box_lock(_LocalBox())

    assert not pending.exists()
    assert not lock.exists()
    assert smoke.RESULTS[-1][0] == "PASS"
    assert smoke.RESULTS[-1][1] == "box.lock_released"
