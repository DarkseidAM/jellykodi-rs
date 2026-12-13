#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
tier="${1:-tier0}"
case "$tier" in
  tier0)  cargo build && python3 -m pytest e2e/tests -q ;;
  parity) python3 -m pytest e2e/parity -q ;;
  kodi)   bash e2e/kodi_container/run.sh ;;
  box)    bash e2e/box/deploy.sh && python3 e2e/box/smoke.py ;;
  all)    cargo build && python3 -m pytest e2e/tests e2e/parity -q ;;
  *) echo "usage: $0 {tier0|parity|kodi|box|all}" >&2; exit 2 ;;
esac
