# Sandiego

Your personal data in one place you control: sleep, steps, heart rate, climate, places and more, in a Postgres database you can chart, query and correct. This is the Rust successor to [the Python version](https://github.com/wasabipesto/sandiego).

## How it works

One program, `sandiego`, does everything:

- **Connectors** poll each source on their own schedule and catch up after an outage. Home Assistant is the first.
- **A daily rebuild** turns readings into one value per day and one per five minutes, always from the original data. When several sources cover a day, the best-ranked one with reasonable coverage wins.
- **A web page** shows what each source last delivered.
- **A read-only API** serves other programs, including plain SQL.

Two rules hold throughout. A day runs from midnight to midnight in your home time zone, except that sleep belongs to the day you wake up. And missing data is never stored as zero.

## Running it

You need Docker with Compose, and [just](https://github.com/casey/just).

```
cp .env.example .env                  # passwords and tokens
cp config.example.toml config.toml    # which Home Assistant entities feed which metrics
docker compose up -d
just health
```

The web page only accepts visitors who come through the Cloudflare Access application named in `config.toml`.

| Command | What it does |
| --- | --- |
| `just deploy` | Back up, pull new images, restart, check health |
| `just backup` / `just restore-drill` | Back up now / prove the newest backup restores |
| `just run token create NAME --scope read` | Make an API token, shown once |
| `just run rebuild` | Recompute every day from the stored readings |
| `just load-legacy FILE` then `just run migrate-legacy` | Bring over the Python version's data and print a comparison |

## Charts

Point Grafana at Postgres as `sandiego_reader`, which can read the `api` schema and nothing else.

| View | One row per | Use it for |
| --- | --- | --- |
| `api.daily_wide` | day, a column per metric | Most panels |
| `api.intraday_5m` | five minutes, a column per metric | Panels within a day |
| `api.intraday_1m` | minute | Sources that report every minute |
| `api.spans` | stretch of time | Sleep, places, activity |

```sql
SELECT time, heart_rate, steps FROM api.intraday_5m WHERE $__timeFilter(time) ORDER BY time
```

## API

Send a token as `Authorization: Bearer …`. `GET /api/v1/openapi.json` describes every endpoint.

```
curl -H "Authorization: Bearer $TOKEN" "$HOST/api/v1/daily?metrics=steps,heart_rate:p10&from=2026-01-01"
curl -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" "$HOST/api/v1/query" \
     -d '{"sql": "SELECT day, steps FROM daily_wide ORDER BY steps DESC NULLS LAST LIMIT 5"}'
```

Notes, coordinates, original documents and credentials are never exposed.

## Development

`just check` runs the lints and unit tests; `just test-db` adds the database tests in a throwaway Postgres. A new metric needs no migration: add it to `config.toml`, or to `crates/sandiego-core/src/catalog.rs` if everyone would want it.
