#!/usr/bin/env bash
# Run the backup once a day at BACKUP_UTC_HOUR:BACKUP_UTC_MINUTE. A loop rather than cron, so logs go to docker.
set -euo pipefail
# The key is mounted read-only and owned by the host user; ssh insists on root owning its files.
if [ -d /ssh ]; then
  mkdir -p /root/.ssh && chmod 700 /root/.ssh
  find /ssh -maxdepth 1 -type f ! -name '*.md' ! -name '.gitignore' -exec cp {} /root/.ssh/ \;
  chmod 600 /root/.ssh/* 2>/dev/null || true
fi
# With arguments (docker compose run backup /backup.sh), run that and exit.
if [ "$#" -gt 0 ]; then exec "$@"; fi
while true; do
  now=$(date -u +%s)
  next=$(date -u -d "$(date -u +%F) ${BACKUP_UTC_HOUR:-4}:${BACKUP_UTC_MINUTE:-40}:00" +%s)
  [ "$next" -le "$now" ] && next=$((next + 86400))
  sleep $((next - now))
  /backup.sh || echo "backup FAILED"
done
