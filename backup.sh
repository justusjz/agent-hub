#!/usr/bin/env bash
# Encrypted backup of everything with restic. Run it daily from the host's cron, as root.
# Expects backup.env with RESTIC_REPOSITORY, RESTIC_PASSWORD and the storage's credentials.
# Keep a copy of backup.env elsewhere: without the password the backup is worthless.
set -euo pipefail
cd "$(dirname "$0")"
data=$(sed -n 's/^DATA_DIR=//p' .env)

# A consistent copy of the database while the hub is running.
docker run --rm -v "$data:$data" agent-hub-agent python -c "
import os, sqlite3
if os.path.exists('$data/hub-backup.db'): os.remove('$data/hub-backup.db')
sqlite3.connect('$data/hub.db').execute(\"VACUUM INTO '$data/hub-backup.db'\")"

restic() {
  docker run --rm --env-file backup.env --hostname agent-hub -v agent-hub-restic-cache:/root/.cache \
    -v "$data:$data:ro" -v "$PWD/.env:/hub.env:ro" ${RESTIC_DOCKER_ARGS:-} restic/restic "$@"
}
restic cat config >/dev/null 2>&1 || restic init
restic backup "$data" /hub.env --exclude "$data/hub.db" --exclude "$data/hub.db-*"
restic forget --prune --keep-daily 7 --keep-weekly 5 --keep-monthly 12
