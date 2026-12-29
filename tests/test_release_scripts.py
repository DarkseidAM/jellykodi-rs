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
release_guards = load_module("release_guards", "release_guards.py")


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

    def test_pages_guard_uses_live_feed_when_higher_github_release_failed_deploy(self):
        allow, reason = release_guards.should_deploy_pages(
            cand_version="0.7.5",
            live_feed_version="0.7.4",
            published_tags=["v0.8.0", "v0.7.4"],
            is_dispatch=False,
        )
        self.assertTrue(allow, reason)
        self.assertIn("0.7.4", reason)

    def test_pages_guard_blocks_downgrade_below_live_feed(self):
        allow, reason = release_guards.should_deploy_pages(
            cand_version="0.7.5",
            live_feed_version="0.8.0",
            published_tags=["v0.8.0"],
            is_dispatch=False,
        )
        self.assertFalse(allow, reason)
        self.assertIn("0.8.0", reason)

    def test_pages_guard_falls_back_to_published_releases_when_live_feed_missing(self):
        allow, reason = release_guards.should_deploy_pages(
            cand_version="0.7.5",
            live_feed_version=None,
            published_tags=["v0.8.0"],
            is_dispatch=False,
        )
        self.assertFalse(allow, reason)
        self.assertIn("0.8.0", reason)

    def test_pages_guard_allows_manual_dispatch(self):
        allow, reason = release_guards.should_deploy_pages(
            cand_version="0.7.5",
            live_feed_version="0.8.0",
            published_tags=["v0.9.0"],
            is_dispatch=True,
        )
        self.assertTrue(allow, reason)
        self.assertIn("manual", reason.lower())

    def test_recover_draft_matches_exact_sha_only(self):
        releases = [
            {"tag_name": "v0.8.2", "draft": False, "body": "already published"},
            {"tag_name": "v0.8.1", "draft": True, "body": "notes 0.8.1\nline 2"},
            {"tag_name": "v0.8.0", "draft": True, "body": "notes 0.8.0"},
            {"tag_name": "v0.8.0-rc1", "draft": True, "body": "prerelease"},
        ]
        tag_shas = {
            "v0.8.2": "sha_a",
            "v0.8.1": "sha_a",
            "v0.8.0": "sha_b",
            "v0.8.0-rc1": "sha_c",
        }
        hit = release_guards.find_draft_release_for_sha(
            releases, "sha_a", lambda tag: tag_shas.get(tag)
        )
        self.assertIsNotNone(hit)
        assert hit is not None
        self.assertEqual(hit["tag_name"], "v0.8.1")
        self.assertEqual(hit["version"], "0.8.1")
        self.assertEqual(hit["body"], "notes 0.8.1\nline 2")
        self.assertEqual(hit["sha"], "sha_a")

        miss = release_guards.find_draft_release_for_sha(
            releases, "sha_c", lambda tag: tag_shas.get(tag)
        )
        self.assertIsNone(miss)

        miss2 = release_guards.find_draft_release_for_sha(
            releases, "sha_missing", lambda tag: tag_shas.get(tag)
        )
        self.assertIsNone(miss2)

    def test_resolve_tag_commit_sha_peels_annotated_tag(self):
        responses = {
            "repos/Owner/Repo/git/ref/tags/v0.8.1": {
                "object": {"type": "tag", "sha": "tag_obj_sha"}
            },
            "repos/Owner/Repo/git/tags/tag_obj_sha": {
                "object": {"type": "commit", "sha": "commit_sha_123"}
            },
            "repos/Owner/Repo/git/ref/tags/v0.8.0": {
                "object": {"type": "commit", "sha": "commit_sha_456"}
            },
        }

        def fake_gh_json(endpoint: str):
            return responses[endpoint]

        with mock.patch.object(release_guards, "gh_api_json", side_effect=fake_gh_json):
            self.assertEqual(
                release_guards.resolve_tag_commit_sha("Owner/Repo", "v0.8.1"),
                "commit_sha_123",
            )
            self.assertEqual(
                release_guards.resolve_tag_commit_sha("Owner/Repo", "v0.8.0"),
                "commit_sha_456",
            )

    def test_write_github_output_uses_random_heredoc_for_multiline(self):
        with tempfile.NamedTemporaryFile(mode="r+", encoding="utf-8") as tmp:
            release_guards.write_github_output(
                tmp.name,
                {"release_created": "true", "body": "line1\nline2\n__EOF__"},
            )
            tmp.seek(0)
            content = tmp.read()
        self.assertIn("release_created=true\n", content)
        m = re.search(r"body<<(__EOF_[0-9a-f]+__)\nline1\nline2\n__EOF__\n\1\n", content)
        self.assertIsNotNone(m, f"unexpected GITHUB_OUTPUT format:\n{content}")

    def test_resolve_tag_commit_sha_retries_and_propagates_failures(self):
        calls: list[str] = []

        def fail(endpoint: str):
            calls.append(endpoint)
            raise subprocess.CalledProcessError(
                1, ["gh"], stderr="gh: HTTP 503 Service Unavailable"
            )

        with (
            mock.patch.object(release_guards, "gh_api_json", side_effect=fail),
            mock.patch.object(release_guards.time, "sleep") as sleep,
        ):
            with self.assertRaises(release_guards.TagLookupError):
                release_guards.resolve_tag_commit_sha("O/R", "v0.8.0")
        self.assertEqual(len(calls), 3)
        self.assertEqual(sleep.call_count, 2)

        missing_calls: list[str] = []

        def missing(endpoint: str):
            missing_calls.append(endpoint)
            raise subprocess.CalledProcessError(
                1, ["gh"], stderr="gh: Not Found (HTTP 404)"
            )

        with mock.patch.object(release_guards, "gh_api_json", side_effect=missing):
            self.assertIsNone(
                release_guards.resolve_tag_commit_sha("O/R", "v0.8.0")
            )
        self.assertEqual(len(missing_calls), 1)

        responses: list = [
            subprocess.CalledProcessError(1, ["gh"], stderr="HTTP 502 Bad Gateway"),
            {"object": {"type": "commit", "sha": "retry_sha"}},
        ]

        def flaky(endpoint: str):
            item = responses.pop(0)
            if isinstance(item, Exception):
                raise item
            return item

        with (
            mock.patch.object(release_guards, "gh_api_json", side_effect=flaky),
            mock.patch.object(release_guards.time, "sleep"),
        ):
            self.assertEqual(
                release_guards.resolve_tag_commit_sha("O/R", "v0.8.0"),
                "retry_sha",
            )

    def test_find_draft_propagates_tag_lookup_failures(self):
        releases = [
            {"tag_name": "v0.8.1", "draft": True},
            {"tag_name": "v0.8.2", "draft": True},
        ]

        def lookup(tag: str):
            if tag == "v0.8.1":
                raise release_guards.TagLookupError("lookup exhausted")
            return "shared_sha"

        with self.assertRaises(release_guards.TagLookupError):
            release_guards.find_draft_release_for_sha(
                releases, "shared_sha", lookup
            )

    def test_recover_draft_failures_return_nonzero(self):
        with tempfile.NamedTemporaryFile(mode="w+", encoding="utf-8") as out:
            with mock.patch.object(
                release_guards,
                "fetch_releases_with_retry",
                side_effect=subprocess.CalledProcessError(1, ["gh"]),
            ):
                rc = release_guards.main(
                    [
                        "recover-draft",
                        "--repository",
                        "O/R",
                        "--sha",
                        "deadbeef",
                        "--output",
                        out.name,
                    ]
                )
            self.assertNotEqual(rc, 0)
            out.seek(0)
            self.assertIn("recovery_error=true", out.read())

        with tempfile.NamedTemporaryFile(mode="w+", encoding="utf-8") as out:
            with (
                mock.patch.object(
                    release_guards,
                    "fetch_releases_with_retry",
                    return_value=[{"tag_name": "v0.8.1", "draft": True}],
                ),
                mock.patch.object(
                    release_guards,
                    "find_draft_release_for_sha",
                    side_effect=release_guards.TagLookupError("lookup exhausted"),
                ),
            ):
                rc = release_guards.main(
                    [
                        "recover-draft",
                        "--repository",
                        "O/R",
                        "--sha",
                        "deadbeef",
                        "--output",
                        out.name,
                    ]
                )
            self.assertNotEqual(rc, 0)

        with tempfile.NamedTemporaryFile(mode="w+", encoding="utf-8") as out:
            with mock.patch.object(
                release_guards, "fetch_releases_with_retry", return_value=[]
            ):
                rc = release_guards.main(
                    [
                        "recover-draft",
                        "--repository",
                        "O/R",
                        "--sha",
                        "deadbeef",
                        "--output",
                        out.name,
                    ]
                )
            self.assertEqual(rc, 0)
            out.seek(0)
            self.assertIn("release_created=false", out.read())

    def test_fetch_paginated_json_flattens_slurped_pages(self):
        with mock.patch.object(
            subprocess,
            "check_output",
            return_value=json.dumps([[{"id": 1}], [{"id": 2}]]),
        ) as check:
            items = release_guards.fetch_paginated_json(
                "repos/O/R/deployments?environment=github-pages&per_page=100"
            )
        self.assertEqual(items, [{"id": 1}, {"id": 2}])
        cmd = check.call_args[0][0]
        self.assertIn("--paginate", cmd)
        self.assertIn("--slurp", cmd)

    def test_pages_guard_scans_paginated_deployments_beyond_ten(self):
        deployments = [
            {
                "ref": "v0.7.4",
                "sha": f"old{i}",
                "statuses_url": f"https://api.example/statuses/{i}",
            }
            for i in range(10)
        ]
        deployments.append(
            {
                "ref": "v0.8.0",
                "sha": "success_sha",
                "statuses_url": "https://api.example/statuses/10",
            }
        )

        def fake_status(endpoint: str):
            state = "success" if endpoint.endswith("/10") else "failure"
            return [{"state": state}]

        with (
            mock.patch.object(
                release_guards,
                "fetch_paginated_json",
                side_effect=lambda endpoint: deployments,
            ),
            mock.patch.object(
                release_guards, "gh_api_json", side_effect=fake_status
            ),
        ):
            last = release_guards.fetch_latest_successful_pages_tag("O/R")
        self.assertEqual(last, "v0.8.0")
        allow, reason = release_guards.should_deploy_pages(
            "0.7.5", "0.7.4", [], False, last_pages_tag=last
        )
        self.assertFalse(allow, reason)
        self.assertIn("0.8.0", reason)

    def test_pages_guard_recognizes_main_and_tag_deployments(self):
        deployments = [
            {
                "ref": "main",
                "sha": "release_sha",
                "statuses_url": "https://api.example/statuses/1",
            }
        ]
        releases = [
            {"tag_name": "v0.8.0", "draft": False, "prerelease": False}
        ]
        with (
            mock.patch.object(
                release_guards,
                "fetch_paginated_json",
                side_effect=lambda endpoint: deployments,
            ),
            mock.patch.object(
                release_guards,
                "gh_api_json",
                return_value=[{"state": "success"}],
            ),
            mock.patch.object(
                release_guards,
                "fetch_releases_with_retry",
                return_value=releases,
            ),
            mock.patch.object(
                release_guards,
                "resolve_tag_commit_sha",
                side_effect=lambda repo, tag: (
                    "release_sha" if tag == "v0.8.0" else None
                ),
            ),
        ):
            last = release_guards.fetch_latest_successful_pages_tag("O/R")
        self.assertEqual(last, "v0.8.0")
        allow, reason = release_guards.should_deploy_pages(
            "0.7.5", "0.7.4", [], False, last_pages_tag=last
        )
        self.assertFalse(allow, reason)

        tag_deployments = [
            {
                "ref": "v0.8.1",
                "sha": "tag_sha",
                "statuses_url": "https://api.example/statuses/2",
            }
        ]
        with (
            mock.patch.object(
                release_guards,
                "fetch_paginated_json",
                side_effect=lambda endpoint: tag_deployments,
            ),
            mock.patch.object(
                release_guards,
                "gh_api_json",
                return_value=[{"state": "success"}],
            ),
        ):
            self.assertEqual(
                release_guards.fetch_latest_successful_pages_tag("O/R"),
                "v0.8.1",
            )

    def test_release_workflow_sets_queue_max_on_publish_and_pages(self):
        wf_text = (REPO_ROOT / ".github" / "workflows" / "release.yml").read_text(
            encoding="utf-8"
        )
        blocks: list[list[str]] = []
        lines = wf_text.splitlines()
        for i, line in enumerate(lines):
            if line.strip() != "concurrency:":
                continue
            indent = len(line) - len(line.lstrip())
            body: list[str] = []
            for nxt in lines[i + 1 :]:
                if nxt.strip() and len(nxt) - len(nxt.lstrip()) <= indent:
                    break
                body.append(nxt)
            blocks.append(body)
        for group in ("github-release-publish", "github-pages-deploy"):
            matching = [
                block
                for block in blocks
                if any(line.strip() == f"group: {group}" for line in block)
            ]
            self.assertEqual(len(matching), 1, f"missing concurrency block for {group}")
            block = matching[0]
            stripped = [line.strip() for line in block]
            self.assertIn(
                "cancel-in-progress: false", stripped, f"{group}: {block}"
            )
            self.assertIn("queue: max", stripped, f"{group}: {block}")


if __name__ == "__main__":
    unittest.main()
