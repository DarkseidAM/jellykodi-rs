#!/usr/bin/env bash
# Live CoreELEC box tier — deployment-scoped rollback of plugin.video.jellykodi.
#
# This is the CI `if: failure()` step after deploy.sh + smoke.py, and the local
# safety net in scripts/e2e.sh. It restores EXACTLY the backup group recorded
# for the given deploy id:
#
#   /storage/backup/jellykodi-e2e-<deploy-id>.{tar,db,db-wal,map.db,...}
#
# A group is eligible only when it carries BOTH the `.complete` marker
# (deploy.sh publishes it after every backup step succeeded) and the
# `.deploying` marker (written when the box is actually mutated). A build
# failure or an unrelated run with a different id therefore never restores a
# historical backup over the running installation.
#
# Safe-by-construction notes:
#   * The restore archive is extracted and validated BEFORE Kodi is stopped; a
#     staging/space failure leaves the running installation untouched.
#   * Kodi's stop is verified (an already-inactive unit is fine; a unit that is
#     still active aborts before any addon or database file changes).
#   * The addon dir is swapped in from a staging dir, so a crash mid-extract
#     cannot leave a half-written addon dir in place.
#   * Stale -wal/-shm files from the crashed run are removed before the DB
#     pairs are copied back. The Kodi DB and the daemon's mapping DB (and its
#     delta checkpoint) are restored together, so the library and the sync
#     watermark cannot disagree.
#   * Everything is idempotent: a successful restore removes `.deploying`, so
#     re-running this script for the same id is a no-op.
#
# Inputs (env; never hardcode box addresses in this public repo):
#   BOX_SSH_HOST      Tailscale address of the CoreELEC box (REQUIRED)
#   BOX_SSH_USER      SSH user (default: root)
#   E2E_DEPLOY_ID     the deploy id whose backup group to restore (REQUIRED)
#   E2E_DEPLOY_TOKEN  per-invocation token; when set it must match the
#                     `.deploying` marker or the group is ignored (a reused id
#                     must never restore an older run's backup)

set -euo pipefail

log() { printf '[rollback] %s\n' "$*"; }
die() { printf '[rollback] ERROR: %s\n' "$*" >&2; exit 1; }

BOX_SSH_HOST=${BOX_SSH_HOST:-}
[ -n "$BOX_SSH_HOST" ] || die "BOX_SSH_HOST is not set (Tailscale address of the CoreELEC box)"
BOX_SSH_USER=${BOX_SSH_USER:-root}

DEPLOY_ID=${E2E_DEPLOY_ID:-}
[ -n "$DEPLOY_ID" ] || die "E2E_DEPLOY_ID is required — automatic recovery must restore a specific deployment, not the newest historical backup"
case "$DEPLOY_ID" in
  *[!A-Za-z0-9._-]*) die "E2E_DEPLOY_ID may only contain [A-Za-z0-9._-]: '$DEPLOY_ID'" ;;
esac
DEPLOY_TOKEN=${E2E_DEPLOY_TOKEN:-}
case "$DEPLOY_TOKEN" in
  *[!A-Za-z0-9._-]*) die "E2E_DEPLOY_TOKEN may only contain [A-Za-z0-9._-]" ;;
esac

ADDON_DIR=/storage/.kodi/addons/plugin.video.jellykodi
ADDON_DATA_DIR=/storage/.kodi/userdata/addon_data/plugin.video.jellykodi
MAP_DB=$ADDON_DATA_DIR/jellykodi_map.db
DB_DIR=/storage/.kodi/userdata/Database
BACKUP_DIR=/storage/backup
BACKUP_BASE=jellykodi-e2e-$DEPLOY_ID

SSH_OPTS=(-o BatchMode=yes -o ConnectTimeout=5 -o ServerAliveInterval=5 -o ServerAliveCountMax=3)
ssh_box() { ssh "${SSH_OPTS[@]}" "$BOX_SSH_USER@$BOX_SSH_HOST" "$@"; }

log "preflight: ssh key auth to $BOX_SSH_USER@$BOX_SSH_HOST"
ssh_box 'echo ok' >/dev/null || die "ssh preflight failed — check BOX_SSH_HOST and key auth"

# ---- is this deployment's backup eligible? -----------------------------
# A transient SSH failure must NOT read as "nothing to restore": only an rc=0
# with an explicit state is accepted.
state=$(ssh_box "if [ -f '$BACKUP_DIR/$BACKUP_BASE.complete' ] && [ -f '$BACKUP_DIR/$BACKUP_BASE.deploying' ]; then
    echo ready
  elif [ -f '$BACKUP_DIR/$BACKUP_BASE.deploying' ]; then
    echo incomplete
  else
    echo missing
  fi") || die "could not inspect the backup group for $DEPLOY_ID — the box may be half-deployed"

if [ "$state" = "missing" ]; then
  log "no backup group for deployment $DEPLOY_ID — nothing to restore"
  exit 0
fi

# The `.deploying` marker carries the token of the invocation that created the
# group. A reused id (or an inherited E2E_DEPLOY_ID) must never restore an
# older run's backup.
marker_token=$(ssh_box "cat '$BACKUP_DIR/$BACKUP_BASE.deploying'") \
  || die "could not read the deploy marker for $DEPLOY_ID — the box may be half-deployed"
if [ -n "$DEPLOY_TOKEN" ] && [ "$marker_token" != "$DEPLOY_TOKEN" ]; then
  log "backup group $BACKUP_BASE belongs to a different invocation — nothing to restore"
  exit 0
fi

case "$state" in
  ready) ;;
  incomplete)
    # The mutation phase started but no complete group was published (the
    # backup failed or SSH died mid-copy): there is nothing to restore, but
    # Kodi may have been stopped — bring it back and leave the install alone.
    log "backup for $DEPLOY_ID is incomplete — ensuring Kodi is running (no restore)"
    ssh_box 'systemctl start kodi' || die "could not restart Kodi for the incomplete deployment $DEPLOY_ID"
    exit 0
    ;;
  *)
    die "unexpected backup state for $DEPLOY_ID: '$state'"
    ;;
esac
log "restoring backup group: $BACKUP_BASE"

# ---- restore ------------------------------------------------------------
if ! ssh_box "E2E_DEPLOY_ID='$DEPLOY_ID' bash -s" <<REMOTE
set -euo pipefail
BASE="jellykodi-e2e-\$E2E_DEPLOY_ID"
ADDON_DIR=$ADDON_DIR
MAP_DB=$MAP_DB
DB_DIR=$DB_DIR
BACKUP_DIR=$BACKUP_DIR
TAR="\$BACKUP_DIR/\$BASE.tar"

# Prepare and validate the restore set BEFORE touching the running install.
RESTORE_TMP=\$(mktemp -d "\$BACKUP_DIR/jellykodi-restore-XXXXXX")
MUTATION_STARTED=0
finish() {
  rc=\$?
  rm -rf "\$RESTORE_TMP"
  if [ "\$rc" -ne 0 ] && [ "\$MUTATION_STARTED" = "1" ]; then
    echo "restore failed after Kodi stopped — restarting it" >&2
    systemctl start kodi || true
  fi
  exit "\$rc"
}
trap finish EXIT

[ -f "\$TAR" ] || { echo "backup archive missing: \$TAR" >&2; exit 1; }
[ -f "\$BACKUP_DIR/\$BASE.db" ] || { echo "backup database missing: \$BACKUP_DIR/\$BASE.db" >&2; exit 1; }
tar -xf "\$TAR" -C "\$RESTORE_TMP"
[ -d "\$RESTORE_TMP/plugin.video.jellykodi" ] || {
  echo "backup \$TAR does not contain plugin.video.jellykodi/" >&2
  exit 1
}
echo "restore set staged and validated"

# stop both writers; "already inactive" is fine, "still active" aborts
MUTATION_STARTED=1
if systemctl is-active --quiet kodi; then
  systemctl stop kodi
fi
if systemctl is-active --quiet kodi; then
  echo "kodi still active after systemctl stop — refusing to restore" >&2
  exit 1
fi
killall -9 jellykodi-rs 2>/dev/null || true
sleep 1
if pgrep -f '[j]ellykodi-rs' >/dev/null 2>&1; then
  echo "jellykodi-rs survived killall -9" >&2
  exit 1
fi

# swap the addon in (never leave a half-extracted addon dir)
rm -rf "\$ADDON_DIR"
mv "\$RESTORE_TMP/plugin.video.jellykodi" "\$ADDON_DIR"
echo "addon dir restored from \$TAR"

# restore the Kodi DB pair (drop stale -wal/-shm from the crashed run first)
rm -f "\$DB_DIR/MyVideos150.db-wal" "\$DB_DIR/MyVideos150.db-shm"
cp "\$BACKUP_DIR/\$BASE.db" "\$DB_DIR/MyVideos150.db"
if [ -f "\$BACKUP_DIR/\$BASE.db-wal" ]; then
  cp "\$BACKUP_DIR/\$BASE.db-wal" "\$DB_DIR/MyVideos150.db-wal"
  echo "MyVideos150.db + -wal restored"
else
  echo "MyVideos150.db restored (no -wal in backup)"
fi

# restore the daemon's mapping DB + delta checkpoint with it
rm -f "\$MAP_DB" "\$MAP_DB-wal" "\$MAP_DB-shm"
if [ -f "\$BACKUP_DIR/\$BASE.map.db" ]; then
  cp "\$BACKUP_DIR/\$BASE.map.db" "\$MAP_DB"
  if [ -f "\$BACKUP_DIR/\$BASE.map.db-wal" ]; then
    cp "\$BACKUP_DIR/\$BASE.map.db-wal" "\$MAP_DB-wal"
  fi
  echo "jellykodi_map.db restored"
else
  echo "no jellykodi_map.db in the backup — removed the trial run's mapping/checkpoint"
fi

# bring Kodi back (bounded wait)
systemctl start kodi
i=0
while [ \$i -lt 30 ]; do
  if systemctl is-active --quiet kodi; then
    rm -f "\$BACKUP_DIR/\$BASE.deploying"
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
  die "restore of $BACKUP_BASE FAILED — the box may need manual attention (backup kept at $BACKUP_DIR/$BACKUP_BASE.*)"
fi

log "rollback complete: $BACKUP_BASE restored, kodi restarted"
