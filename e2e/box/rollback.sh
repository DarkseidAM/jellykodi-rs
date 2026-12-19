#!/usr/bin/env bash
# Live CoreELEC box tier — rollback of plugin.video.jellykodi.
#
# This is the CI `if: failure()` step after deploy.sh + smoke.py, so it must be
# safe to run even if deploy.sh died mid-way: it restores the NEWEST
# /storage/backup/jellykodi-e2e-* backup group (addon tar + MyVideos150.db
# copies), restarts Kodi, and exits non-zero if the restore itself fails.
#
# Safe-by-construction notes:
#   * deploy.sh always writes the backup BEFORE touching the addon dir or
#     Kodi, so "no backup found" means the box was never modified -> exit 0.
#   * The addon dir is extracted to a staging dir and swapped in with mv, so a
#     crash mid-extract cannot leave a half-written addon dir in place.
#   * Stale MyVideos150.db-wal/-shm files from the crashed run are removed
#     before the DB pair is copied back (a stale WAL would corrupt the
#     restored DB).
#   * Everything is idempotent: stop/kill/restore/start can be re-run safely.
#
# Inputs (env; never hardcode box addresses in this public repo):
#   BOX_SSH_HOST   Tailscale address of the CoreELEC box (REQUIRED)
#   BOX_SSH_USER   SSH user (default: root)

set -euo pipefail

log() { printf '[rollback] %s\n' "$*"; }
die() { printf '[rollback] ERROR: %s\n' "$*" >&2; exit 1; }

BOX_SSH_HOST=${BOX_SSH_HOST:-}
[ -n "$BOX_SSH_HOST" ] || die "BOX_SSH_HOST is not set (Tailscale address of the CoreELEC box)"
BOX_SSH_USER=${BOX_SSH_USER:-root}

ADDON_DIR=/storage/.kodi/addons/plugin.video.jellykodi
DB_DIR=/storage/.kodi/userdata/Database
BACKUP_DIR=/storage/backup

SSH_OPTS=(-o BatchMode=yes -o ConnectTimeout=5 -o ServerAliveInterval=5 -o ServerAliveCountMax=3)
ssh_box() { ssh "${SSH_OPTS[@]}" "$BOX_SSH_USER@$BOX_SSH_HOST" "$@"; }

log "preflight: ssh key auth to $BOX_SSH_USER@$BOX_SSH_HOST"
ssh_box 'echo ok' >/dev/null || die "ssh preflight failed — check BOX_SSH_HOST and key auth"

# ---- newest backup group (jellykodi-e2e-<ts> sorts chronologically) ----
# A transient SSH failure must NOT read as "no backup": only an rc=0 with
# empty output means the box was never modified.
rc=0
LATEST_TAR=$(ssh_box "ls -1 $BACKUP_DIR/jellykodi-e2e-*.tar 2>/dev/null | sort | tail -n1") || rc=$?
if [ "$rc" -ne 0 ]; then
  die "could not enumerate backups (ssh exit code $rc) — the box may be half-deployed"
fi
LATEST_TAR=${LATEST_TAR:-}
if [ -z "$LATEST_TAR" ]; then
  # deploy.sh backs up before it changes anything: no backup == nothing was
  # modified on the box, so there is nothing to restore and nothing failed.
  log "no $BACKUP_DIR/jellykodi-e2e-*.tar found — nothing to restore (deploy never got past its backup step)"
  exit 0
fi
BACKUP_BASE=$(basename "$LATEST_TAR" .tar)
log "restoring backup group: $BACKUP_BASE"

# ---- restore ------------------------------------------------------------
if ! ssh_box "E2E_TAR='$LATEST_TAR' E2E_BASE='$BACKUP_BASE' bash -s" <<REMOTE
set -euo pipefail
TAR="\$E2E_TAR"
BASE="\$E2E_BASE"
ADDON_DIR=$ADDON_DIR
DB_DIR=$DB_DIR
BACKUP_DIR=$BACKUP_DIR

# stop everything that could hold the files we replace (idempotent)
systemctl stop kodi || true
killall -9 jellykodi-rs 2>/dev/null || true
sleep 1
if pgrep -f '[j]ellykodi-rs' >/dev/null 2>&1; then
  echo "jellykodi-rs survived killall -9" >&2
  exit 1
fi

# extract to staging, then swap in (never leave a half-extracted addon dir)
RESTORE_TMP=\$(mktemp -d "$BACKUP_DIR/jellykodi-restore-XXXXXX")
trap 'rm -rf "\$RESTORE_TMP"' EXIT
tar -xf "\$TAR" -C "\$RESTORE_TMP"
[ -d "\$RESTORE_TMP/plugin.video.jellykodi" ] || {
  echo "backup \$TAR does not contain plugin.video.jellykodi/" >&2
  exit 1
}
rm -rf "\$ADDON_DIR"
mv "\$RESTORE_TMP/plugin.video.jellykodi" "\$ADDON_DIR"
echo "addon dir restored from \$TAR"

# restore the Kodi DB pair (drop stale -wal/-shm from the crashed run first)
if [ -f "\$BACKUP_DIR/\$BASE.db" ]; then
  rm -f "\$DB_DIR/MyVideos150.db-wal" "\$DB_DIR/MyVideos150.db-shm"
  cp "\$BACKUP_DIR/\$BASE.db" "\$DB_DIR/MyVideos150.db"
  if [ -f "\$BACKUP_DIR/\$BASE.db-wal" ]; then
    cp "\$BACKUP_DIR/\$BASE.db-wal" "\$DB_DIR/MyVideos150.db-wal"
    echo "MyVideos150.db + -wal restored"
  else
    echo "MyVideos150.db restored (no -wal in backup)"
  fi
else
  echo "WARNING: \$BACKUP_DIR/\$BASE.db missing — live DB left in place" >&2
fi

# bring Kodi back (bounded wait)
systemctl start kodi
i=0
while [ \$i -lt 30 ]; do
  if systemctl is-active --quiet kodi; then
    echo "kodi is active"
    exit 0
  fi
  i=\$((i + 1))
  sleep 1
done
echo "kodi did not become active within 30s after restore" >&2
exit 1
REMOTE
then
  die "restore of $BACKUP_BASE FAILED — the box may need manual attention (backup kept at $LATEST_TAR)"
fi

log "rollback complete: $BACKUP_BASE restored, kodi restarted"
