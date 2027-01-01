"""Unit tests for Kodi playback handoffs, with Kodi and the daemon stubbed."""

import base64
import importlib.util
import json
import re
import sys
import unittest
from pathlib import Path
from unittest.mock import Mock, patch
from urllib.parse import parse_qs, urlsplit

ADDON_DIR = Path(__file__).resolve().parents[1] / "plugin.video.jellykodi"


class KodiTest(unittest.TestCase):
    def setUp(self):
        kodi = {
            name: Mock(name=name)
            for name in ("xbmc", "xbmcaddon", "xbmcgui", "xbmcplugin", "xbmcvfs")
        }
        kodi["xbmc"].Player = object
        kodi["xbmc"].Monitor = object
        self.xbmc = kodi["xbmc"]
        self.gui = kodi["xbmcgui"]
        self.plugin = kodi["xbmcplugin"]
        self.enterContext(patch.dict(sys.modules, kodi))
        self.enterContext(patch.object(sys, "path", sys.path.copy()))
        self.argv = ["plugin://plugin.video.jellykodi", "42", ""]
        self.enterContext(patch.object(sys, "argv", self.argv))
        self.properties = {}
        window = self.gui.Window.return_value
        window.getProperty.side_effect = lambda key: self.properties.get(key, "")
        window.setProperty.side_effect = self.properties.__setitem__
        window.clearProperty.side_effect = lambda key: self.properties.pop(key, None)

    def load_addon(self, name):
        spec = importlib.util.spec_from_file_location(name, ADDON_DIR / f"{name}.py")
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module

    def assert_play_media(self, item_id, name, tier, hdr):
        self.xbmc.executebuiltin.assert_called_once()
        command = self.xbmc.executebuiltin.call_args.args[0]
        match = re.fullmatch(r"PlayMedia\((.*)\)", command)
        self.assertIsNotNone(match, command)
        url = urlsplit(match[1])
        self.assertEqual((url.scheme, url.netloc), ("plugin", "plugin.video.jellykodi"))
        self.assertEqual(parse_qs(url.query, keep_blank_values=True), {
            "mode": ["play"], "id": [item_id], "resume": ["false"],
            "auto_version": ["true"], "prefer_name": [name],
            "prefer_tier": [tier], "prefer_hdr": [hdr],
            "account_key": [""],
        })


class ResolvePlaybackTest(KodiTest):
    def setUp(self):
        super().setUp()
        self.default = self.load_addon("default")
        self.sources = [
            {"id": "uhd", "name": "4K Remux", "tier": 2160, "hdr": "dolbyvision",
             "stream_url": "https://stream.example/uhd"},
            {"id": "hd", "name": "1080p WEB-DL", "tier": 1080, "hdr": "",
             "stream_url": "https://stream.example/hd",
             "subtitles": [{"url": "https://stream.example/hd.srt"}],
             "streams": {"audio": [{"codec": "aac", "channels": 2, "language": "eng"}]}},
        ]
        self.play = {
            "item_id": "current", "media_type": "episode", "series_name": "Café",
            "season": 0, "episode": 2, "rating": 8.5, "votes": 1234, "duration_secs": 1800,
            "resume_pos_secs": 210, "unique_ids": {"tvdb": "123", "imdb": "tt456"},
            "stream_url": self.sources[0]["stream_url"], "media_source_id": "uhd",
            "available_sources": self.sources,
        }
        self.default.ipc_call = Mock(return_value=self.play)
        self.list_item = self.gui.ListItem.return_value
        self.tag = self.list_item.getVideoInfoTag.return_value

    def test_sticky_choice_resolves_episode_and_advertises_next(self):
        self.argv[2:] = [
            "?auto_version=true&prefer_tier=1080&resume=false",
            "resume:true",
        ]
        self.play["next_episode"] = {
            "id": "next", "series_name": "Café", "season": "0", "episode": "3",
            "premiered": "2026-08-01T12:00:00Z", "runtime": 900,
            "show_poster": "poster.jpg", "thumb": "episode.jpg", "show_fanart": "",
        }
        self.default.resolve_play("current")

        self.gui.Dialog.assert_not_called()
        self.plugin.setResolvedUrl.assert_called_once_with(42, True, self.list_item)
        self.gui.ListItem.assert_called_once_with(path=self.sources[1]["stream_url"], offscreen=True)
        self.list_item.setSubtitles.assert_called_once_with(["https://stream.example/hd.srt"])
        self.xbmc.AudioStreamDetail.assert_called_once_with(codec="aac", channels=2, language="eng")
        self.tag.setResumePoint.assert_called_once_with(0.0, 1800.0)
        self.tag.setTvShowTitle.assert_called_once_with("Café")
        self.tag.setSeason.assert_called_once_with(0)
        self.tag.setEpisode.assert_called_once_with(2)
        self.tag.setRating.assert_called_once_with(8.5, 1234, "default", True)
        self.tag.setUniqueIDs.assert_called_once_with(self.play["unique_ids"], defaultuniqueid="imdb")
        self.assertEqual(self.properties["jellykodi.media_source_id"], "hd")
        self.assertEqual(self.properties["jellykodi.version_tier"], "1080")
        self.assertEqual(self.properties["jellykodi.next_media_type"], "Video")

        self.xbmc.executebuiltin.assert_not_called()
        self.xbmc.executeJSONRPC.assert_not_called()
        blob = self.properties["jellykodi.upnext_payload"]
        self.assertRegex(blob, r"^[0-9a-f]+$")
        payload = json.loads(bytes.fromhex(blob))
        self.assertEqual(payload["play_info"], {
            "item_id": "next", "auto_resume": False, "force_transcode": False,
            "prefer_name": "1080p WEB-DL", "prefer_tier": 1080, "prefer_hdr": "",
            "account_key": "",
        })
        play_url = urlsplit(payload["play_url"])
        self.assertEqual((play_url.scheme, play_url.netloc), ("plugin", "plugin.video.jellykodi"))
        self.assertEqual(parse_qs(play_url.query, keep_blank_values=True), {
            "mode": ["play"], "id": ["next"], "resume": ["false"],
            "auto_version": ["true"], "prefer_name": ["1080p WEB-DL"],
            "prefer_tier": ["1080"], "prefer_hdr": [""], "account_key": [""],
        })
        current, nxt = payload["current_episode"], payload["next_episode"]
        self.assertEqual((current["episodeid"], current["runtime"]), ("current", 1800))
        self.assertEqual((nxt["episodeid"], nxt["season"], nxt["episode"]), ("next", 0, 3))
        self.assertEqual((nxt["showtitle"], nxt["firstaired"], nxt["runtime"]), ("Café", "2026-08-01", 900))
        self.assertEqual(nxt["art"], {"tvshow.poster": "poster.jpg", "thumb": "episode.jpg"})

    def test_no_sticky_match_uses_best_source_without_prompt(self):
        self.properties["jellykodi.upnext_payload"] = "deadbeef"
        self.argv[2] = "?auto_version=true&prefer_tier=720&resume=false"
        self.default.ADDON.getSetting.return_value = "false"
        self.play.update(stream_url=self.sources[1]["stream_url"], media_source_id="hd")
        self.default.resolve_play("current")
        self.gui.Dialog.assert_not_called()
        self.gui.ListItem.assert_called_once_with(path=self.sources[0]["stream_url"], offscreen=True)
        self.assertEqual(self.properties["jellykodi.version_hdr"], "dolbyvision")
        self.assertNotIn("jellykodi.upnext_payload", self.properties)
        self.assertNotIn("jellykodi.next_media_type", self.properties)
        self.xbmc.executebuiltin.assert_not_called()

    def test_explicit_source_wins_over_sticky_preference(self):
        self.argv[2] = "?source=uhd&auto_version=true&prefer_tier=1080&resume=false"
        self.default.resolve_play("current")
        self.default.ipc_call.assert_called_once_with("PLAY current uhd", timeout=30.0, wait_daemon=10.0)
        self.gui.Dialog.assert_not_called()
        self.gui.ListItem.assert_called_once_with(path=self.sources[0]["stream_url"], offscreen=True)

    def test_no_sticky_match_and_cancelled_prompt_does_not_resolve(self):
        self.argv[2] = "?auto_version=true&prefer_tier=720&resume=false"
        self.default.ADDON.getSetting.return_value = "true"
        self.gui.Dialog.return_value.select.return_value = -1
        self.default.resolve_play("current")
        self.gui.Dialog.return_value.select.assert_called_once_with(
            "Choose Version", ["4K Remux", "1080p WEB-DL"]
        )
        self.plugin.setResolvedUrl.assert_called_once_with(42, False, self.list_item)
        self.plugin.endOfDirectory.assert_not_called()
        self.gui.Window.assert_not_called()
        self.xbmc.executebuiltin.assert_not_called()

    def test_widget_specials_keep_season_zero_and_default_provider(self):
        self.default.render_items([{
            "plugin_url": "plugin://special", "title": "Special", "media_type": "episode",
            "series_name": "Café", "season": 0, "episode": 1,
            "unique_ids": {"tmdb": "33", "tvdb": "44"}, "is_playable": True,
            "community_rating": 8.0, "votes": 321,
        }], "episodes")
        self.plugin.addDirectoryItems.assert_called_once_with(
            42, [("plugin://special", self.list_item, False)], 1
        )
        self.list_item.setLabel2.assert_called_once_with("S00E01")
        self.tag.setTvShowTitle.assert_called_once_with("Café")
        self.tag.setSeason.assert_called_once_with(0)
        self.tag.setEpisode.assert_called_once_with(1)
        self.tag.setRating.assert_called_once_with(8.0, 321, "default", True)
        self.tag.setUniqueIDs.assert_called_once_with(
            {"tmdb": "33", "tvdb": "44"}, defaultuniqueid="tvdb"
        )

    def test_resolve_play_sets_play_method_and_omits_stream_url(self):
        self.argv[2] = "?source=uhd"
        self.play["play_method"] = "DirectStream"
        self.default.resolve_play("current")
        self.assertEqual(self.properties["jellykodi.play_method"], "DirectStream")
        self.assertNotIn("jellykodi.stream_url", self.properties)

    def test_resolve_play_carries_daemon_account_key_across_config_change(self):
        self.argv[2] = "?source=uhd&resume=false"
        self.play["account_key"] = "old-server|old-user"
        self.default.addon_config.load_config = Mock(
            return_value={"server_id": "new-server", "user_id": "new-user"}
        )
        self.default.resolve_play("current")
        self.assertEqual(
            self.properties["jellykodi.account_key"], "old-server|old-user"
        )

    def test_resolve_play_rejects_stale_account_key(self):
        self.play["account_key"] = "srv-new|u1"
        self.argv[2] = "?account_key=srv-old%7Cu1&auto_version=true&resume=false"
        self.default.resolve_play("current")
        self.plugin.setResolvedUrl.assert_called_once_with(42, False, self.list_item)
        self.assertNotIn("jellykodi.account_key", self.properties)

    def test_resolve_play_accepts_matching_account_key(self):
        self.play["account_key"] = "srv|u1"
        self.default.ADDON.getSetting.return_value = "false"
        self.argv[2] = "?account_key=srv%7Cu1&auto_version=true&resume=false"
        self.default.resolve_play("current")
        self.default.ipc_call.assert_called_once_with(
            "PLAY current - srv|u1", timeout=30.0, wait_daemon=10.0
        )
        self.plugin.setResolvedUrl.assert_called_once_with(42, True, self.list_item)

    def test_resolve_play_accepts_endpoint_alias_for_canonical_key(self):
        self.play["account_key"] = "srv|u1"
        self.default.ADDON.getSetting.return_value = "false"
        self.argv[2] = (
            "?account_key=endpoint%3Ahttp%3A%2F%2Fjf.test%7Cu1"
            "&auto_version=true&resume=false"
        )
        self.default.resolve_play("current")
        self.plugin.setResolvedUrl.assert_called_once_with(42, True, self.list_item)

    def test_resolve_play_rejects_different_canonical_server(self):
        self.play["account_key"] = "srv-new|u1"
        self.default.ADDON.getSetting.return_value = "false"
        self.argv[2] = "?account_key=srv-old%7Cu1&auto_version=true&resume=false"
        self.default.resolve_play("current")
        self.plugin.setResolvedUrl.assert_called_once_with(42, False, self.list_item)

    def test_upnext_payload_carries_account_key(self):
        self.play["account_key"] = "srv|u1"
        self.play["next_episode"] = {"id": "next", "series_name": "Show"}
        self.default.ADDON.getSetting.return_value = "false"
        self.argv[2] = "?auto_version=true&resume=false"
        self.default.resolve_play("current")
        payload = json.loads(
            bytes.fromhex(self.properties["jellykodi.upnext_payload"])
        )
        self.assertEqual(payload["play_info"]["account_key"], "srv|u1")
        play_url = urlsplit(payload["play_url"])
        self.assertEqual(
            parse_qs(play_url.query, keep_blank_values=True)["account_key"],
            ["srv|u1"],
        )


class UpNextServiceTest(KodiTest):
    def setUp(self):
        super().setUp()
        self.service = self.load_addon("service")

    def test_notification_plays_next_with_url_encoded_preferences(self):
        info = {"item_id": "next/2&x", "prefer_name": "Café 4K+HDR & DV",
                "prefer_tier": 2160, "prefer_hdr": "dolbyvision"}
        data = json.dumps([json.dumps(info, ensure_ascii=False).encode().hex()])
        self.service.UpNextMonitor().onNotification(
            "UpNextProvider.Signal", "Other.plugin.video.jellykodi_play_action", data
        )
        self.assert_play_media("next/2&x", "Café 4K+HDR & DV", "2160", "dolbyvision")

    def test_notification_carries_account_key_into_play_url(self):
        info = {"item_id": "next", "account_key": "srv|u1"}
        self.service.UpNextMonitor().onNotification(
            "UpNextProvider.Signal",
            "Other.plugin.video.jellykodi_play_action",
            json.dumps([json.dumps(info).encode().hex()]),
        )
        command = self.xbmc.executebuiltin.call_args.args[0]
        match = re.fullmatch(r"PlayMedia\((.*)\)", command)
        url = urlsplit(match.group(1))
        self.assertEqual(
            parse_qs(url.query, keep_blank_values=True)["account_key"],
            ["srv|u1"],
        )

    def test_play_next_carries_account_key(self):
        sock = Mock()
        sock.__enter__ = Mock(return_value=sock)
        sock.__exit__ = Mock(return_value=False)
        sock.recv.return_value = json.dumps({"id": "next"}).encode("utf-8")
        with patch.object(
            self.service, "sock_path", return_value="/tmp/j.sock"
        ), patch.object(self.service.socket, "socket", return_value=sock):
            self.service._play_next(
                "current", "show", "1080p", "1080", "", "srv|u1"
            )
        sock.sendall.assert_called_once_with(b"NEXT current show srv|u1\n")
        command = self.xbmc.executebuiltin.call_args.args[0]
        match = re.fullmatch(r"PlayMedia\((.*)\)", command)
        url = urlsplit(match.group(1))
        self.assertEqual(
            parse_qs(url.query, keep_blank_values=True)["account_key"],
            ["srv|u1"],
        )

    def test_notification_accepts_base64_payload(self):
        info = {"item_id": "next-b64", "prefer_name": "1080p",
                "prefer_tier": 1080, "prefer_hdr": ""}
        encoded = base64.b64encode(json.dumps(info).encode()).decode("ascii")
        self.service.UpNextMonitor().onNotification(
            "upnextprovider.SIGNAL", "Other.plugin.video.jellykodi_play_action", json.dumps([encoded])
        )
        self.assert_play_media("next-b64", "1080p", "1080", "")

    def test_daemon_cmdline_classifier_excludes_setup_helpers(self):
        bin_path = "/usr/bin/jellykodi-rs"
        self.assertTrue(
            self.service._cmdline_is_daemon(
                b"/usr/bin/jellykodi-rs\x00", bin_path
            )
        )
        self.assertTrue(
            self.service._cmdline_is_daemon(
                b"/usr/bin/jellykodi-rs\x00--config\x00x\x00", bin_path
            )
        )
        self.assertFalse(
            self.service._cmdline_is_daemon(
                b"/usr/bin/jellykodi-rs\x00setup\x00quick-connect\x00--url\x00http://x\x00",
                bin_path,
            )
        )
        self.assertFalse(
            self.service._cmdline_is_daemon(
                b"/usr/bin/jellykodi-rs\x00setup\x00discover\x00", bin_path
            )
        )

    def test_on_av_started_sends_upnext_jsonrpc_and_consumes_payload(self):
        blob = json.dumps({"next_episode": {"episodeid": "ep2"}}).encode("utf-8").hex()
        self.properties.update({
            "jellykodi.item_id": "ep1",
            "jellykodi.duration": "1241",
            "jellykodi.upnext_payload": blob,
        })
        self.xbmc.executeJSONRPC.return_value = '{"id":1,"jsonrpc":"2.0","result":"OK"}'
        self.service.notify_daemon = Mock()
        player = self.service.UnifiedJellyPlayer()
        player.isPlayingVideo = Mock(return_value=True)
        player.getTime = Mock(return_value=0.0)
        player.getPlayingFile = Mock(return_value="https://jellyfin.example/Videos/ep1/stream")

        player.onAVStarted()

        self.xbmc.executeJSONRPC.assert_called_once()
        rpc = json.loads(self.xbmc.executeJSONRPC.call_args.args[0])
        self.assertEqual(rpc, {
            "jsonrpc": "2.0",
            "method": "JSONRPC.NotifyAll",
            "params": {
                "sender": "plugin.video.jellykodi.SIGNAL",
                "message": "upnext_data",
                "data": [blob],
            },
            "id": 1,
        })
        self.assertNotIn("jellykodi.upnext_payload", self.properties)

        # Second onAVStarted must not re-send a consumed payload.
        player.onAVStarted()
        self.xbmc.executeJSONRPC.assert_called_once()

    def test_on_av_started_skips_mismatched_upnext_payload(self):
        self.properties.update({
            "jellykodi.item_id": "ep2",
            "jellykodi.play_session_id": "sess2",
            "jellykodi.upnext_payload": "7b7d",
        })
        self.service.notify_daemon = Mock()
        player = self.service.UnifiedJellyPlayer()
        player.item_id = "ep1"
        player.play_session_id = "sess1"
        player._notify_upnext()
        self.xbmc.executeJSONRPC.assert_not_called()
        self.assertEqual(self.properties["jellykodi.upnext_payload"], "7b7d")

        # Same item restarted with a newer play session must not be consumed by the old session.
        player.item_id = "ep2"
        player._notify_upnext()
        self.xbmc.executeJSONRPC.assert_not_called()
        self.assertEqual(self.properties["jellykodi.upnext_payload"], "7b7d")

    def test_unrelated_or_invalid_notification_never_starts_playback(self):
        sender = "upnextprovider.signal"
        action = "Other.plugin.video.jellykodi_play_action"
        valid = json.dumps([json.dumps({"item_id": "next"}).encode().hex()])
        no_id = json.dumps([json.dumps({"prefer_tier": 2160}).encode().hex()])
        for args in (("unrelated", action, valid), (sender, "Other.upnext_data", valid),
                     (sender, action, '["not hex"]'), (sender, action, no_id)):
            with self.subTest(args=args):
                self.service.UpNextMonitor().onNotification(*args)
                self.xbmc.executebuiltin.assert_not_called()

    def test_playback_end_only_autoplays_when_upnext_is_absent(self):
        props = {
            "jellykodi.item_id": "current", "jellykodi.series_id": "show",
            "jellykodi.version_name": "4K Remux", "jellykodi.version_tier": "2160",
            "jellykodi.version_hdr": "dolbyvision", "jellykodi.upnext_payload": "7b7d",
        }
        self.service.notify_daemon = Mock()
        self.service._setting_on = Mock(return_value=True)
        for installed in (True, False):
            with self.subTest(upnext_installed=installed):
                self.properties.update(props)
                player = self.service.UnifiedJellyPlayer()
                player.item_id = "current"
                player.series_id = "show"
                player.getTime = Mock(return_value=0.0)
                player.getTotalTime = Mock(return_value=0.0)
                self.xbmc.getCondVisibility.return_value = installed
                with patch.object(self.service, "_play_next") as play_next:
                    player.onPlayBackEnded()
                    if installed:
                        play_next.assert_not_called()
                    else:
                        play_next.assert_called_once_with("current", "show", "4K Remux", "2160", "dolbyvision", "")
                self.assertEqual(self.properties, {})

    def test_ignored_playback_end_skips_play_next(self):
        self.properties.update(
            {"jellykodi.item_id": "current", "jellykodi.series_id": "show"}
        )
        self.service.notify_daemon = Mock(
            return_value={"ok": True, "ignored": "stale_account"}
        )
        self.service._setting_on = Mock(return_value=True)
        self.xbmc.getCondVisibility.return_value = False
        player = self.service.UnifiedJellyPlayer()
        player.item_id = "current"
        player.series_id = "show"
        player.getTime = Mock(return_value=0.0)
        player.getTotalTime = Mock(return_value=0.0)
        with patch.object(self.service, "_play_next") as play_next:
            player.onPlayBackEnded()
            play_next.assert_not_called()

    def test_premature_playback_end_reports_current_pos_and_skips_play_next(self):
        self.service.notify_daemon = Mock()
        self.service._setting_on = Mock(return_value=True)
        self.xbmc.getCondVisibility.return_value = False
        for pos, duration in ((3331.0, 5499.0), (89.9, 100.0), (0.0, 100.0)):
            with self.subTest(pos=pos, duration=duration):
                self.properties.update({
                    "jellykodi.item_id": "current",
                    "jellykodi.series_id": "show",
                    "jellykodi.version_name": "4K Remux",
                    "jellykodi.version_tier": "2160",
                    "jellykodi.version_hdr": "dolbyvision",
                })
                self.service.notify_daemon.reset_mock()
                player = self.service.UnifiedJellyPlayer()
                player.item_id = "current"
                player.series_id = "show"
                player.current_pos = pos
                player.duration = duration
                player.getTime = Mock(return_value=pos)
                player.getTotalTime = Mock(return_value=duration)
                with patch.object(self.service, "_play_next") as play_next:
                    player.onPlayBackEnded()
                    play_next.assert_not_called()
                self.service.notify_daemon.assert_called_once_with({
                    "event": "stopped",
                    "item_id": "current",
                    "media_source_id": "",
                    "play_session_id": "",
                    "play_method": "DirectPlay",
                    "pos": pos,
                    "duration": duration,
                })
                self.assertEqual(self.properties, {})

    def test_completed_playback_end_reports_duration_and_autoplays(self):
        self.service.notify_daemon = Mock()
        self.service._setting_on = Mock(return_value=True)
        self.xbmc.getCondVisibility.return_value = False
        for pos, duration in ((90.0, 100.0), (98.5, 100.0)):
            with self.subTest(pos=pos, duration=duration):
                self.properties.update({
                    "jellykodi.item_id": "current",
                    "jellykodi.series_id": "show",
                    "jellykodi.version_name": "4K Remux",
                    "jellykodi.version_tier": "2160",
                    "jellykodi.version_hdr": "dolbyvision",
                })
                self.service.notify_daemon.reset_mock()
                player = self.service.UnifiedJellyPlayer()
                player.item_id = "current"
                player.series_id = "show"
                player.current_pos = pos
                player.duration = duration
                player.getTime = Mock(return_value=pos)
                player.getTotalTime = Mock(return_value=duration)
                with patch.object(self.service, "_play_next") as play_next:
                    player.onPlayBackEnded()
                    play_next.assert_called_once_with("current", "show", "4K Remux", "2160", "dolbyvision", "")
                self.service.notify_daemon.assert_called_once_with({
                    "event": "ended",
                    "item_id": "current",
                    "media_source_id": "",
                    "play_session_id": "",
                    "play_method": "DirectPlay",
                    "pos": duration,
                    "duration": duration,
                })
                self.assertEqual(self.properties, {})

    def test_playback_end_refreshes_stale_position_before_classifying(self):
        # The 2s service loop samples position, so a natural end can arrive with
        # the cached value below the threshold. The callback must use the live
        # getTime() reading, not the stale sample, and treat it as completed.
        self.service.notify_daemon = Mock()
        self.service._setting_on = Mock(return_value=True)
        self.xbmc.getCondVisibility.return_value = False
        self.properties.update({
            "jellykodi.item_id": "current",
            "jellykodi.series_id": "show",
            "jellykodi.version_name": "4K Remux",
            "jellykodi.version_tier": "2160",
            "jellykodi.version_hdr": "dolbyvision",
        })
        player = self.service.UnifiedJellyPlayer()
        player.item_id = "current"
        player.series_id = "show"
        player.current_pos = 50.0  # stale sample from the last loop tick
        player.duration = 100.0
        player.getTime = Mock(return_value=99.5)
        player.getTotalTime = Mock(return_value=100.0)
        with patch.object(self.service, "_play_next") as play_next:
            player.onPlayBackEnded()
            play_next.assert_called_once_with("current", "show", "4K Remux", "2160", "dolbyvision", "")
        self.service.notify_daemon.assert_called_once_with({
            "event": "ended",
            "item_id": "current",
            "media_source_id": "",
            "play_session_id": "",
            "play_method": "DirectPlay",
            "pos": 100.0,
            "duration": 100.0,
        })
        self.assertEqual(self.properties, {})

    def test_playback_end_uses_playing_source_duration(self):
        # Multi-version items: the stored duration is the item's, but the source
        # that actually played can be shorter. Classify against getTotalTime(),
        # not the stale item duration, or a real completion looks premature.
        self.service.notify_daemon = Mock()
        self.service._setting_on = Mock(return_value=True)
        self.xbmc.getCondVisibility.return_value = False
        self.properties.update({
            "jellykodi.item_id": "current",
            "jellykodi.series_id": "show",
            "jellykodi.version_name": "1080p WEB-DL",
            "jellykodi.version_tier": "1080",
            "jellykodi.version_hdr": "",
        })
        player = self.service.UnifiedJellyPlayer()
        player.item_id = "current"
        player.series_id = "show"
        player.current_pos = 88.0
        player.duration = 100.0  # item's stored duration
        player.getTime = Mock(return_value=88.0)
        player.getTotalTime = Mock(return_value=90.0)  # source that played
        with patch.object(self.service, "_play_next") as play_next:
            player.onPlayBackEnded()
            play_next.assert_called_once_with("current", "show", "1080p WEB-DL", "1080", "", "")
        self.service.notify_daemon.assert_called_once_with({
            "event": "ended",
            "item_id": "current",
            "media_source_id": "",
            "play_session_id": "",
            "play_method": "DirectPlay",
            "pos": 90.0,
            "duration": 90.0,
        })
        self.assertEqual(self.properties, {})

    def test_playback_end_uses_cached_source_duration_when_eof_reads_fail(self):
        # The playback loop caches getTotalTime(), so self.duration is the played
        # source's length, not item metadata. With both EOF reads failing, 88s of
        # a cached 90s source completes even though metadata says 100s.
        self.service.notify_daemon = Mock()
        self.service._setting_on = Mock(return_value=True)
        self.xbmc.getCondVisibility.return_value = False
        self.properties.update({
            "jellykodi.item_id": "current",
            "jellykodi.series_id": "show",
            "jellykodi.version_name": "1080p WEB-DL",
            "jellykodi.version_tier": "1080",
            "jellykodi.version_hdr": "",
        })
        player = self.service.UnifiedJellyPlayer()
        player.item_id = "current"
        player.series_id = "show"
        player.current_pos = 88.0
        player.duration = 90.0  # cached from getTotalTime() while playing
        player.getTime = Mock(side_effect=RuntimeError("not playing"))
        player.getTotalTime = Mock(side_effect=RuntimeError("not playing"))
        with patch.object(self.service, "_play_next") as play_next:
            player.onPlayBackEnded()
            play_next.assert_called_once_with("current", "show", "1080p WEB-DL", "1080", "", "")
        self.service.notify_daemon.assert_called_once_with({
            "event": "ended",
            "item_id": "current",
            "media_source_id": "",
            "play_session_id": "",
            "play_method": "DirectPlay",
            "pos": 90.0,
            "duration": 90.0,
        })
        self.assertEqual(self.properties, {})

    def test_cache_played_duration_overrides_metadata(self):
        player = self.service.UnifiedJellyPlayer()
        player.duration = 100.0  # item metadata
        player.getTotalTime = Mock(return_value=90.0)  # played source length
        player._cache_played_duration()
        self.assertEqual(player.duration, 90.0)

    def test_cache_played_duration_keeps_metadata_when_unknown(self):
        player = self.service.UnifiedJellyPlayer()
        player.duration = 100.0
        player.getTotalTime = Mock(return_value=0.0)
        player._cache_played_duration()
        self.assertEqual(player.duration, 100.0)

    def test_cache_played_duration_keeps_duration_when_player_raises(self):
        player = self.service.UnifiedJellyPlayer()
        player.duration = 100.0
        player.getTotalTime = Mock(side_effect=RuntimeError("not playing"))
        player._cache_played_duration()
        self.assertEqual(player.duration, 100.0)

    def test_playback_end_stays_stopped_when_progress_unknown(self):
        # A truncated read can fire onPlayBackEnded() while getTime() is gone and
        # the cached position is stale (a stalled stream can sit on an old
        # position for a long time). Wall time is not playback time, so the
        # fallback must not guess completion: a low cached position reports
        # stopped and skips auto-advance, preserving the truncation fix.
        self.service.notify_daemon = Mock()
        self.service._setting_on = Mock(return_value=True)
        self.xbmc.getCondVisibility.return_value = False
        self.properties.update({
            "jellykodi.item_id": "current",
            "jellykodi.series_id": "show",
        })
        player = self.service.UnifiedJellyPlayer()
        player.item_id = "current"
        player.current_pos = 10.0  # cached long ago on a 60s item
        player.duration = 60.0
        player.getTime = Mock(side_effect=RuntimeError("not playing"))
        player.getTotalTime = Mock(return_value=60.0)
        with patch.object(self.service, "_play_next") as play_next:
            player.onPlayBackEnded()
            play_next.assert_not_called()
        self.service.notify_daemon.assert_called_once_with({
            "event": "stopped",
            "item_id": "current",
            "media_source_id": "",
            "play_session_id": "",
            "play_method": "DirectPlay",
            "pos": 10.0,
            "duration": 60.0,
        })
        self.assertEqual(self.properties, {})

    def test_playback_end_falls_back_to_cached_when_player_raises(self):
        # Both getTime() and getTotalTime() can raise once playback stops; the
        # cached sample and duration must be used rather than erroring out.
        self.service.notify_daemon = Mock()
        self.service._setting_on = Mock(return_value=True)
        self.xbmc.getCondVisibility.return_value = False
        self.properties.update({
            "jellykodi.item_id": "current",
            "jellykodi.series_id": "show",
        })
        player = self.service.UnifiedJellyPlayer()
        player.item_id = "current"
        player.current_pos = 40.0
        player.duration = 100.0
        player.getTime = Mock(side_effect=RuntimeError("not playing"))
        player.getTotalTime = Mock(side_effect=RuntimeError("not playing"))
        with patch.object(self.service, "_play_next") as play_next:
            player.onPlayBackEnded()
            play_next.assert_not_called()
        self.service.notify_daemon.assert_called_once_with({
            "event": "stopped",
            "item_id": "current",
            "media_source_id": "",
            "play_session_id": "",
            "play_method": "DirectPlay",
            "pos": 40.0,
            "duration": 100.0,
        })
        self.assertEqual(self.properties, {})

    def test_old_session_cleanup_preserves_new_episode_properties(self):
        self.properties.update({
            "jellykodi.item_id": "next",
            "jellykodi.play_session_id": "sess-next",
            "jellykodi.version_tier": "1080",
            "jellykodi.upnext_payload": "7b7d",
        })
        player = self.service.UnifiedJellyPlayer()
        player.item_id = "current"
        player.play_session_id = "sess-current"
        player._clear_session()
        self.assertEqual(player.item_id, "")
        self.assertEqual(self.properties, {
            "jellykodi.item_id": "next",
            "jellykodi.play_session_id": "sess-next",
            "jellykodi.version_tier": "1080",
            "jellykodi.upnext_payload": "7b7d",
        })

    def test_old_session_cleanup_preserves_restarted_same_item_session(self):
        self.properties.update({
            "jellykodi.item_id": "current",
            "jellykodi.play_session_id": "sess-new",
            "jellykodi.upnext_payload": "7b7d",
        })
        player = self.service.UnifiedJellyPlayer()
        player.item_id = "current"
        player.play_session_id = "sess-old"
        player._clear_session()
        self.assertEqual(player.item_id, "")
        self.assertEqual(player.play_session_id, "")
        self.assertEqual(self.properties, {
            "jellykodi.item_id": "current",
            "jellykodi.play_session_id": "sess-new",
            "jellykodi.upnext_payload": "7b7d",
        })

    def test_completed_playback_end_reports_next_media_type(self):
        self.service.notify_daemon = Mock()
        self.service._setting_on = Mock(return_value=True)
        self.xbmc.getCondVisibility.return_value = False
        self.properties.update({
            "jellykodi.item_id": "current",
            "jellykodi.series_id": "show",
            "jellykodi.next_media_type": "Video",
        })
        player = self.service.UnifiedJellyPlayer()
        player._capture_ids()
        self.assertEqual(player.next_media_type, "Video")
        self.properties["jellykodi.next_media_type"] = "Audio"
        self.properties["jellykodi.series_id"] = ""
        player.current_pos = 100.0
        player.duration = 100.0
        player.getTime = Mock(return_value=100.0)
        player.getTotalTime = Mock(return_value=100.0)
        with patch.object(self.service, "_play_next") as play_next:
            player.onPlayBackEnded()
            play_next.assert_called_once_with("current", "show", "", "", "", "")
        self.service.notify_daemon.assert_called_once_with({
            "event": "ended",
            "item_id": "current",
            "media_source_id": "",
            "play_session_id": "",
            "play_method": "DirectPlay",
            "pos": 100.0,
            "duration": 100.0,
            "next_media_type": "Video",
        })
        self.assertEqual(self.properties, {})

    def test_playback_end_omits_next_media_type_without_next_playback_handler(self):
        self.service.notify_daemon = Mock()
        self.service._setting_on = Mock(return_value=False)
        self.xbmc.getCondVisibility.return_value = False
        self.properties.update({
            "jellykodi.item_id": "current",
            "jellykodi.series_id": "show",
        })
        player = self.service.UnifiedJellyPlayer()
        player.item_id = "current"
        player.series_id = "show"
        player.next_media_type = "Video"
        player.current_pos = 100.0
        player.duration = 100.0
        player.getTime = Mock(return_value=100.0)
        player.getTotalTime = Mock(return_value=100.0)
        with patch.object(self.service, "_play_next") as play_next:
            player.onPlayBackEnded()
            play_next.assert_not_called()
        self.service.notify_daemon.assert_called_once_with({
            "event": "ended",
            "item_id": "current",
            "media_source_id": "",
            "play_session_id": "",
            "play_method": "DirectPlay",
            "pos": 100.0,
            "duration": 100.0,
        })
        self.assertEqual(self.properties, {})

    def test_refresh_visible_container_gates_on_media_or_home(self):
        self.xbmc.getCondVisibility.side_effect = lambda _cond: False
        self.assertFalse(self.service._refresh_visible_container())
        self.xbmc.executebuiltin.assert_not_called()
        for visible_cond in ("Window.IsMedia", "Window.IsVisible(home)"):
            with self.subTest(cond=visible_cond):
                self.xbmc.getCondVisibility.side_effect = (
                    lambda cond, c=visible_cond: cond == c
                )
                self.assertTrue(self.service._refresh_visible_container())
        self.assertEqual(self.xbmc.executebuiltin.call_count, 2)
        self.xbmc.executebuiltin.assert_called_with("Container.Refresh")

    def test_playback_stopped_and_error_refresh_live_position(self):
        self.service.notify_daemon = Mock()
        for callback in ("onPlayBackStopped", "onPlayBackError"):
            with self.subTest(callback=callback):
                self.properties.clear()
                self.properties.update({
                    "jellykodi.item_id": "current",
                    "jellykodi.play_session_id": "sess-1",
                    "jellykodi.play_method": "Transcode",
                })
                self.service.notify_daemon.reset_mock()
                player = self.service.UnifiedJellyPlayer()
                player.item_id = "current"
                player.play_session_id = "sess-1"
                player.play_method = "Transcode"
                player.current_pos = 10.0
                player.duration = 100.0
                player.getTime = Mock(return_value=42.5)
                getattr(player, callback)()
                expected = {
                    "event": "stopped",
                    "item_id": "current",
                    "media_source_id": "",
                    "play_session_id": "sess-1",
                    "play_method": "Transcode",
                    "pos": 42.5,
                    "duration": 100.0,
                }
                if callback == "onPlayBackError":
                    expected["failed"] = True
                self.service.notify_daemon.assert_called_once_with(expected)
                self.assertNotIn("jellykodi.play_method", self.properties)


class ContextIpcTest(KodiTest):
    def test_fragmented_play_response_stops_at_newline(self):
        context = self.load_addon("context")
        encoded = json.dumps({"available_sources": [{"name": "Café"}]}, ensure_ascii=False).encode()
        cut = encoded.index("é".encode()) + 1
        with patch.object(context.socket, "socket") as socket_factory:
            connection = socket_factory.return_value.__enter__.return_value
            connection.recv.side_effect = [encoded[:cut], encoded[cut:] + b"\n"]
            context.xbmcvfs.translatePath.return_value = "/mock/profile"
            self.assertEqual(context._ipc("PLAY item"), {"available_sources": [{"name": "Café"}]})
        connection.sendall.assert_called_once_with(b"PLAY item\n")
        self.assertEqual(connection.recv.call_count, 2)

    def test_fragmented_daemon_error_at_eof_is_reported(self):
        context = self.load_addon("context")
        with patch.object(context.socket, "socket") as socket_factory:
            connection = socket_factory.return_value.__enter__.return_value
            connection.recv.side_effect = [b'{"error":', b'"source unavailable"}', b""]
            context.xbmcvfs.translatePath.return_value = "/mock/profile"
            with self.assertRaisesRegex(RuntimeError, "^source unavailable$"):
                context._ipc("PLAY item")


if __name__ == "__main__":
    unittest.main()
