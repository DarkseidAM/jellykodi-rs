#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
tier="${1:-tier0}"
case "$tier" in
  tier0)  cargo build && python3 -m pytest e2e/tests -q ;;
  parity) python3 -m pytest e2e/parity -q ;;
  kodi)   bash e2e/kodi_container/run.sh ;;
  box)
    # Isolated temp-process smoke on the CoreELEC box: no live Kodi/profile/TV
    # mutation or control, no deployment or rollback. Requires an ELF aarch64
    # release binary.
    BIN="${BINARY:-}"
    if [ -z "$BIN" ]; then
      if [ -f target/aarch64-unknown-linux-gnu/release/jellykodi-rs ]; then
        BIN=target/aarch64-unknown-linux-gnu/release/jellykodi-rs
      else
        BIN=target/release/jellykodi-rs
      fi
    fi
    python3 e2e/box/isolated.py --binary "$BIN"
    ;;
  all)    cargo build && python3 -m pytest e2e/tests e2e/parity -q ;;
  *) echo "usage: $0 {tier0|parity|kodi|box|all}" >&2; exit 2 ;;
esac
