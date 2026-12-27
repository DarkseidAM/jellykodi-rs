#!/usr/bin/env python3
"""Unit tests for release-please helpers, Kodi <news> injection, and backfill script."""

from __future__ import annotations

import importlib.util
import json
import re
import subprocess
import sys
import tempfile
import unittest
import xml.etree.ElementTree as ET
import zipfile
from pathlib import Path
from unittest import mock

REPO_ROOT = Path(__file__).resolve().parent.parent
SCRIPTS_DIR = REPO_ROOT / "scripts"


def load_module(name: str, filename: str):
    spec = importlib.util.spec_from_file_location(name, SCRIPTS_DIR / filename)
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


set_addon_news = load_module("set_addon_news", "set-addon-news.py")
backfill = load_module("backfill_changelogs", "backfill-changelogs.py")


class ReleaseScriptsTest(unittest.TestCase):
    def test_addon_xml_preserves_header_and_imports_with_release_please_and_news(self):
        addon_xml_src = (REPO_ROOT / "plugin.video.jellykodi" / "addon.xml").read_text(
            encoding="utf-8"
        )
        # Simulate release-please Generic updater on lines containing x-release-please-version.
        new_lines = []
        rp_ver_re = re.compile(r"\d+\.\d+\.\d+")
        for line in addon_xml_src.splitlines():
            if "x-release-please-version" in line:
                line = rp_ver_re.sub("0.8.0", line, count=1)
            new_lines.append(line)
        bumped_xml = "\n".join(new_lines) + "\n"

        changelog = (
            "# Changelog\n\n"
            "## [0.8.0](https://github.com/DarkseidAM/jellykodi-rs/compare/v0.7.3...v0.8.0) (2026-12-27)\n\n"
            "### Features\n\n"
            "* **sync:** support A & B <tags> ([#42](https://github.com/DarkseidAM/jellykodi-rs/pull/42)) "
            "([1234567](https://github.com/DarkseidAM/jellykodi-rs/commit/1234567890abcdef))\n"
        )

        section = set_addon_news.extract_section(changelog, "0.8.0")
        news = set_addon_news.markdown_to_kodi_news(section)
        self.assertIn("[B]Features[/B]", news)
        self.assertIn("sync: support A & B <tags> (#42)", news)
        self.assertNotIn("1234567", news)

        injected = set_addon_news.inject_addon_news(bumped_xml, news)
        # Re-injection must be idempotent/replaceable without duplicating <news>.
        injected_twice = set_addon_news.inject_addon_news(injected, "Updated news")
        self.assertEqual(injected_twice.count("<news>"), 1)

        root = ET.fromstring(injected)
        self.assertEqual(root.attrib["version"], "0.8.0")
        news_el = root.find(".//extension[@point='xbmc.addon.metadata']/news")
        self.assertIsNotNone(news_el)
        assert news_el is not None
        self.assertIn("A & B <tags>", news_el.text or "")

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            zip_path = tmp_path / "plugin.video.jellykodi-0.8.0.zip"
            with zipfile.ZipFile(zip_path, "w") as zf:
                zf.writestr("plugin.video.jellykodi/addon.xml", injected)

            res = subprocess.run(
                [sys.executable, str(SCRIPTS_DIR / "verify-addon-zip.py"), str(zip_path)],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res.returncode, 0, res.stderr + res.stdout)

            repo_out = tmp_path / "repo-dist"
            res2 = subprocess.run(
                [
                    sys.executable,
                    str(SCRIPTS_DIR / "build-kodi-repo.py"),
                    "--plugin-zip",
                    str(zip_path),
                    "--repo-src",
                    str(REPO_ROOT / "repository.jellykodi"),
                    "--out",
                    str(repo_out),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res2.returncode, 0, res2.stderr + res2.stdout)
            addons_xml = (repo_out / "addons.xml").read_text(encoding="utf-8")
            self.assertIn("<news>", addons_xml)
            self.assertIn('version="0.8.0"', addons_xml)

    def test_backfill_changelog_matches_release_please_anchor_regex(self):
        # Exact regex used by release-please Changelog updater (src/updaters/changelog.ts).
        rp_anchor_re = re.compile(r"\n###? v?[0-9\[]", re.DOTALL)

        sec1 = backfill.build_release_section(
            "v0.1.0",
            "2026-11-14",
            None,
            [backfill.CommitRecord("24ecb38000000", "feat: initial client", "")],
        )
        sec2 = backfill.build_release_section(
            "v0.2.9",
            "2026-11-14",
            "v0.2.8",
            [backfill.CommitRecord("2827814000000", "release: v0.2.9 fix collections browse", "")],
        )
        md = backfill.render_changelog([sec1, sec2])
        m = rp_anchor_re.search(md)
        self.assertIsNotNone(m, f"anchor regex did not match:\n{md}")
        assert m is not None
        self.assertEqual(md[m.start() : m.start() + 10], "\n## [0.2.9")
        self.assertIn("### Summary", md)
        self.assertIn("fix collections browse", md)

    def test_backfill_skips_v072_and_filters_chore_deps(self):
        commits = [
            backfill.CommitRecord(
                "d722ecfded392",
                "release: v0.7.3 NextUp parity and stop-time resume_pos",
                "- #24: fake NextUp models play history\n- #23: stop-time resume_pos stays authoritative",
            ),
            backfill.CommitRecord("49d3d49535c39", "release: v0.7.2 premature EOF playback fix", ""),
            backfill.CommitRecord("bc21a36000000", "fix: avoid marking truncated EOF playback as completed", ""),
            backfill.CommitRecord("1e2795c000000", "docs(e2e): update the parity test count (#28)", ""),
            backfill.CommitRecord("95cf86d000000", "chore(deps): bump dependencies", ""),
            backfill.CommitRecord("deadbeef00000", "chore!: drop legacy config key", ""),
        ]
        sec = backfill.build_release_section("v0.7.3", "2026-12-22", "v0.7.1", commits)
        rendered = backfill.render_section_markdown(sec)
        self.assertIn("### Summary", rendered)
        self.assertIn("NextUp parity and stop-time resume_pos", rendered)
        self.assertIn("[#24](https://github.com/DarkseidAM/jellykodi-rs/pull/24)", rendered)
        # Rejected release commit summary from v0.7.2 must not appear as a separate summary,
        # while the underlying fix commit stays visible under Bug Fixes.
        self.assertNotIn("v0.7.2", rendered)
        self.assertIn("avoid marking truncated EOF playback as completed", rendered)
        self.assertIn("### Documentation", rendered)
        self.assertIn("### ⚠ BREAKING CHANGES", rendered)
        self.assertIn("drop legacy config key", rendered)
        self.assertNotIn("bump dependencies", rendered)

    def test_apply_github_dry_run_makes_no_writes(self):
        sec = backfill.build_release_section(
            "v0.7.3",
            "2026-12-22",
            "v0.7.1",
            [backfill.CommitRecord("d722ecfded392", "release: v0.7.3 NextUp parity", "")],
        )
        calls: list[list[str]] = []

        def fake_check_output(cmd, **_kwargs):
            calls.append(cmd)
            return json.dumps([{"tagName": "v0.7.3"}])

        with (
            mock.patch.object(subprocess, "check_output", side_effect=fake_check_output),
            mock.patch.object(subprocess, "check_call") as mock_call,
        ):
            rc = backfill.apply_github_releases([sec], confirm=False)
            self.assertEqual(rc, 0)
            mock_call.assert_not_called()
            self.assertEqual(len(calls), 1)
            self.assertEqual(calls[0][:3], ["gh", "release", "list"])


if __name__ == "__main__":
    unittest.main()
