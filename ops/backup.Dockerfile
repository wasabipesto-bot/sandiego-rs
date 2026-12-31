# The nightly backup: pg_dump, and rsync over ssh to the storage box.
FROM postgres:18-alpine
RUN apk add --no-cache bash rsync openssh-client coreutils findutils tzdata
COPY ops/backup.sh /backup.sh
COPY ops/backup-entrypoint.sh /entrypoint.sh
RUN chmod +x /backup.sh /entrypoint.sh
ENTRYPOINT ["/entrypoint.sh"]
