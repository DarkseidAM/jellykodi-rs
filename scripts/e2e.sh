#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
tier="${1:-tier0}"
case "$tier" in
  tier0)  cargo build && python3 -m pytest e2e/tests -q ;;
  parity) python3 -m pytest e2e/parity -q ;;
  kodi)   bash e2e/kodi_container/run.sh ;;
  box)
    # One deploy id binds the backup, the smoke baseline and any recovery:
    # a failure in either step restores exactly this run's backup. The token
    # is regenerated per invocation even when an id is reused, so rollback can
    # never restore a group created by an earlier run.
    E2E_DEPLOY_ID=${E2E_DEPLOY_ID:-$(date -u +%Y%m%d%H%M%S)-$$}
    E2E_DEPLOY_TOKEN="$(date -u +%Y%m%d%H%M%S)-$$-${RANDOM}"
    # Keep the box lock from deploy through smoke (smoke releases it on success;
    # rollback takes over the same-owner lock on failure).
    E2E_HOLD_LOCK_FOR_SMOKE=1
    export E2E_DEPLOY_ID E2E_DEPLOY_TOKEN E2E_HOLD_LOCK_FOR_SMOKE
    rc=0
    bash e2e/box/deploy.sh || rc=$?
    if [ "$rc" -eq 0 ]; then
      python3 e2e/box/smoke.py || rc=$?
    fi
    if [ "$rc" -ne 0 ]; then
      bash e2e/box/rollback.sh || echo "[e2e] rollback failed — the box needs manual attention" >&2
      exit "$rc"
    fi
    ;;
  all)    cargo build && python3 -m pytest e2e/tests e2e/parity -q ;;
  *) echo "usage: $0 {tier0|parity|kodi|box|all}" >&2; exit 2 ;;
esac
