"""Sticky Up Next matching. Run with python3 tests/test_version_match.py."""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "plugin.video.jellykodi"))

from version_match import match_sticky, source_class


class SourceClassTest(unittest.TestCase):
    def test_remux_is_not_bluray(self):
        self.assertEqual(source_class("Bluray-2160p Remux"), "remux")
        self.assertEqual(source_class("Bluray-2160p"), "bluray")
        self.assertEqual(source_class("Blu-ray 1080p"), "bluray")
        self.assertEqual(source_class("WEB-DL 1080p"), "web")


class StickyMatchTest(unittest.TestCase):
    def setUp(self):
        # Best-first: 4K remux, 4K bluray encode, 1080p web.
        self.avail = [
            {"id": "remux", "name": "Bluray-2160p Remux", "tier": 2160, "hdr": "dolbyvision"},
            {"id": "bluray", "name": "Bluray-2160p x265", "tier": 2160, "hdr": "dolbyvision"},
            {"id": "same", "name": "2160p HEVC TrueHD Atmos DV HDR10Plus", "tier": 2160, "hdr": "dolbyvision"},
            {"id": "web", "name": "1080p WEB-DL", "tier": 1080, "hdr": ""},
        ]

    def test_exact_cleaned_label_matches_across_groups(self):
        chosen = match_sticky(
            self.avail, "2160p HEVC TrueHD Atmos DV HDR10Plus", 2160, "dolbyvision"
        )
        self.assertEqual(chosen["id"], "same")

    def test_bluray_encode_does_not_jump_to_remux(self):
        chosen = match_sticky(self.avail, "Bluray-2160p x264", 2160, "dolbyvision")
        self.assertEqual(chosen["id"], "bluray")

    def test_cropped_tier_matches_full_frame_same_tier(self):
        cropped_only = [
            {"id": "full", "name": "2160p WEB-DL", "tier": 2160, "hdr": "hdr10"},
            {"id": "hd", "name": "1080p WEB-DL", "tier": 1080, "hdr": "hdr10"},
        ]
        chosen = match_sticky(cropped_only, "2160p HEVC", 2160, "hdr10")
        self.assertEqual(chosen["id"], "full")

    def test_preferred_1080_stays_1080_when_2160_exists(self):
        chosen = match_sticky(self.avail, "1080p WEB-DL", 1080, "")
        self.assertEqual(chosen["id"], "web")

    def test_missing_preferred_tier_returns_none(self):
        self.assertIsNone(match_sticky(self.avail, "720p WEB-DL", 720, ""))

    def test_duplicate_name_stays_on_that_name_when_hdr_does_not_match(self):
        avail = [
            {"id": "other", "name": "1080p WEB-DL", "tier": 1080, "hdr": "hdr10"},
            {"id": "a", "name": "2160p WEB-DL", "tier": 2160, "hdr": ""},
            {"id": "b", "name": "2160p WEB-DL", "tier": 2160, "hdr": "dv"},
        ]
        chosen = match_sticky(avail, "2160p WEB-DL", 1080, "hdr10")
        self.assertEqual(chosen["id"], "a")

    def test_duplicate_label_uses_preferred_hdr(self):
        avail = [
            {"id": "sdr", "name": "2160p WEB-DL", "tier": 2160, "hdr": ""},
            {"id": "hdr", "name": "2160p WEB-DL", "tier": 2160, "hdr": "hdr10"},
        ]
        chosen = match_sticky(avail, "2160p WEB-DL", 2160, "hdr10")
        self.assertEqual(chosen["id"], "hdr")


if __name__ == "__main__":
    unittest.main()
