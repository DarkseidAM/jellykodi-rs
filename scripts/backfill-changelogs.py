#!/usr/bin/env python3
"""Backfill release-please-compatible CHANGELOG.md and historical GitHub Releases."""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
import tempfile
from dataclasses import dataclass, field
from pathlib import Path

REPO_SLUG = "DarkseidAM/jellykodi-rs"
SKIPPED_TAGS = {"v0.7.2"}

SECTION_ORDER = [
    ("breaking", "⚠ BREAKING CHANGES"),
    ("summary", "Summary"),
    ("feat", "Features"),
    ("fix", "Bug Fixes"),
    ("perf", "Performance Improvements"),
    ("refactor", "Code Refactoring"),
    ("docs", "Documentation"),
    ("ci", "CI/CD"),
    ("revert", "Reverts"),
]

HIDDEN_TYPES = {"chore", "test", "build"}

CONVENTIONAL_RE = re.compile(
    r"^(?P<type>[a-zA-Z]+)(?:\((?P<scope>[^)]+)\))?(?P<breaking>!)?:\s*(?P<desc>.+)$"
)
RELEASE_SUBJ_RE = re.compile(
    r"^release:\s*(?P<ver>v?\d+\.\d+\.\d+)?(?:\s*-\s*|\s+)?(?P<desc>.*)$",
    re.IGNORECASE,
)
PR_REF_RE = re.compile(r"(?<![\w\[])#(\d+)\b")
SEMVER_TAG_RE = re.compile(r"^v(\d+)\.(\d+)\.(\d+)$")


@dataclass
class CommitRecord:
    sha: str
    subject: str
    body: str


@dataclass
class ReleaseSection:
    tag: str
    version: str
    date: str
    prev_tag: str | None
    summary_lines: list[str] = field(default_factory=list)
    groups: dict[str, list[str]] = field(default_factory=dict)


def parse_semver(tag: str) -> tuple[int, int, int] | None:
    m = SEMVER_TAG_RE.match(tag)
    if not m:
        return None
    return int(m.group(1)), int(m.group(2)), int(m.group(3))


def linkify_pr_refs(text: str, repo_slug: str = REPO_SLUG) -> str:
    return PR_REF_RE.sub(
        rf"[#\1](https://github.com/{repo_slug}/pull/\1)",
        text,
    )


def format_commit_line(
    desc: str,
    sha: str,
    scope: str | None = None,
    repo_slug: str = REPO_SLUG,
) -> str:
    linked_desc = linkify_pr_refs(desc.strip(), repo_slug)
    short_sha = sha[:7]
    commit_link = f"[{short_sha}](https://github.com/{repo_slug}/commit/{sha})"
    if scope:
        return f"* **{scope}:** {linked_desc} ({commit_link})"
    return f"* {linked_desc} ({commit_link})"


def extract_release_summary(commit: CommitRecord, target_tag: str, repo_slug: str = REPO_SLUG) -> list[str]:
    """Extract summary and optional bullet lines from a release: vX.Y.Z commit."""
    m = RELEASE_SUBJ_RE.match(commit.subject.strip())
    if not m:
        return []
    commit_ver = m.group("ver")
    if commit_ver:
        norm = commit_ver if commit_ver.startswith("v") else f"v{commit_ver}"
        if norm != target_tag:
            return []

    lines: list[str] = []
    headline = (m.group("desc") or "").strip(" -")
    short_sha = commit.sha[:7]
    commit_link = f"[{short_sha}](https://github.com/{repo_slug}/commit/{commit.sha})"
    if headline:
        lines.append(f"* {linkify_pr_refs(headline, repo_slug)} ({commit_link})")

    # Gather wrapped bullet points from the release commit body if present.
    cur_bullet: str | None = None
    for raw in commit.body.splitlines():
        stripped = raw.strip()
        if not stripped:
            if cur_bullet is not None:
                lines.append(f"* {linkify_pr_refs(cur_bullet, repo_slug)}")
                cur_bullet = None
            continue
        if stripped.startswith("- ") or stripped.startswith("* "):
            if cur_bullet is not None:
                lines.append(f"* {linkify_pr_refs(cur_bullet, repo_slug)}")
            cur_bullet = stripped[2:].strip()
        elif cur_bullet is not None:
            cur_bullet = f"{cur_bullet} {stripped}"
    if cur_bullet is not None:
        lines.append(f"* {linkify_pr_refs(cur_bullet, repo_slug)}")

    return lines


def build_release_section(
    tag: str,
    date: str,
    prev_tag: str | None,
    commits: list[CommitRecord],
    repo_slug: str = REPO_SLUG,
) -> ReleaseSection:
    version = tag.lstrip("v")
    sec = ReleaseSection(tag=tag, version=version, date=date, prev_tag=prev_tag)

    for c in commits:
        subj = c.subject.strip()
        if RELEASE_SUBJ_RE.match(subj):
            summary = extract_release_summary(c, tag, repo_slug)
            if summary:
                sec.summary_lines.extend(summary)
            continue

        m = CONVENTIONAL_RE.match(subj)
        if not m:
            continue

        ctype = m.group("type").lower()
        scope = m.group("scope")
        breaking = bool(m.group("breaking"))
        desc = m.group("desc")

        if breaking or "BREAKING CHANGE:" in c.body or "BREAKING-CHANGE:" in c.body:
            sec.groups.setdefault("breaking", []).append(
                format_commit_line(desc, c.sha, scope, repo_slug)
            )

        if ctype in HIDDEN_TYPES:
            continue

        if any(k == ctype for k, _ in SECTION_ORDER):
            sec.groups.setdefault(ctype, []).append(
                format_commit_line(desc, c.sha, scope, repo_slug)
            )

    return sec


def render_section_markdown(sec: ReleaseSection, repo_slug: str = REPO_SLUG) -> str:
    if sec.prev_tag:
        header = (
            f"## [{sec.version}]"
            f"(https://github.com/{repo_slug}/compare/{sec.prev_tag}...{sec.tag})"
            f" ({sec.date})"
        )
    else:
        header = f"## {sec.version} ({sec.date})"

    parts = [header]

    for key, title in SECTION_ORDER:
        items = sec.summary_lines if key == "summary" else sec.groups.get(key, [])
        if not items:
            continue
        parts.append("")
        parts.append(f"### {title}")
        parts.append("")
        parts.extend(items)

    return "\n".join(parts)


def render_changelog(sections: list[ReleaseSection], repo_slug: str = REPO_SLUG) -> str:
    """Render full CHANGELOG.md ordered newest-first, matching release-please headers."""
    lines = ["# Changelog", ""]
    for sec in reversed(sections):
        lines.append(render_section_markdown(sec, repo_slug))
        lines.append("")
    return "\n".join(lines).rstrip() + "\n"


def kodi_install_footer(version: str) -> str:
    return (
        f"JellyKodi Hybrid **{version}** (native aarch64).\n\n"
        "**Auto-updates:** install `repository.jellykodi-1.0.0.zip` once\n"
        "(Add-ons → Install from zip), then install/update `plugin.video.jellykodi`\n"
        "from **JellyKodi Repository**. Feed:\n"
        "https://darkseidam.github.io/jellykodi-rs/\n\n"
        f"Or install `plugin.video.jellykodi-{version}.zip` directly from this release."
    )


def render_github_release_body(sec: ReleaseSection, repo_slug: str = REPO_SLUG) -> str:
    return f"{render_section_markdown(sec, repo_slug)}\n\n---\n\n{kodi_install_footer(sec.version)}\n"


def _git(args: list[str], cwd: Path) -> str:
    return subprocess.check_output(["git", *args], cwd=cwd, text=True)


def ensure_full_history(repo_root: Path) -> None:
    shallow = _git(["rev-parse", "--is-shallow-repository"], repo_root).strip()
    if shallow == "true":
        raise RuntimeError(
            "repository is shallow; run `git fetch --unshallow --tags` before backfilling"
        )


def collect_releases_from_git(
    repo_root: Path,
    skipped_tags: set[str] | None = None,
    repo_slug: str = REPO_SLUG,
) -> list[ReleaseSection]:
    skipped = skipped_tags if skipped_tags is not None else SKIPPED_TAGS
    raw_tags = _git(["tag", "-l", "v*"], repo_root).splitlines()
    parsed: list[tuple[tuple[int, int, int], str]] = []
    for t in raw_tags:
        if t in skipped:
            continue
        sv = parse_semver(t)
        if sv is not None:
            parsed.append((sv, t))
    parsed.sort(key=lambda item: item[0])

    sections: list[ReleaseSection] = []
    prev_tag: str | None = None
    record_sep = "\x1e"
    field_sep = "\x1f"

    for _, tag in parsed:
        date = _git(["log", "-1", "--format=%cs", tag], repo_root).strip()
        rng = f"{prev_tag}..{tag}" if prev_tag else tag
        raw_log = _git(
            [
                "log",
                "--no-merges",
                f"--format=%H{field_sep}%s{field_sep}%b{record_sep}",
                rng,
            ],
            repo_root,
        )
        commits: list[CommitRecord] = []
        for entry in raw_log.split(record_sep):
            entry = entry.strip("\n")
            if not entry:
                continue
            parts = entry.split(field_sep, 2)
            if len(parts) < 3:
                continue
            commits.append(CommitRecord(sha=parts[0].strip(), subject=parts[1], body=parts[2]))

        sections.append(build_release_section(tag, date, prev_tag, commits, repo_slug))
        prev_tag = tag

    return sections


def apply_github_releases(
    sections: list[ReleaseSection],
    confirm: bool,
    repo_slug: str = REPO_SLUG,
) -> int:
    raw = subprocess.check_output(
        ["gh", "release", "list", "-R", repo_slug, "--limit", "200", "--json", "tagName"],
        text=True,
    )
    existing_tags = {item["tagName"] for item in json.loads(raw)}

    updated = 0
    for sec in sections:
        exists = sec.tag in existing_tags
        body = render_github_release_body(sec, repo_slug)
        status = "UPDATE" if exists else "SKIP (no GitHub Release)"
        print(f"{sec.tag:10s}  {sec.date}  {status:26s}  ({len(body.splitlines())} lines)")
        if not exists or not confirm:
            continue
        with tempfile.NamedTemporaryFile("w", suffix=".md", encoding="utf-8") as tmp:
            tmp.write(body)
            tmp.flush()
            subprocess.check_call(
                ["gh", "release", "edit", sec.tag, "-R", repo_slug, "--notes-file", tmp.name]
            )
        updated += 1

    if not confirm:
        print("\nDry-run complete. Re-run with --apply-github --confirm to edit GitHub Releases.")
    else:
        print(f"\nUpdated {updated} GitHub Releases.")
    return 0


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--repo", type=Path, default=Path("."))
    ap.add_argument("--repo-slug", default=REPO_SLUG)
    ap.add_argument("--write-changelog", type=Path, help="Write full CHANGELOG.md")
    ap.add_argument("--dump-dir", type=Path, help="Dump per-tag release bodies to a directory")
    ap.add_argument(
        "--apply-github",
        action="store_true",
        help="Compare/update existing GitHub Releases (dry-run unless --confirm is passed)",
    )
    ap.add_argument(
        "--confirm",
        action="store_true",
        help="Actually execute `gh release edit` when used with --apply-github",
    )
    args = ap.parse_args(argv)

    try:
        ensure_full_history(args.repo)
    except RuntimeError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1

    sections = collect_releases_from_git(args.repo, repo_slug=args.repo_slug)

    if args.write_changelog:
        content = render_changelog(sections, args.repo_slug)
        args.write_changelog.write_text(content, encoding="utf-8")
        print(f"Wrote {args.write_changelog} ({len(sections)} releases)")

    if args.dump_dir:
        args.dump_dir.mkdir(parents=True, exist_ok=True)
        for sec in sections:
            out_file = args.dump_dir / f"{sec.tag}.md"
            out_file.write_text(render_github_release_body(sec, args.repo_slug), encoding="utf-8")
        print(f"Dumped {len(sections)} release bodies under {args.dump_dir}")

    if args.apply_github:
        return apply_github_releases(sections, confirm=args.confirm, repo_slug=args.repo_slug)

    if not (args.write_changelog or args.dump_dir or args.apply_github):
        print(render_changelog(sections, args.repo_slug))

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
