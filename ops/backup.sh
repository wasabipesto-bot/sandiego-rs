#!/usr/bin/env bash
# Dump the database and the config file, keep 14 daily, 8 weekly and 12 monthly copies, mirror them off the host.
# Sign-in tokens (connector_secret) are left out: they rotate, so a restored copy would be useless anyway.
set -euo pipefail
OUT=/backups
mkdir -p "$OUT"/{daily,weekly,monthly}
stamp=$(date -u +%F)
name="sandiego-$stamp.dump"
pg_dump --format=custom --exclude-table-data=public.connector_secret --file="$OUT/$name.tmp"
# A dump that cannot be listed cannot be restored.
pg_restore --list "$OUT/$name.tmp" > /dev/null
mv "$OUT/$name.tmp" "$OUT/daily/$name"
cp -f /config/config.toml "$OUT/config.toml"
[ "$(date -u +%u)" = 7 ] && cp -f "$OUT/daily/$name" "$OUT/weekly/"
[ "$(date -u +%d)" = 01 ] && cp -f "$OUT/daily/$name" "$OUT/monthly/"
prune() { find "$OUT/$1" -maxdepth 1 -name 'sandiego-*.dump' | sort -r | tail -n +"$(($2 + 1))" | xargs -r rm -f; }
prune daily 14
prune weekly 8
prune monthly 12
echo "$(date -u +%FT%TZ) dumped $(du -h "$OUT/daily/$name" | cut -f1)"
if [ -z "${BACKUP_REMOTE:-}" ]; then echo "no BACKUP_REMOTE, so no copy off this host"; exit 0; fi
rsync -a --delete --mkpath "$OUT/" "$BACKUP_REMOTE/"
echo "$(date -u +%FT%TZ) copied to $BACKUP_REMOTE"
