"""Unit tests for setup wizard config persistence and identity decisions."""

import importlib.util
import json
import os
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

ADDON_DIR = Path(__file__).resolve().parents[1] / "plugin.video.jellykodi"


class SetupWizardTest(unittest.TestCase):
    def setUp(self):
        kodi = {
            name: Mock(name=name)
            for name in ("xbmc", "xbmcaddon", "xbmcgui", "xbmcplugin", "xbmcvfs")
        }
        kodi["xbmcvfs"].translatePath.side_effect = lambda path: path
        self.xbmc = kodi["xbmc"]
        self.gui = kodi["xbmcgui"]
        self.enterContext(patch.dict(sys.modules, kodi))
        self.enterContext(patch.object(sys, "path", sys.path.copy()))
        self.tempdir = self.enterContext(tempfile.TemporaryDirectory())
        self.profile = os.path.join(self.tempdir, "profile")
        os.makedirs(self.profile)
        self.addon = Mock(name="addon")
        self.settings = {
            "server_url": "https://jellyfin.example.com",
            "user_id": "",
            "username": "",
            "app_password": "",
            "access_token": "",
            "device_id": "jellykodi-coreelec",
        }
        self.addon.getAddonInfo.side_effect = lambda info: (
            self.profile if info == "profile" else "/addon"
        )
        self.addon.getSetting.side_effect = lambda key: self.settings.get(key, "")
        self.addon.setSetting.side_effect = lambda key, value: self.settings.__setitem__(
            key, str(value)
        )
        kodi["xbmcaddon"].Addon.return_value = self.addon
        self.config_store = self.load_addon("addon_config")
        self.wizard = self.load_addon("setup_wizard")
        self.config_path = os.path.join(self.profile, "config.json")

    def load_addon(self, name):
        spec = importlib.util.spec_from_file_location(
            f"test_setup_{name}", ADDON_DIR / f"{name}.py"
        )
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module

    def test_config_complete_requires_real_url_user_and_auth(self):
        complete = self.config_store.config_complete
        self.assertFalse(complete({}))
        self.assertFalse(
            complete(
                {
                    "server_url": "https://jellyfin.example.com",
                    "user_id": "u1",
                    "access_token": "tok",
                }
            )
        )
        self.assertFalse(
            complete(
                {
                    "server_url": "https://jf.test",
                    "user_id": "",
                    "access_token": "tok",
                }
            )
        )
        self.assertTrue(
            complete(
                {
                    "server_url": "https://jf.test",
                    "user_id": "u1",
                    "access_token": "tok",
                }
            )
        )
        self.assertTrue(
            complete(
                {
                    "server_url": "http://192.168.1.2:8096",
                    "user_id": "u1",
                    "username": "alice",
                    "app_password": "pw",
                }
            )
        )

    def test_build_addon_config_preserves_tuning_and_drops_server_id_on_url_change(self):
        self.config_store.write_config(
            {
                "server_url": "https://old.test",
                "server_id": "srv-old",
                "custom_knob": 7,
                "playback_timeout_secs": 99,
            },
            self.config_path,
            self.addon,
        )
        self.settings["server_url"] = "https://new.test"
        cfg = self.config_store.build_addon_config(self.addon)
        self.assertEqual(cfg["server_url"], "https://new.test")
        self.assertNotIn("server_id", cfg)
        self.assertEqual(cfg["custom_knob"], 7)
        self.assertEqual(cfg["playback_timeout_secs"], 99)
        self.assertIn("map_db_path", cfg)

    def test_build_addon_config_preserves_server_id_when_url_unchanged(self):
        self.config_store.write_config(
            {"server_url": "https://same.test", "server_id": "srv-1"},
            self.config_path,
            self.addon,
        )
        self.settings["server_url"] = "https://same.test/"
        cfg = self.config_store.build_addon_config(self.addon)
        self.assertEqual(cfg["server_id"], "srv-1")

    def test_save_setup_result_private_http_clears_password(self):
        cache_path = os.path.join(self.profile, "token_cache.json")
        Path(cache_path).write_text('{"token":"stale"}', encoding="utf-8")
        cfg = self.config_store.save_setup_result(
            "http://192.168.1.2:8096/",
            "srv-1",
            {"access_token": "tok-1", "user_id": "u1"},
            keep_account=False,
            store_password=False,
            username="alice",
            password="secret",
            addon=self.addon,
        )
        stored = json.loads(Path(self.config_path).read_text(encoding="utf-8"))
        self.assertEqual(stored["server_url"], "http://192.168.1.2:8096")
        self.assertEqual(stored["server_id"], "srv-1")
        self.assertEqual(stored["access_token"], "tok-1")
        self.assertEqual(stored["user_id"], "u1")
        self.assertEqual(stored["username"], "")
        self.assertEqual(stored["app_password"], "")
        self.assertEqual(stored, cfg)
        self.assertEqual(os.stat(self.config_path).st_mode & 0o777, 0o600)
        self.assertFalse(os.path.exists(cache_path))
        self.assertTrue(os.path.exists(os.path.join(self.profile, ".restart_daemon")))
        self.assertEqual(self.settings["server_url"], "http://192.168.1.2:8096")
        self.assertEqual(self.settings["app_password"], "")

    def test_keep_account_address_update_preserves_token_and_clears_http_password(self):
        self.config_store.write_config(
            {
                "server_url": "http://192.168.1.2:8096",
                "server_id": "srv-1",
                "user_id": "u1",
                "username": "alice",
                "app_password": "secret",
                "access_token": "old-tok",
                "custom_knob": 7,
            },
            self.config_path,
            self.addon,
        )
        self.config_store.save_setup_result(
            "http://192.168.1.3:8096",
            "srv-1",
            {},
            keep_account=True,
            store_password=False,
            addon=self.addon,
        )
        stored = json.loads(Path(self.config_path).read_text(encoding="utf-8"))
        self.assertEqual(stored["server_url"], "http://192.168.1.3:8096")
        self.assertEqual(stored["server_id"], "srv-1")
        self.assertEqual(stored["user_id"], "u1")
        self.assertEqual(stored["access_token"], "old-tok")
        self.assertEqual(stored["username"], "")
        self.assertEqual(stored["app_password"], "")
        self.assertEqual(stored["custom_knob"], 7)

    def test_config_complete_rejects_malformed_and_non_http_urls(self):
        complete = self.config_store.config_complete
        for bad in ["http://[::1", "https://[bad", "http://[::1]:notaport", "not-a-url", "ftp://jf.test"]:
            self.assertFalse(
                complete(
                    {
                        "server_url": bad,
                        "user_id": "u1",
                        "access_token": "tok",
                    }
                ),
                bad,
            )
        self.assertFalse(
            complete(
                {
                    "server_url": ["https://jf.test"],
                    "user_id": "u1",
                    "access_token": "tok",
                }
            )
        )

    def test_load_config_rejects_invalid_json_without_treating_as_missing(self):
        Path(self.config_path).write_text("{not json", encoding="utf-8")
        with self.assertRaises(self.config_store.ConfigError):
            self.config_store.load_config(self.config_path, self.addon)
        with self.assertRaises(self.config_store.ConfigError):
            self.config_store.ensure_config_file(self.config_path, self.addon)
        self.assertEqual(
            Path(self.config_path).read_text(encoding="utf-8"), "{not json"
        )

    def test_ensure_config_file_builds_candidate_under_lock(self):
        import fcntl
        import threading

        for key, value in {
            "server_url": "https://old.test",
            "user_id": "old-user",
            "access_token": "old-tok",
            "device_id": "dev",
        }.items():
            self.settings[key] = value
        self.config_store.write_config(
            {"server_url": "https://old.test", "user_id": "old-user"},
            self.config_path,
            self.addon,
        )
        lock_path = self.config_path + ".lock"
        lock_file = open(lock_path, "a+", encoding="utf-8")
        fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX)
        reached_lock = threading.Event()
        done = threading.Event()
        results = []
        errors = []
        real_lock = self.config_store._config_lock

        def signaling_lock(path):
            reached_lock.set()
            return real_lock(path)

        def worker():
            try:
                results.append(
                    self.config_store.ensure_config_file(self.config_path, self.addon)
                )
            except Exception as exc:
                errors.append(exc)
            finally:
                done.set()

        original = {"server_url": "https://old.test", "user_id": "old-user"}
        with patch.object(self.config_store, "_config_lock", signaling_lock):
            thread = threading.Thread(target=worker, daemon=True)
            thread.start()
            try:
                self.assertTrue(
                    reached_lock.wait(2), "worker must reach the config lock"
                )
                self.assertFalse(done.is_set())
                before = json.loads(
                    Path(self.config_path).read_text(encoding="utf-8")
                )
                self.assertEqual(before, original)
                acked = {
                    "server_url": "https://jf.test",
                    "server_id": "srv-1",
                    "user_id": "new-user",
                    "access_token": "new-tok",
                    "device_id": "dev",
                }
                Path(self.config_path).write_text(
                    json.dumps(acked), encoding="utf-8"
                )
            finally:
                fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)
                lock_file.close()
            thread.join(5)
        self.assertFalse(thread.is_alive())
        self.assertTrue(done.is_set())
        if errors:
            raise errors[0]
        self.assertEqual(results, [True])
        stored = json.loads(Path(self.config_path).read_text(encoding="utf-8"))
        self.assertEqual(stored["user_id"], "new-user")

    def test_save_setup_result_passwordless_clears_one_sided_credentials(self):
        cfg = self.config_store.save_setup_result(
            "https://jf.test/",
            "srv-1",
            {"access_token": "tok-1", "user_id": "u1"},
            keep_account=False,
            store_password=True,
            username="alice",
            password="",
            rebuild_library=True,
            addon=self.addon,
        )
        stored = json.loads(Path(self.config_path).read_text(encoding="utf-8"))
        self.assertEqual(stored["username"], "")
        self.assertEqual(stored["app_password"], "")
        self.assertEqual(stored["access_token"], "tok-1")
        self.assertTrue(stored["pending_library_rebuild"])
        generation = stored["pending_library_rebuild_generation"]
        self.assertTrue(generation)
        self.assertTrue(self.config_store.config_complete(stored))
        self.assertEqual(stored, cfg)

        # A repeated save for the same target keeps the pending rebuild and its
        # generation until the daemon acknowledges it.
        self.config_store.save_setup_result(
            "https://jf.test/",
            "srv-1",
            {"access_token": "tok-1", "user_id": "u1"},
            keep_account=False,
            store_password=True,
            username="alice",
            password="",
            rebuild_library=False,
            addon=self.addon,
        )
        stored = json.loads(Path(self.config_path).read_text(encoding="utf-8"))
        self.assertTrue(stored["pending_library_rebuild"])
        self.assertEqual(stored["pending_library_rebuild_generation"], generation)
        self.assertEqual(stored["username"], "")
        self.assertEqual(stored["app_password"], "")

        # A new rebuild request replaces the generation.
        self.config_store.save_setup_result(
            "https://jf.test/",
            "srv-1",
            {"access_token": "tok-1", "user_id": "u1"},
            keep_account=False,
            store_password=True,
            username="alice",
            password="",
            rebuild_library=True,
            addon=self.addon,
        )
        stored = json.loads(Path(self.config_path).read_text(encoding="utf-8"))
        self.assertTrue(stored["pending_library_rebuild"])
        self.assertNotEqual(stored["pending_library_rebuild_generation"], generation)

    def test_save_setup_result_preserves_pending_rebuild_when_server_id_discovered(self):
        self.config_store.write_config(
            {
                "server_url": "https://jf.test",
                "user_id": "u1",
                "access_token": "tok",
                "pending_library_rebuild": True,
                "pending_library_rebuild_generation": "gen-1",
                "device_id": "dev",
            },
            self.config_path,
            self.addon,
        )
        self.config_store.save_setup_result(
            "https://jf.test",
            "srv-discovered",
            {"access_token": "tok", "user_id": "u1"},
            keep_account=False,
            store_password=False,
            rebuild_library=False,
            addon=self.addon,
        )
        stored = json.loads(Path(self.config_path).read_text(encoding="utf-8"))
        self.assertTrue(stored["pending_library_rebuild"])
        self.assertEqual(stored["pending_library_rebuild_generation"], "gen-1")
        self.assertEqual(stored["server_id"], "srv-discovered")

    def test_save_setup_result_keeps_pending_rebuild_when_server_ids_match_across_url_change(self):
        self.config_store.write_config(
            {
                "server_url": "https://jf.test",
                "server_id": "srv-1",
                "user_id": "u1",
                "access_token": "tok",
                "pending_library_rebuild": True,
                "pending_library_rebuild_generation": "gen-1",
                "device_id": "dev",
            },
            self.config_path,
            self.addon,
        )
        self.config_store.save_setup_result(
            "https://jf-new.test",
            "srv-1",
            {"access_token": "tok", "user_id": "u1"},
            keep_account=False,
            store_password=False,
            rebuild_library=False,
            addon=self.addon,
        )
        stored = json.loads(Path(self.config_path).read_text(encoding="utf-8"))
        self.assertTrue(stored["pending_library_rebuild"])
        self.assertEqual(stored["pending_library_rebuild_generation"], "gen-1")

        self.config_store.save_setup_result(
            "https://jf-new.test",
            "srv-2",
            {"access_token": "tok", "user_id": "u1"},
            keep_account=False,
            store_password=False,
            rebuild_library=False,
            addon=self.addon,
        )
        stored = json.loads(Path(self.config_path).read_text(encoding="utf-8"))
        # Replacing another pending target keeps pending_library_rebuild with a
        # fresh generation so an in-flight publish from srv-1 cannot leave srv-2
        # blocked by the shrink guard (and Rust binds the bypass to cfg.server_id).
        self.assertTrue(stored["pending_library_rebuild"])
        self.assertNotEqual(stored["pending_library_rebuild_generation"], "gen-1")

    def test_save_setup_result_finishes_settings_and_restart_on_dir_fsync_failure(self):
        self.config_store.write_config(
            {
                "server_url": "https://jf.test",
                "server_id": "srv-1",
                "user_id": "u1",
                "access_token": "tok-old",
                "device_id": "dev",
            },
            self.config_path,
            self.addon,
        )
        real_fsync = os.fsync
        calls = {"count": 0}

        def fail_second_fsync(fd):
            calls["count"] += 1
            if calls["count"] >= 2:
                raise OSError("directory fsync failed")
            return real_fsync(fd)

        with patch.object(self.config_store.os, "fsync", side_effect=fail_second_fsync):
            with patch.object(self.config_store, "request_restart") as mock_restart:
                with self.assertRaises(self.config_store.ConfigDurabilityError):
                    self.config_store.save_setup_result(
                        "https://jf.test",
                        "srv-1",
                        {"access_token": "tok-new", "user_id": "u1"},
                        keep_account=False,
                        store_password=False,
                        addon=self.addon,
                    )
                mock_restart.assert_called_once_with(self.addon)
        self.assertEqual(self.settings.get("access_token"), "tok-new")

    def test_save_setup_result_keeps_pending_rebuild_when_new_server_id_is_missing(self):
        self.config_store.write_config(
            {
                "server_url": "https://jf.test",
                "server_id": "srv-1",
                "user_id": "u1",
                "access_token": "tok",
                "pending_library_rebuild": True,
                "pending_library_rebuild_generation": "gen-1",
                "device_id": "dev",
            },
            self.config_path,
            self.addon,
        )
        self.config_store.save_setup_result(
            "https://jf.test",
            "",
            {"access_token": "tok", "user_id": "u1"},
            keep_account=False,
            store_password=False,
            rebuild_library=False,
            addon=self.addon,
        )
        stored = json.loads(Path(self.config_path).read_text(encoding="utf-8"))
        self.assertTrue(stored["pending_library_rebuild"])
        self.assertEqual(stored["pending_library_rebuild_generation"], "gen-1")

    def test_quick_connect_drains_delayed_reader_output(self):
        class _DelayedStdout:
            def __iter__(self):
                time.sleep(0.4)
                yield json.dumps(
                    {"event": "done", "access_token": "tok", "user_id": "u1"}
                ) + "\n"

        class _Proc:
            stdout = _DelayedStdout()
            stderr = None

            def poll(self):
                return 0

            def terminate(self):
                pass

            def kill(self):
                pass

            def wait(self, timeout=None):
                return 0

        with patch.object(
            self.wizard.subprocess, "Popen", return_value=_Proc()
        ), patch.object(self.wizard, "_progress_canceled", return_value=False):
            result = self.wizard._quick_connect("https://jf.test", False)
        self.assertEqual(result["access_token"], "tok")

    def test_token_cache_path_falls_back_only_for_empty_setting(self):
        default = os.path.join(self.profile, "token_cache.json")
        path = self.config_store.token_cache_path
        self.assertEqual(path({"token_cache_path": ""}, self.addon), default)
        self.assertEqual(path({}, self.addon), default)
        self.assertEqual(path({"token_cache_path": "   "}, self.addon), "   ")

    def test_token_cache_uses_configured_path(self):
        custom_dir = os.path.join(self.profile, "cache")
        os.makedirs(custom_dir)
        custom_path = os.path.join(custom_dir, "custom_token.json")
        default_path = os.path.join(self.profile, "token_cache.json")
        self._write_config_with_age(
            {
                "server_url": "https://jf.test",
                "server_id": "srv-1",
                "user_id": "u1",
                "device_id": "dev",
                "access_token": "stale-config-token",
                "token_cache_path": custom_path,
            }
        )
        Path(custom_path).write_text(
            json.dumps(
                {
                    "token": "custom-token",
                    "server_url": "https://jf.test",
                    "server_id": "srv-1",
                    "user_id": "u1",
                    "device_id": "dev",
                }
            ),
            encoding="utf-8",
        )
        Path(default_path).write_text(
            json.dumps(
                {
                    "token": "wrong-default-token",
                    "server_url": "https://jf.test",
                    "server_id": "srv-1",
                    "user_id": "u1",
                    "device_id": "dev",
                }
            ),
            encoding="utf-8",
        )
        self.assertEqual(
            self.config_store.read_cached_token(self.addon), "custom-token"
        )
        self.config_store.save_setup_result(
            "https://jf.test",
            "srv-1",
            {},
            keep_account=True,
            store_password=True,
            addon=self.addon,
        )
        stored = json.loads(Path(self.config_path).read_text(encoding="utf-8"))
        self.assertEqual(stored["access_token"], "custom-token")
        self.assertFalse(os.path.exists(custom_path))
        self.assertTrue(os.path.exists(default_path))

    def test_save_setup_result_rejects_changed_identity_under_lock(self):
        snapshot = {
            "server_url": "https://jf.test",
            "server_id": "srv-1",
            "user_id": "u1",
            "access_token": "tok-old",
        }
        changed = {
            "server_url": "https://jf.test",
            "server_id": "srv-1",
            "user_id": "u2",
            "access_token": "tok-new",
        }
        self.config_store.write_config(changed, self.config_path, self.addon)
        with self.assertRaises(ValueError):
            self.config_store.save_setup_result(
                "https://jf.test",
                "srv-1",
                {},
                keep_account=True,
                store_password=True,
                expected_server_url=snapshot["server_url"],
                expected_user_id=snapshot["user_id"],
                expected_server_id=snapshot["server_id"],
                addon=self.addon,
            )
        stored = json.loads(Path(self.config_path).read_text(encoding="utf-8"))
        self.assertEqual(stored, changed)

        self.config_store.save_setup_result(
            "https://jf.test",
            "srv-1",
            {},
            keep_account=True,
            store_password=True,
            expected_server_url=changed["server_url"],
            expected_user_id=changed["user_id"],
            expected_server_id=changed["server_id"],
            addon=self.addon,
        )
        stored = json.loads(Path(self.config_path).read_text(encoding="utf-8"))
        self.assertEqual(stored["user_id"], "u2")
        self.assertEqual(stored["access_token"], "tok-new")

    def test_wizard_rejects_server_identity_change_during_sign_in(self):
        server = {"id": "srv-A", "name": "A", "server_name": "A"}
        selected = {
            "kind": "password",
            "result": {
                "access_token": "tok",
                "user_id": "u1",
                "server_id": "srv-B",
            },
            "username": "alice",
            "password": "pw",
            "store_password": True,
        }
        with patch.object(
            self.wizard,
            "_probe_flow",
            return_value=("https://jf.test", server, True, False),
        ), patch.object(self.wizard, "_library_status", return_value={}), patch.object(
            self.wizard, "_choose_auth", return_value=selected
        ), patch.object(
            self.wizard.addon_config, "save_setup_result"
        ) as save:
            self.assertFalse(self.wizard.run_wizard())
            save.assert_not_called()

    def test_wizard_refreshes_library_status_after_sign_in(self):
        server = {"id": "srv-A", "name": "A", "server_name": "A"}
        selected = {
            "kind": "password",
            "result": {
                "access_token": "tok",
                "user_id": "u1",
                "server_id": "srv-A",
            },
            "username": "alice",
            "password": "pw",
            "store_password": True,
        }
        initial = {"present": True, "count": 0, "server_id": None, "user_id": None}
        refreshed = {
            "present": True,
            "count": 5,
            "server_id": "srv-other",
            "user_id": "u-other",
        }
        with patch.object(
            self.wizard,
            "_probe_flow",
            return_value=("https://jf.test", server, True, False),
        ), patch.object(
            self.wizard, "_library_status", side_effect=[initial, refreshed]
        ) as library_status, patch.object(
            self.wizard, "_choose_auth", return_value=selected
        ), patch.object(self.wizard, "_yesno", return_value=False) as yesno, patch.object(
            self.wizard.addon_config, "save_setup_result"
        ) as save:
            self.assertFalse(self.wizard.run_wizard())
            self.assertEqual(library_status.call_count, 2)
            yesno.assert_called_once()
            save.assert_not_called()

    def test_apply_settings_marks_rebuild_for_changed_account_on_legacy_map(self):
        import sqlite3

        self._write_config_with_age(
            {
                "server_url": "https://jf.test",
                "server_id": "srv-1",
                "user_id": "u1",
                "access_token": "tok",
                "device_id": "dev",
            }
        )
        map_path = os.path.join(self.profile, "jellykodi_map.db")
        conn = sqlite3.connect(map_path)
        conn.execute("CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT)")
        conn.commit()
        conn.close()
        for key, value in {
            "server_url": "https://jf.test",
            "user_id": "u2",
            "access_token": "tok",
            "device_id": "dev",
        }.items():
            self.settings[key] = value
        cfg = self.config_store.build_addon_config(self.addon)
        self.assertTrue(cfg.get("pending_library_rebuild"))
        self.assertTrue(cfg.get("pending_library_rebuild_generation"))

        self.settings["user_id"] = "u1"
        cfg = self.config_store.build_addon_config(self.addon)
        self.assertNotIn("pending_library_rebuild", cfg)

        conn = sqlite3.connect(map_path)
        conn.execute("CREATE TABLE IF NOT EXISTS map (jellyfin_id TEXT PRIMARY KEY)")
        conn.execute("INSERT OR REPLACE INTO map (jellyfin_id) VALUES ('m1')")
        conn.executemany(
            "INSERT OR REPLACE INTO meta (k, v) VALUES (?, ?)",
            [("server_id", "srv-1"), ("user_id", "u1")],
        )
        conn.commit()
        conn.close()
        self.settings["user_id"] = "u2"
        with self.assertRaises(self.config_store.RebuildConfirmationRequired):
            self.config_store.build_addon_config(self.addon)
        with self.assertRaises(self.config_store.RebuildConfirmationCancelled):
            self.config_store.build_addon_config(
                self.addon, confirm_rebuild=lambda: False
            )
        cfg = self.config_store.build_addon_config(
            self.addon, confirm_rebuild=lambda: True
        )
        self.assertTrue(cfg.get("pending_library_rebuild"))
        self.assertTrue(cfg.get("pending_library_rebuild_generation"))

    def test_apply_settings_populated_legacy_map_requires_confirmation(self):
        import sqlite3

        self._write_config_with_age(
            {
                "server_url": "https://jf.test",
                "server_id": "srv-1",
                "user_id": "u1",
                "access_token": "tok",
                "device_id": "dev",
            }
        )
        map_path = os.path.join(self.profile, "jellykodi_map.db")
        conn = sqlite3.connect(map_path)
        conn.execute("CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT)")
        conn.execute("CREATE TABLE map (jellyfin_id TEXT PRIMARY KEY)")
        conn.execute("INSERT INTO map (jellyfin_id) VALUES ('m1')")
        conn.commit()
        conn.close()
        self.settings["user_id"] = "u2"
        with self.assertRaises(self.config_store.RebuildConfirmationRequired):
            self.config_store.build_addon_config(self.addon)
        with self.assertRaises(self.config_store.RebuildConfirmationCancelled):
            self.config_store.build_addon_config(
                self.addon, confirm_rebuild=lambda: False
            )
        cfg = self.config_store.build_addon_config(
            self.addon, confirm_rebuild=lambda: True
        )
        self.assertTrue(cfg.get("pending_library_rebuild"))

    def test_apply_settings_map_without_meta_table_requires_confirmation(self):
        import sqlite3

        self._write_config_with_age(
            {
                "server_url": "https://jf.test",
                "server_id": "srv-1",
                "user_id": "u1",
                "access_token": "tok",
                "device_id": "dev",
            }
        )
        map_path = os.path.join(self.profile, "jellykodi_map.db")
        conn = sqlite3.connect(map_path)
        conn.execute("CREATE TABLE map (jellyfin_id TEXT PRIMARY KEY)")
        conn.execute("INSERT INTO map (jellyfin_id) VALUES ('m1')")
        conn.commit()
        conn.close()
        self.settings["user_id"] = "u2"
        with self.assertRaises(self.config_store.RebuildConfirmationRequired):
            self.config_store.build_addon_config(self.addon)
        with self.assertRaises(self.config_store.RebuildConfirmationCancelled):
            self.config_store.build_addon_config(
                self.addon, confirm_rebuild=lambda: False
            )
        cfg = self.config_store.build_addon_config(
            self.addon, confirm_rebuild=lambda: True
        )
        self.assertTrue(cfg.get("pending_library_rebuild"))

    def test_apply_settings_corrupt_map_fails_safe_with_confirmation(self):
        self._write_config_with_age(
            {
                "server_url": "https://jf.test",
                "server_id": "srv-1",
                "user_id": "u1",
                "access_token": "tok",
                "device_id": "dev",
            }
        )
        Path(os.path.join(self.profile, "jellykodi_map.db")).write_bytes(
            b"not a sqlite database"
        )
        self.settings["user_id"] = "u2"
        with self.assertRaises(self.config_store.RebuildConfirmationRequired):
            self.config_store.build_addon_config(self.addon)

    def test_apply_settings_changed_target_rotates_pending_rebuild_generation(self):
        import sqlite3

        self._write_config_with_age(
            {
                "server_url": "https://a.test",
                "server_id": "srv-a",
                "user_id": "u-a",
                "access_token": "tok",
                "pending_library_rebuild": True,
                "pending_library_rebuild_generation": "gen-a",
                "device_id": "dev",
            }
        )
        map_path = os.path.join(self.profile, "jellykodi_map.db")
        conn = sqlite3.connect(map_path)
        conn.execute("CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT)")
        conn.execute("CREATE TABLE map (jellyfin_id TEXT PRIMARY KEY)")
        conn.execute("INSERT INTO map (jellyfin_id) VALUES ('m1')")
        conn.executemany(
            "INSERT OR REPLACE INTO meta (k, v) VALUES (?, ?)",
            [("server_id", "srv-b"), ("user_id", "u-b")],
        )
        conn.commit()
        conn.close()
        self.settings["server_url"] = "https://b.test"
        self.settings["user_id"] = "u-b"
        with patch.object(self.config_store, "_probe_server_id", return_value="srv-b"):
            cfg = self.config_store.build_addon_config(self.addon)
        self.assertTrue(cfg.get("pending_library_rebuild"))
        self.assertNotEqual(cfg.get("pending_library_rebuild_generation"), "gen-a")

    def test_apply_settings_map_connect_failure_requires_confirmation(self):
        import sqlite3

        self._write_config_with_age(
            {
                "server_url": "https://jf.test",
                "server_id": "srv-1",
                "user_id": "u1",
                "access_token": "tok",
                "device_id": "dev",
            }
        )
        Path(os.path.join(self.profile, "jellykodi_map.db")).write_bytes(b"map")
        self.settings["user_id"] = "u2"
        with patch.object(
            sqlite3, "connect", side_effect=sqlite3.OperationalError("unable to open")
        ):
            with self.assertRaises(self.config_store.RebuildConfirmationRequired):
                self.config_store.build_addon_config(self.addon)

    def test_apply_settings_map_stat_failure_requires_confirmation(self):
        self._write_config_with_age(
            {
                "server_url": "https://jf.test",
                "server_id": "srv-1",
                "user_id": "u1",
                "access_token": "tok",
                "device_id": "dev",
            }
        )
        self.settings["user_id"] = "u2"
        real_stat = os.stat

        def fake_stat(path, *args, **kwargs):
            if str(path).endswith("jellykodi_map.db"):
                raise PermissionError("denied")
            return real_stat(path, *args, **kwargs)

        with patch.object(self.config_store.os, "stat", side_effect=fake_stat):
            with self.assertRaises(self.config_store.RebuildConfirmationRequired):
                self.config_store.build_addon_config(self.addon)

    def test_apply_settings_url_change_same_server_skips_confirmation(self):
        import sqlite3

        self._write_config_with_age(
            {
                "server_url": "https://jf.test",
                "server_id": "srv-1",
                "user_id": "u1",
                "access_token": "tok",
                "device_id": "dev",
            }
        )
        map_path = os.path.join(self.profile, "jellykodi_map.db")
        conn = sqlite3.connect(map_path)
        conn.execute("CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT)")
        conn.execute("CREATE TABLE map (jellyfin_id TEXT PRIMARY KEY)")
        conn.execute("INSERT INTO map (jellyfin_id) VALUES ('m1')")
        conn.executemany(
            "INSERT OR REPLACE INTO meta (k, v) VALUES (?, ?)",
            [("server_id", "srv-1"), ("user_id", "u1")],
        )
        conn.commit()
        conn.close()
        self.settings["server_url"] = "https://jf-new.test"
        self.settings["user_id"] = "u1"
        with patch.object(self.config_store, "_probe_server_id", return_value="srv-1"):
            cfg = self.config_store.build_addon_config(self.addon)
        self.assertNotIn("pending_library_rebuild", cfg)
        with patch.object(self.config_store, "_probe_server_id", return_value="srv-2"):
            with self.assertRaises(self.config_store.RebuildConfirmationRequired):
                self.config_store.build_addon_config(self.addon)
            cfg = self.config_store.build_addon_config(
                self.addon, confirm_rebuild=lambda: True
            )
        self.assertTrue(cfg.get("pending_library_rebuild"))

    def test_wizard_confirms_account_change_when_map_missing(self):
        self.config_store.write_config(
            {
                "server_url": "https://jf.test",
                "server_id": "srv-A",
                "user_id": "u-A",
                "access_token": "tok-A",
                "device_id": "dev",
            },
            self.config_path,
            self.addon,
        )
        server = {"id": "srv-B", "name": "B", "server_name": "B"}
        selected = {
            "kind": "password",
            "result": {
                "access_token": "tok-B",
                "user_id": "u-B",
                "server_id": "srv-B",
            },
            "username": "bob",
            "password": "pw",
            "store_password": True,
        }
        missing = {"present": False, "count": 0, "server_id": None, "user_id": None}
        empty_map = {"present": True, "count": 0, "server_id": None, "user_id": None}
        for library in (missing, empty_map):
            with patch.object(
                self.wizard,
                "_probe_flow",
                return_value=("https://jf.test", server, True, False),
            ), patch.object(
                self.wizard, "_library_status", return_value=library
            ), patch.object(
                self.wizard, "_choose_auth", return_value=selected
            ), patch.object(
                self.wizard, "_yesno", return_value=False
            ) as yesno, patch.object(
                self.wizard.addon_config, "save_setup_result"
            ) as save:
                self.assertFalse(self.wizard.run_wizard())
                yesno.assert_called_once()
                save.assert_not_called()

    def test_wizard_first_time_missing_map_saves_without_confirmation(self):
        server = {"id": "srv-A", "name": "A", "server_name": "A"}
        selected = {
            "kind": "password",
            "result": {
                "access_token": "tok",
                "user_id": "u1",
                "server_id": "srv-A",
            },
            "username": "alice",
            "password": "pw",
            "store_password": True,
        }
        missing = {"present": False, "count": 0, "server_id": None, "user_id": None}
        with patch.object(
            self.wizard,
            "_probe_flow",
            return_value=("https://jf.test", server, True, False),
        ), patch.object(
            self.wizard, "_library_status", return_value=missing
        ), patch.object(
            self.wizard, "_choose_auth", return_value=selected
        ), patch.object(self.wizard, "_yesno") as yesno, patch.object(
            self.wizard.addon_config, "save_setup_result"
        ) as save:
            self.assertTrue(self.wizard.run_wizard())
            yesno.assert_not_called()
            save.assert_called_once()

    def test_password_login_timeout_covers_auth_and_probe(self):
        with patch.object(self.wizard, "_public_users", return_value=[]), patch.object(
            self.wizard, "_ask_text", side_effect=["alice", "pw"]
        ), patch.object(
            self.wizard,
            "_helper",
            return_value={"access_token": "tok", "user_id": "u1", "server_id": "srv-1"},
        ) as helper:
            result = self.wizard._password_login("https://jf.test", False, {})
        self.assertIsNotNone(result)
        self.assertGreaterEqual(helper.call_args.kwargs.get("timeout", 0), 30.0)

    def _write_config_with_age(self, cfg: dict, age_seconds: float = 50.0) -> None:
        self.config_store.write_config(cfg, self.config_path, self.addon)
        old = time.time() - age_seconds
        os.utime(self.config_path, (old, old))

    def _write_token_cache(self, cache: dict) -> str:
        path = os.path.join(self.profile, "token_cache.json")
        Path(path).write_text(json.dumps(cache), encoding="utf-8")
        return path

    def test_keep_account_uses_fresh_cached_token_over_stale_config_token(self):
        self._write_config_with_age(
            {
                "server_url": "https://jf.test",
                "server_id": "srv-1",
                "user_id": "u1",
                "device_id": "dev",
                "access_token": "rejected-token",
                "username": "alice",
                "app_password": "pw",
            }
        )
        cache_path = self._write_token_cache(
            {
                "token": "rotated-token",
                "server_url": "https://jf.test",
                "server_id": "srv-1",
                "user_id": "u1",
                "device_id": "dev",
            }
        )
        self.config_store.save_setup_result(
            "https://jf.test",
            "srv-1",
            {},
            keep_account=True,
            store_password=True,
            addon=self.addon,
        )
        stored = json.loads(Path(self.config_path).read_text(encoding="utf-8"))
        self.assertEqual(stored["access_token"], "rotated-token")
        self.assertFalse(os.path.exists(cache_path))

    def test_keep_account_retains_fresh_cache_across_same_origin_base_path_change(self):
        self._write_config_with_age(
            {
                "server_url": "https://jf.test",
                "server_id": "srv-1",
                "user_id": "u1",
                "device_id": "dev",
                "access_token": "stale-token",
            }
        )
        cache_path = self._write_token_cache(
            {
                "token": "fresh-token",
                "server_url": "https://jf.test",
                "user_id": "u1",
                "device_id": "dev",
            }
        )
        self.config_store.save_setup_result(
            "https://jf.test/emby",
            "srv-1",
            {},
            keep_account=True,
            store_password=True,
            addon=self.addon,
        )
        stored = json.loads(Path(self.config_path).read_text(encoding="utf-8"))
        self.assertEqual(stored["server_url"], "https://jf.test/emby")
        self.assertEqual(stored["access_token"], "fresh-token")
        self.assertFalse(os.path.exists(cache_path))

    def test_keep_account_rejects_stale_and_foreign_cached_tokens(self):
        base_cfg = {
            "server_url": "https://jf.test",
            "server_id": "srv-1",
            "user_id": "u1",
            "device_id": "dev",
            "access_token": "old-token",
        }
        for cache in (
            {
                "token": "foreign-token",
                "server_url": "https://other.test",
                "server_id": "srv-other",
                "user_id": "u1",
                "device_id": "dev",
            },
            {
                "token": "foreign-token",
                "server_url": "https://jf.test",
                "server_id": "srv-1",
                "user_id": "u2",
                "device_id": "dev",
            },
            {
                "token": "foreign-token",
                "server_url": "https://jf.test",
                "server_id": "srv-1",
                "user_id": "u1",
                "device_id": "other-device",
            },
        ):
            self._write_config_with_age(base_cfg)
            cache_path = self._write_token_cache(cache)
            self.config_store.save_setup_result(
                "https://jf.test",
                "srv-1",
                {},
                keep_account=True,
                store_password=True,
                addon=self.addon,
            )
            stored = json.loads(Path(self.config_path).read_text(encoding="utf-8"))
            self.assertEqual(stored["access_token"], "old-token")
            self.assertFalse(os.path.exists(cache_path))

    def test_incomplete_setup_does_not_replace_previous_config_or_cache(self):
        old_cfg = {
            "server_url": "https://jf.test",
            "server_id": "srv-1",
            "user_id": "u1",
            "device_id": "dev",
            "access_token": "",
            "username": "alice",
            "app_password": "pw",
        }
        self._write_config_with_age(old_cfg)
        cache_path = self._write_token_cache({"token": "foreign", "device_id": "other"})
        with self.assertRaises(ValueError):
            self.config_store.save_setup_result(
                "https://jf.test",
                "srv-1",
                {},
                keep_account=True,
                store_password=False,
                addon=self.addon,
            )
        stored = json.loads(Path(self.config_path).read_text(encoding="utf-8"))
        self.assertEqual(stored["username"], "alice")
        self.assertEqual(stored["app_password"], "pw")
        self.assertEqual(stored["access_token"], "")
        self.assertTrue(os.path.exists(cache_path))

    def test_keep_account_requires_same_origin_and_token_when_password_not_storable(self):
        keep = self.wizard._keep_account_available
        existing = {
            "server_url": "https://jf.test",
            "server_id": "srv-1",
            "user_id": "u1",
            "device_id": "dev",
            "access_token": "tok",
        }
        server = {"id": "srv-1"}
        self.assertTrue(keep(existing, server, {}, "https://jf.test:443", True))
        self.assertTrue(keep(existing, server, {}, "https://jf.test/emby", True))
        self.assertFalse(keep(existing, server, {}, "https://evil.test", True))
        self.assertFalse(keep(existing, server, {}, "http://jf.test", True))

        credentials_only = dict(existing)
        credentials_only["access_token"] = ""
        credentials_only["username"] = "alice"
        credentials_only["app_password"] = "pw"
        self.assertTrue(keep(credentials_only, server, {}, "https://jf.test", True))
        self.assertFalse(keep(credentials_only, server, {}, "https://jf.test", False))

    def test_write_config_honors_shared_lock(self):
        import fcntl
        import threading

        self.config_store.write_config(
            {"server_url": "https://before.test"}, self.config_path, self.addon
        )
        lock_path = self.config_path + ".lock"
        os.makedirs(os.path.dirname(lock_path), exist_ok=True)
        lock_file = open(lock_path, "a+", encoding="utf-8")
        fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX)
        reached_lock = threading.Event()
        done = threading.Event()
        errors = []
        real_lock = self.config_store._config_lock

        def signaling_lock(path):
            reached_lock.set()
            return real_lock(path)

        def writer():
            try:
                self.config_store.write_config(
                    {"server_url": "https://locked.test"}, self.config_path, self.addon
                )
            except Exception as exc:
                errors.append(exc)
            finally:
                done.set()

        with patch.object(self.config_store, "_config_lock", signaling_lock):
            thread = threading.Thread(target=writer, daemon=True)
            thread.start()
            try:
                self.assertTrue(
                    reached_lock.wait(2), "writer must reach the config lock"
                )
                self.assertFalse(done.is_set(), "write must wait for the config lock")
                before = json.loads(
                    Path(self.config_path).read_text(encoding="utf-8")
                )
                self.assertEqual(before, {"server_url": "https://before.test"})
            finally:
                fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)
                lock_file.close()
            thread.join(5)
        self.assertFalse(thread.is_alive())
        self.assertTrue(done.is_set())
        if errors:
            raise errors[0]
        stored = json.loads(Path(self.config_path).read_text(encoding="utf-8"))
        self.assertEqual(stored["server_url"], "https://locked.test")

    def test_apply_addon_settings_locked_does_not_revive_acknowledged_rebuild(self):
        import fcntl
        import threading

        for key, value in {
            "server_url": "https://jf.test",
            "user_id": "u1",
            "access_token": "tok",
            "username": "",
            "app_password": "",
            "device_id": "dev-2",
        }.items():
            self.settings[key] = value
        self.config_store.write_config(
            {
                "server_url": "https://jf.test",
                "server_id": "srv-1",
                "user_id": "u1",
                "access_token": "tok",
                "pending_library_rebuild": True,
                "pending_library_rebuild_generation": "old-gen",
                "device_id": "dev",
            },
            self.config_path,
            self.addon,
        )
        lock_path = self.config_path + ".lock"
        lock_file = open(lock_path, "a+", encoding="utf-8")
        fcntl.flock(lock_file.fileno(), fcntl.LOCK_EX)
        original = json.loads(Path(self.config_path).read_text(encoding="utf-8"))
        reached_lock = threading.Event()
        done = threading.Event()
        errors = []
        real_lock = self.config_store._config_lock

        def signaling_lock(path):
            reached_lock.set()
            return real_lock(path)

        def worker():
            try:
                self.config_store.apply_addon_settings(
                    addon=self.addon, invalidate_token_cache=False
                )
            except Exception as exc:
                errors.append(exc)
            finally:
                done.set()

        with patch.object(self.config_store, "_config_lock", signaling_lock):
            thread = threading.Thread(target=worker, daemon=True)
            thread.start()
            try:
                self.assertTrue(
                    reached_lock.wait(2), "worker must reach the config lock"
                )
                self.assertFalse(done.is_set())
                before = json.loads(
                    Path(self.config_path).read_text(encoding="utf-8")
                )
                self.assertEqual(before, original)
                self.assertTrue(before.get("pending_library_rebuild"))
                acked = {
                    "server_url": "https://jf.test",
                    "server_id": "srv-1",
                    "user_id": "u1",
                    "access_token": "tok",
                    "device_id": "dev",
                }
                Path(self.config_path).write_text(
                    json.dumps(acked), encoding="utf-8"
                )
            finally:
                fcntl.flock(lock_file.fileno(), fcntl.LOCK_UN)
                lock_file.close()
            thread.join(5)
        self.assertFalse(thread.is_alive())
        self.assertTrue(done.is_set())
        if errors:
            raise errors[0]
        stored = json.loads(Path(self.config_path).read_text(encoding="utf-8"))
        self.assertNotIn("pending_library_rebuild", stored)
        self.assertNotIn("pending_library_rebuild_generation", stored)
        self.assertEqual(stored["server_url"], "https://jf.test")
        self.assertEqual(stored["device_id"], "dev-2")

    def test_same_origin_rejects_backslash_and_userinfo(self):
        self.assertFalse(
            self.wizard._same_origin(
                "https://trusted.test", "https://attacker.test\\@trusted.test"
            )
        )
        self.assertFalse(
            self.wizard._same_origin(
                "https://trusted.test", "https://trusted.test\\@attacker.test"
            )
        )
        self.assertFalse(
            self.wizard._same_origin(
                "https://trusted.test", "https://user:pass@trusted.test"
            )
        )
        self.assertTrue(
            self.wizard._same_origin(
                "https://trusted.test/jellyfin", "https://trusted.test:443/other"
            )
        )

    def test_keep_account_rejects_daemon_host_mismatch(self):
        existing = {
            "server_url": "https://trusted.test",
            "server_id": "srv-1",
            "user_id": "u1",
            "access_token": "tok",
        }
        self.assertFalse(
            self.wizard._keep_account_available(
                existing,
                {"id": "srv-1"},
                {},
                "https://attacker.test\\@trusted.test",
                True,
            )
        )

    def test_library_status_unreadable_map_propagates_error(self):
        err = self.wizard.WizardError("library_read_failed", "Library read failed")
        with patch.object(self.wizard, "_helper", side_effect=err):
            with self.assertRaises(self.wizard.WizardError):
                self.wizard._library_status({})

    def test_identity_confirmation_for_unknown_mismatched_or_empty_library(self):
        confirm = self.wizard._needs_rebuild_confirmation
        self.assertFalse(confirm("srv-1", "u1", {}))
        self.assertFalse(
            confirm(
                "srv-1",
                "u1",
                {"present": True, "count": 0, "server_id": "other", "user_id": "u2"},
            )
        )
        self.assertFalse(
            confirm(
                "srv-1",
                "u1",
                {"present": True, "count": 5, "server_id": "srv-1", "user_id": "u1"},
            )
        )
        self.assertTrue(
            confirm(
                "srv-1",
                "u1",
                {"present": True, "count": 5, "server_id": "srv-2", "user_id": "u1"},
            )
        )
        self.assertTrue(
            confirm(
                "srv-1",
                "u1",
                {"present": True, "count": 5, "server_id": "srv-1", "user_id": "u2"},
            )
        )
        self.assertTrue(
            confirm(
                "srv-1",
                "u1",
                {"present": True, "count": 5, "server_id": None, "user_id": None},
            )
        )


if __name__ == "__main__":
    unittest.main()
