set shell := ["bash", "-euo", "pipefail", "-c"]
set dotenv-load := true

REPO_DIR := env("SANDIEGO_REPO_DIR", "~/sandiego-rs")

default:
    @just --list

# Check the Oura parsing against Oura's sandbox (needs the network).
oura-sandbox:
    cargo test -p sandiego-sources sandbox -- --ignored --nocapture

# Everything CI runs except the database test.
check:
    cargo fmt --all --check
    cargo clippy --workspace --all-targets --locked -- -D warnings
    cargo test --workspace --locked

# The full test suite, with a throwaway Postgres.
test-db:
    #!/usr/bin/env bash
    set -euo pipefail
    name="sandiego-test-$$"
    trap 'docker rm -f "$name" >/dev/null 2>&1 || true' EXIT
    docker run -d --name "$name" -p 127.0.0.1::5432 -e POSTGRES_USER=sandiego -e POSTGRES_PASSWORD=test postgres:18.7 >/dev/null
    port=$(docker port "$name" 5432/tcp | head -1 | sed 's/.*://')
    # First-time setup runs a socket-only server, so wait for TCP.
    for _ in $(seq 60); do docker exec "$name" pg_isready -q -h 127.0.0.1 -U sandiego && break; sleep 1; done
    TEST_DATABASE_URL="postgres://sandiego:test@127.0.0.1:$port/sandiego" cargo test --workspace --locked

# Back up, pull the latest images, restart what changed, check it answers. Migrations run as the app starts.
deploy:
    git pull --ff-only
    docker compose pull app backup
    if [ -n "$(docker compose ps -q db)" ]; then docker compose run --rm backup /backup.sh; fi
    docker compose up -d --remove-orphans --wait
    just health

health:
    curl -fsS http://127.0.0.1:5922/healthz
    curl -fsS http://127.0.0.1:5922/metrics | grep -v '^#'

logs *service:
    docker compose logs -f --tail=100 {{service}}

psql *args:
    docker compose exec db psql -U sandiego {{args}}

# Run the program itself: just run token create agent-hub --scope read
run *args:
    docker compose exec app sandiego {{args}}

backup:
    docker compose run --rm backup /backup.sh

# Restore the newest backup into a throwaway database and count what came back.
restore-drill:
    #!/usr/bin/env bash
    set -euo pipefail
    dump=$(ls backups/daily/*.dump | tail -1)
    name="sandiego-drill-$$"
    trap 'docker rm -f "$name" >/dev/null 2>&1 || true' EXIT
    docker run -d --name "$name" -e POSTGRES_USER=sandiego -e POSTGRES_PASSWORD=drill postgres:18.7 >/dev/null
    for _ in $(seq 60); do docker exec "$name" pg_isready -q -h 127.0.0.1 -U sandiego && break; sleep 1; done
    docker exec "$name" psql -qU sandiego -c 'CREATE ROLE sandiego_reader'
    docker exec -i "$name" pg_restore -U sandiego -d sandiego --exit-on-error < "$dump"
    sql="SELECT (SELECT count(*) FROM sample) AS samples, (SELECT count(*) FROM span) AS spans, (SELECT count(*) FROM daily) AS daily, (SELECT max(day) FROM daily) AS newest"
    echo "restored $dump:"; docker exec "$name" psql -U sandiego -c "$sql"
    echo "live now:"; docker compose exec -T db psql -U sandiego -c "$sql"

# Load a dump of the Python version's database (.sql.gz) into the `legacy` schema, replacing what was there.
load-legacy dump:
    #!/usr/bin/env bash
    set -euo pipefail
    db() { docker compose exec -T db "$@"; }
    db dropdb -U sandiego --if-exists legacy_import
    db createdb -U sandiego legacy_import
    db psql -qU sandiego -d legacy_import -c 'DO $$BEGIN CREATE ROLE beehive NOLOGIN; EXCEPTION WHEN duplicate_object THEN NULL; END$$'
    gunzip -c "{{dump}}" | db psql -qU sandiego -d legacy_import -v ON_ERROR_STOP=1 >/dev/null
    db psql -qU sandiego -d legacy_import -c 'ALTER SCHEMA public RENAME TO legacy'
    db psql -qU sandiego -d sandiego -c 'DROP SCHEMA IF EXISTS legacy CASCADE'
    docker compose exec -T db bash -o pipefail -c \
        'pg_dump -U sandiego --no-owner --no-acl -n legacy legacy_import | psql -qU sandiego -d sandiego -v ON_ERROR_STOP=1 >/dev/null'
    db dropdb -U sandiego legacy_import
    echo "loaded; now: just run migrate-legacy"

# Run a recipe on another host: just on timbre deploy
on host recipe *args:
    ssh {{host}} "bash -lc 'export PATH=\$HOME/.cargo/bin:\$PATH; cd {{REPO_DIR}} && just {{recipe}} {{args}}'"
