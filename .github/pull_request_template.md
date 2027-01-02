## Summary
<!-- Briefly describe what changed and why. -->

## Checklist
- [ ] **PR title** follows [Conventional Commits](https://www.conventionalcommits.org/) (`feat:`, `fix:`, `perf:`, `refactor:`, `docs:`, `ci:`, `chore:`, etc.) — `release-please` uses the squash-merged title for release notes.
- [ ] **Local checks pass** (`cargo test --all-features`, `cargo clippy --all-targets --all-features -- -D warnings`, Python tests, `e2e/tests`, `e2e/parity`).
- [ ] **No real data committed** (no real Jellyfin URLs, tokens, user/item IDs, titles, or media paths).
- [ ] **LIBRARY_FORMAT_VERSION bumped** if this PR changes what gets written to MyVideos*.db or jellykodi_map.db.
