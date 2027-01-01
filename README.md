# Sandiego

Your personal data in one place you control: sleep, steps, heart rate, climate, places and more, in a Postgres database you can chart, query and correct. This is the Rust successor to [the Python version](https://github.com/wasabipesto/sandiego).

## How it works

One program, `sandiego`, does everything:

- **Connectors** poll Home Assistant, Oura, Spotify and Open-Meteo, each on its own schedule, and catch up after an outage.
- **A daily rebuild** turns readings into one value per day and one per five minutes, always from the original data. When several sources cover a day, the best-ranked one with reasonable coverage wins.
- **Importers** bring in Google Timeline, Google Fit, Spotify exports, odometer spreadsheets and old values from Prometheus.
- **A small web app** logs mood, water and odometer readings, shows any day hour by hour, and shows the state of each source.
- **Phone notifications** ask for a mood, and tell you once when a source has gone quiet.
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

## Oura

1. Create an application at [cloud.ouraring.com](https://cloud.ouraring.com/oauth/applications) with the redirect address `<public_url>/connect/oura/callback`.
2. Put its ID and secret in `.env`, and `public_url` and an `[oura]` section in `config.toml`.
3. Press **Connect Oura** on the status page. The whole history is loaded first.

## Mood prompts

With a `[phone]` section, Sandiego sends a notification with three buttons at the times you choose. Android tells Home Assistant which one you tapped, and a small automation passes it on. In Home Assistant, create a **Text** helper named `Sandiego mood`, then an automation with this YAML:

```yaml
alias: Sandiego mood tap
mode: queued
triggers:
  - trigger: event
    event_type: mobile_app_notification_action
conditions:
  - condition: template
    value_template: "{{ trigger.event.data.action.startswith('SANDIEGO_MOOD_') }}"
actions:
  - action: input_text.set_value
    target:
      entity_id: input_text.sandiego_mood
    data:
      value: "{{ trigger.event.data.action[-1] }} {{ trigger.event.time_fired.isoformat() }}"
```

Sandiego reads the helper's history, so taps survive if it was down. No prompt is sent until the helper exists.

## Places and miles

Google keeps Timeline on your phone, and Takeout no longer includes it. On Android, open **Settings → Location → Location services → Timeline → Export Timeline data**, then:

```
cp Timeline.json imports/
just run import google-timeline /imports/Timeline.json            # shows what it would do
just run import google-timeline /imports/Timeline.json --apply
```

Repeat whenever you like: a newer export replaces the period it covers. Timeline does not name places, so the import lists the ones worth adding to `config.toml` as `[[place]]`; import again after adding some. A named place still counts as home or work for the years Google saw it that way; add `counts_as = "Home"`, with `from` and `until` dates if you moved, to decide that yourself. A place with a radius of 500 m or more is an area, such as a campus: a stay there is split among the named buildings that Google's finer points fall in. Coordinates are kept in the database but never shown by the API.

Each `[[vehicle]]` gets an odometer. `import odometer FILE.csv --vehicle KEY` reads a spreadsheet with a date and a reading per line, and the Miles page takes new ones. The miles between two readings are shared among the days in proportion to driving seen by Timeline or the phone, and always add up exactly to the odometer. Miles in a vehicle that was read daily are not counted towards the others.

## Music

Ask Spotify for your **extended streaming history**, and import the .zip as it arrives: `import spotify FILE.zip`. It holds every play with its real length. The smaller **account data** export works too.

To cover the time until your next export, create an app in the [Spotify dashboard](https://developer.spotify.com/dashboard) with the redirect address `<public_url>/connect/spotify/callback`, put its ID and secret in `.env`, add a `[spotify]` section, and press **Connect Spotify** on the status page. Spotify only gives the last 50 plays, and asks you to sign in again every six months. A later export replaces what was worked out from recent plays.

Genres come from `import labels FILE.csv --kind listen`, a list of artist, genre and weight. `api.listens` and `api.listening_by_genre` are made for charts.

## Weather

With a `[weather]` section, each day gets the weather and air quality of the area where you spent most of it. The location is rounded to about 7 miles before it is sent to Open-Meteo.

## Filling old gaps

`import station --station JFK --from 2020-01-01 --to 2024-12-31` fetches outdoor temperature and humidity from an airport weather station's [public archive](https://mesonet.agron.iastate.edu/request/download.phtml). It is used only for days nothing else covers.

The `Takeout/Fit/All Data` folder of a Google Takeout holds steps, heart rate, weight and activity: `import google-fit FOLDER --until DATE`.

If Prometheus scrapes Home Assistant, `sandiego import prometheus --from 2026-01-01 --to 2026-02-01` shows what it could fill in, and `--apply` keeps it. The `[prometheus]` section of the config says which series feed which metrics. Live Home Assistant data wins where both exist.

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
