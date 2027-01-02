"""Unit tests for Kodi library format upgrade notifications in service.py."""

import importlib.util
import sys
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

ADDON_DIR = Path(__file__).resolve().parents[1] / "plugin.video.jellykodi"


class LibraryUpgradeNotifyTest(unittest.TestCase):
    def setUp(self):
        kodi = {
            name: Mock(name=name)
            for name in ("xbmc", "xbmcaddon", "xbmcgui", "xbmcplugin", "xbmcvfs")
        }
        kodi["xbmc"].Player = object
        kodi["xbmc"].Monitor = object
        kodi["xbmc"].LOGINFO = 1
        kodi["xbmc"].LOGWARNING = 2
        kodi["xbmc"].LOGERROR = 3
        kodi["xbmc"].getCondVisibility.return_value = True
        kodi["xbmcgui"].NOTIFICATION_INFO = "info"
        kodi["xbmcgui"].NOTIFICATION_WARNING = "warning"
        self.xbmc = kodi["xbmc"]
        self.gui = kodi["xbmcgui"]
        self.dialog = self.gui.Dialog.return_value
        self.enterContext(patch.dict(sys.modules, kodi))
        self.enterContext(patch.object(sys, "path", sys.path.copy()))
        self.service = self._load_service()
        self.state = {
            "seen_library_gen": 0,
            "seen_full_sync": None,
            "seen_needs_restart": False,
            "seen_daemon_id": None,
            "seen_library_upgrade_gen": 0,
        }

    def _load_service(self):
        spec = importlib.util.spec_from_file_location("service", ADDON_DIR / "service.py")
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module

    def test_gen_zero_shows_no_upgrade_notification(self):
        st = {
            "pid": 101,
            "library_gen": 0,
            "last_full_sync": None,
            "needs_restart": False,
            "library_items": 0,
            "library_upgrade_gen": 0,
            "library_upgrade_notice": None,
        }
        self.service._process_status_notifications(st, self.state)

        self.dialog.notification.assert_not_called()
        self.xbmc.executebuiltin.assert_not_called()
        self.assertEqual(self.state["seen_daemon_id"], "101")
        self.assertEqual(self.state["seen_library_upgrade_gen"], 0)

    def test_succeeded_in_place_toasts_and_updates_library_without_duplicate(self):
        st = {
            "pid": 101,
            "library_gen": 1,
            "last_full_sync": "2027-01-01T00:00:00Z",
            "needs_restart": False,
            "library_items": 1234,
            "library_upgrade_gen": 1,
            "library_upgrade_notice": {
                "kind": "succeeded",
                "version": 2,
                "items": 1234,
            },
        }
        self.service._process_status_notifications(st, self.state)

        self.dialog.notification.assert_called_once()
        title, msg, icon = self.dialog.notification.call_args.args[:3]
        self.assertEqual(title, "JellyKodi")
        self.assertIn("v2", msg)
        self.assertIn("1,234", msg)
        self.assertEqual(icon, self.gui.NOTIFICATION_INFO)

        builtins = [call.args[0] for call in self.xbmc.executebuiltin.call_args_list]
        self.assertEqual(builtins.count("UpdateLibrary(video)"), 1)
        self.assertIn("Container.Refresh", builtins)
        self.assertEqual(self.state["seen_library_upgrade_gen"], 1)
        self.assertEqual(self.state["seen_library_gen"], 1)
        self.assertEqual(self.state["seen_full_sync"], "2027-01-01T00:00:00Z")

    def test_succeeded_needs_restart_skips_update_library(self):
        st = {
            "pid": 101,
            "library_gen": 1,
            "last_full_sync": "2027-01-01T00:00:00Z",
            "needs_restart": True,
            "library_items": 500,
            "library_upgrade_gen": 1,
            "library_upgrade_notice": {
                "kind": "succeeded",
                "version": 3,
                "items": 500,
            },
        }
        self.service._process_status_notifications(st, self.state)

        self.dialog.notification.assert_called_once()
        _, msg, icon = self.dialog.notification.call_args.args[:3]
        self.assertIn("v3", msg)
        self.assertIn("restart Kodi", msg)
        self.assertEqual(icon, self.gui.NOTIFICATION_INFO)

        builtins = [call.args[0] for call in self.xbmc.executebuiltin.call_args_list]
        self.assertNotIn("UpdateLibrary(video)", builtins)

    def test_failed_logs_full_reason_and_toasts_warning_without_update_library(self):
        full_reason = "HTTP 503 Service Unavailable while fetching /Items page 4 after timeout"
        st = {
            "pid": 101,
            "library_gen": 0,
            "last_full_sync": None,
            "needs_restart": False,
            "library_items": 100,
            "library_upgrade_gen": 1,
            "library_upgrade_notice": {
                "kind": "failed",
                "version": 2,
                "attempts": 3,
                "reason": full_reason,
            },
        }
        self.service._process_status_notifications(st, self.state)

        self.dialog.notification.assert_called_once()
        _, msg, icon = self.dialog.notification.call_args.args[:3]
        self.assertIn("3", msg)
        self.assertIn("failed", msg.lower())
        self.assertEqual(icon, self.gui.NOTIFICATION_WARNING)

        builtins = [call.args[0] for call in self.xbmc.executebuiltin.call_args_list]
        self.assertNotIn("UpdateLibrary(video)", builtins)

        warning_logs = [
            call.args[0]
            for call in self.xbmc.log.call_args_list
            if len(call.args) >= 2 and call.args[1] == self.xbmc.LOGWARNING
        ]
        self.assertTrue(
            any(full_reason in line for line in warning_logs),
            f"Expected full reason in LOGWARNING calls, got: {warning_logs}",
        )

    def test_subsequent_polls_do_not_repeat_toast(self):
        st = {
            "pid": 101,
            "library_gen": 1,
            "last_full_sync": "2027-01-01T00:00:00Z",
            "needs_restart": False,
            "library_items": 42,
            "library_upgrade_gen": 1,
            "library_upgrade_notice": {
                "kind": "succeeded",
                "version": 2,
                "items": 42,
            },
        }
        self.service._process_status_notifications(st, self.state)
        self.dialog.notification.assert_called_once()
        self.dialog.notification.reset_mock()
        self.xbmc.executebuiltin.reset_mock()

        self.service._process_status_notifications(st, self.state)
        self.dialog.notification.assert_not_called()
        self.xbmc.executebuiltin.assert_not_called()

    def test_new_daemon_pid_resets_seen_upgrade_gen_and_shows_once(self):
        first_st = {
            "pid": 101,
            "library_gen": 1,
            "last_full_sync": "2027-01-01T00:00:00Z",
            "needs_restart": False,
            "library_items": 10,
            "library_upgrade_gen": 1,
            "library_upgrade_notice": {
                "kind": "succeeded",
                "version": 2,
                "items": 10,
            },
        }
        self.service._process_status_notifications(first_st, self.state)
        self.dialog.notification.assert_called_once()
        self.dialog.notification.reset_mock()

        # New daemon starts with gen == 1 again.
        new_daemon_st = {
            "pid": 202,
            "library_gen": 1,
            "last_full_sync": "2027-01-01T00:00:00Z",
            "needs_restart": False,
            "library_items": 12,
            "library_upgrade_gen": 1,
            "library_upgrade_notice": {
                "kind": "succeeded",
                "version": 2,
                "items": 12,
            },
        }
        self.service._process_status_notifications(new_daemon_st, self.state)
        self.dialog.notification.assert_called_once()
        self.assertIn("12", self.dialog.notification.call_args.args[1])
        self.assertEqual(self.state["seen_daemon_id"], "202")
        self.assertEqual(self.state["seen_library_upgrade_gen"], 1)

    def test_failed_notice_does_not_swallow_delta_library_gen_change(self):
        self.state["seen_library_gen"] = 1
        self.state["seen_full_sync"] = "2027-01-01T00:00:00Z"
        self.state["seen_daemon_id"] = "101"
        self.state["seen_library_upgrade_gen"] = 0

        st = {
            "pid": 101,
            "library_gen": 2,
            "last_full_sync": "2027-01-01T00:00:00Z",
            "needs_restart": False,
            "library_items": 10,
            "library_upgrade_gen": 1,
            "library_upgrade_notice": {
                "kind": "failed",
                "version": 2,
                "attempts": 3,
                "reason": "shrink guard aborted",
            },
        }
        self.service._process_status_notifications(st, self.state)

        self.dialog.notification.assert_called_once()
        self.assertEqual(self.dialog.notification.call_args.args[2], self.service.xbmcgui.NOTIFICATION_WARNING)
        self.xbmc.executebuiltin.assert_any_call("UpdateLibrary(video)")
        self.assertEqual(self.state["seen_library_gen"], 2)
        self.assertEqual(self.state["seen_library_upgrade_gen"], 1)

    def test_persisted_upgrade_seen_prevents_replay_on_shim_restart(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            orig_profile = self.service.profile
            self.service.profile = lambda: tmp
            try:
                st = {
                    "pid": 303,
                    "instance_id": "inst-a",
                    "library_gen": 2,
                    "last_full_sync": "2027-01-01T00:00:00Z",
                    "needs_restart": False,
                    "library_items": 20,
                    "library_upgrade_gen": 1,
                    "library_upgrade_notice": {
                        "kind": "succeeded",
                        "version": 2,
                        "items": 20,
                    },
                }
                self.service._process_status_notifications(
                    st, self.state, persist_upgrade_seen=self.service._save_library_upgrade_seen
                )
                self.dialog.notification.assert_called_once()
                self.dialog.notification.reset_mock()
                self.xbmc.executebuiltin.reset_mock()

                # Simulate fresh shim adopting the same still-running daemon.
                daemon_id, gen = self.service._load_library_upgrade_seen()
                self.assertEqual((daemon_id, gen), ("inst-a", 1))
                restarted_state = {
                    "seen_library_gen": 2,
                    "seen_full_sync": "2027-01-01T00:00:00Z",
                    "seen_needs_restart": False,
                    "seen_daemon_id": daemon_id,
                    "seen_library_upgrade_gen": gen,
                }
                self.service._process_status_notifications(
                    st, restarted_state, persist_upgrade_seen=self.service._save_library_upgrade_seen
                )
                self.dialog.notification.assert_not_called()
                self.xbmc.executebuiltin.assert_not_called()

                # A new daemon reusing the same PID after reboot still displays its notice once.
                new_st = dict(st, instance_id="inst-b")
                self.service._process_status_notifications(
                    new_st, restarted_state, persist_upgrade_seen=self.service._save_library_upgrade_seen
                )
                self.dialog.notification.assert_called_once()
                self.assertEqual(self.service._load_library_upgrade_seen(), ("inst-b", 1))
            finally:
                self.service.profile = orig_profile

    def test_intermediate_needs_restart_while_syncing_defers_to_upgrade_toast(self):
        self.state["seen_library_gen"] = 1
        self.state["seen_full_sync"] = "2027-01-01T00:00:00Z"
        self.state["seen_needs_restart"] = False
        self.state["seen_daemon_id"] = "inst-1"
        self.state["seen_library_upgrade_gen"] = 0

        # Intermediate poll: rename fallback set needs_restart=True while full sync
        # is still running and upgrade notice has not been published yet.
        intermediate = {
            "pid": 101,
            "instance_id": "inst-1",
            "syncing": True,
            "library_gen": 1,
            "last_full_sync": "2027-01-01T00:00:00Z",
            "needs_restart": True,
            "library_items": 10,
            "library_upgrade_gen": 0,
            "library_upgrade_notice": None,
        }
        self.service._process_status_notifications(intermediate, self.state)
        self.dialog.notification.assert_not_called()
        self.assertFalse(self.state["seen_needs_restart"])

        # Completion poll: upgrade notice publishes with needs_restart=True.
        completed = {
            "pid": 101,
            "instance_id": "inst-1",
            "syncing": False,
            "library_gen": 2,
            "last_full_sync": "2027-01-01T00:01:00Z",
            "needs_restart": True,
            "library_items": 13,
            "library_upgrade_gen": 1,
            "library_upgrade_notice": {
                "kind": "succeeded",
                "version": 1,
                "items": 13,
            },
        }
        self.service._process_status_notifications(completed, self.state)
        self.dialog.notification.assert_called_once()
        self.assertIn("format v1", self.dialog.notification.call_args.args[1])
        self.assertIn("restart Kodi", self.dialog.notification.call_args.args[1])
        self.assertTrue(self.state["seen_needs_restart"])
        self.assertEqual(self.state["seen_library_upgrade_gen"], 1)

    def test_pending_upgrade_defers_generic_restart_and_delta_without_consuming_baselines(self):
        self.state["seen_library_gen"] = None
        initial = {
            "pid": 101,
            "instance_id": "inst-1",
            "syncing": False,
            "library_gen": 1,
            "last_full_sync": "2027-01-01T00:00:00Z",
            "needs_restart": False,
            "library_items": 13,
            "library_upgrade_gen": 0,
            "library_upgrade_notice": None,
            "library_upgrade_pending": False,
        }
        self.service._process_status_notifications(initial, self.state)

        # Between retries (syncing=False) with an unpolled delta gen and needs_restart=True.
        pending_retry = {
            **initial,
            "library_gen": 2,
            "needs_restart": True,
            "library_upgrade_pending": True,
        }
        self.service._process_status_notifications(pending_retry, self.state)
        self.dialog.notification.assert_not_called()
        self.assertEqual(self.state["seen_library_gen"], 1)
        self.assertFalse(self.state["seen_needs_restart"])

        # After upgrade finishes with failure and pending=False, the generic
        # restart notice is still preserved on the next poll.
        failed = {
            **pending_retry,
            "library_upgrade_pending": False,
            "library_upgrade_gen": 1,
            "library_upgrade_notice": {
                "kind": "failed",
                "version": 1,
                "attempts": 3,
                "reason": "boom",
            },
        }
        self.service._process_status_notifications(failed, self.state)
        self.assertEqual(self.dialog.notification.call_count, 2)

    def test_pending_upgrade_backoff_allows_independent_delta_refresh(self):
        self.state["seen_library_gen"] = None
        initial = {
            "pid": 101,
            "instance_id": "inst-1",
            "syncing": False,
            "library_gen": 1,
            "last_full_sync": "2027-01-01T00:00:00Z",
            "needs_restart": False,
            "library_items": 13,
            "library_upgrade_gen": 0,
            "library_upgrade_notice": None,
            "library_upgrade_pending": False,
        }
        self.service._process_status_notifications(initial, self.state)

        delta_during_backoff = {
            **initial,
            "library_gen": 2,
            "last_full_sync": "2027-01-01T00:01:00Z",
            "library_upgrade_pending": True,
        }
        self.service._process_status_notifications(delta_during_backoff, self.state)
        self.xbmc.executebuiltin.assert_any_call("UpdateLibrary(video)")
        self.assertEqual(self.state["seen_library_gen"], 2)
        # Full-sync baseline stays unconsumed for the upgrade notice.
        self.assertEqual(self.state["seen_full_sync"], "2027-01-01T00:00:00Z")
        self.assertFalse(self.state["seen_needs_restart"])

    def test_startup_during_pending_upgrade_preserves_restart_notice(self):
        self.state["seen_library_gen"] = None
        during_upgrade = {
            "pid": 101,
            "instance_id": "inst-1",
            "syncing": False,
            "library_gen": 1,
            "last_full_sync": "2027-01-01T00:00:00Z",
            "needs_restart": True,
            "library_items": 13,
            "library_upgrade_gen": 0,
            "library_upgrade_notice": None,
            "library_upgrade_pending": True,
        }
        self.service._process_status_notifications(during_upgrade, self.state)
        self.dialog.notification.assert_not_called()
        self.assertFalse(self.state["seen_needs_restart"])

        failed = {
            **during_upgrade,
            "library_upgrade_pending": False,
            "library_upgrade_gen": 1,
            "library_upgrade_notice": {
                "kind": "failed",
                "version": 1,
                "attempts": 3,
                "reason": "boom",
            },
        }
        self.service._process_status_notifications(failed, self.state)
        self.assertEqual(self.dialog.notification.call_count, 2)

    def test_startup_with_unseen_failed_upgrade_preserves_restart_notice(self):
        self.state["seen_library_gen"] = None
        first_poll = {
            "pid": 101,
            "instance_id": "inst-1",
            "syncing": False,
            "library_gen": 1,
            "last_full_sync": "2027-01-01T00:00:00Z",
            "needs_restart": True,
            "library_items": 13,
            "library_upgrade_gen": 1,
            "library_upgrade_pending": False,
            "library_upgrade_notice": {
                "kind": "failed",
                "version": 1,
                "attempts": 3,
                "reason": "boom",
            },
        }
        self.service._process_status_notifications(first_poll, self.state)
        # First poll displays the failure notice and leaves seen_needs_restart=False.
        self.assertEqual(self.dialog.notification.call_count, 1)
        self.assertFalse(self.state["seen_needs_restart"])

        # Subsequent unchanged poll still displays the deferred restart notice once.
        self.service._process_status_notifications(first_poll, self.state)
        self.assertEqual(self.dialog.notification.call_count, 2)
        self.assertTrue(self.state["seen_needs_restart"])

    def test_startup_new_daemon_with_same_gen_failed_upgrade_preserves_restart_notice(self):
        # Prior daemon inst-1 already displayed generation 1.
        self.state["seen_daemon_id"] = "inst-1"
        self.state["seen_library_upgrade_gen"] = 1
        self.state["seen_library_gen"] = None
        new_daemon_poll = {
            "pid": 202,
            "instance_id": "inst-2",
            "syncing": False,
            "library_gen": 1,
            "last_full_sync": "2027-01-01T00:00:00Z",
            "needs_restart": True,
            "library_items": 13,
            "library_upgrade_gen": 1,
            "library_upgrade_pending": False,
            "library_upgrade_notice": {
                "kind": "failed",
                "version": 1,
                "attempts": 3,
                "reason": "boom",
            },
        }
        # Exercise run_service()'s startup baseline capture directly first.
        self.service._capture_startup_baseline(new_daemon_poll, self.state)
        self.assertFalse(self.state["seen_needs_restart"])
        self.assertEqual(self.state["seen_library_gen"], 1)

        # First notification poll shows failure notice AND deferred restart notice.
        self.service._process_status_notifications(new_daemon_poll, self.state)
        self.assertEqual(self.dialog.notification.call_count, 2)
        self.assertTrue(self.state["seen_needs_restart"])


if __name__ == "__main__":
    unittest.main()
