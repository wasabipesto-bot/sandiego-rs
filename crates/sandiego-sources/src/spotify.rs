//! Spotify, in three forms: the extended streaming history (complete, on request), the account data (the last year, less
//! exact), and the last 50 plays, polled to cover the time until the next export. Only song, artist, album and times are
//! kept; the network addresses, countries and devices in the exports are never read.
use crate::{
    Connector, Polled, finish,
    oauth::{OAuthApp, Service},
};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Duration, NaiveDateTime, Utc};
use chrono_tz::Tz;
use sandiego_core::write::{self, NewSpan};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use std::{
    collections::BTreeMap,
    fmt::Write,
    fs::File,
    io::{BufReader, Read},
    path::{Path, PathBuf},
};

const SOURCE: &str = "spotify";
const PREFIX: &str = "Streaming_History_Audio";
const ACCOUNT_SOURCE: &str = "spotify_account";
const ACCOUNT_PREFIX: &str = "StreamingHistory_music";
const RECENT_SOURCE: &str = "spotify_recent";

pub const SERVICE: Service = Service {
    name: SOURCE,
    title: "Spotify",
    authorize: "https://accounts.spotify.com/authorize",
    token: "https://accounts.spotify.com/api/token",
    scopes: "user-read-recently-played",
    basic: true,
    margin: Duration::minutes(5),
};

#[derive(Deserialize)]
struct Play {
    /// When the play ended.
    ts: DateTime<Utc>,
    ms_played: i64,
    spotify_track_uri: Option<String>,
    #[serde(rename = "master_metadata_track_name")]
    track: Option<String>,
    #[serde(rename = "master_metadata_album_artist_name")]
    artist: Option<String>,
    #[serde(rename = "master_metadata_album_album_name")]
    album: Option<String>,
}

/// A play in the account data, which knows the end only to the minute.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountPlay {
    end_time: String,
    artist_name: String,
    track_name: String,
    ms_played: i64,
}

fn is_history(path: &Path, prefix: &str) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    name.starts_with(prefix) && path.extension().is_some_and(|e| e == "json")
}

fn read<T: serde::de::DeserializeOwned>(path: &Path, prefix: &str) -> Result<Vec<T>> {
    let mut files: Vec<PathBuf> = if path.is_dir() {
        std::fs::read_dir(path)?.filter_map(|f| Some(f.ok()?.path())).collect()
    } else {
        vec![path.to_path_buf()]
    };
    files.sort();
    let mut out: Vec<T> = Vec::new();
    let mut add = |reader: Box<dyn Read + '_>, name: &str| -> Result<()> {
        let plays: Vec<T> =
            serde_json::from_reader(BufReader::new(reader)).with_context(|| format!("reading {name}"))?;
        out.extend(plays);
        Ok(())
    };
    for file in files {
        if is_history(&file, prefix) {
            add(Box::new(File::open(&file)?), &file.display().to_string())?;
        } else if file.extension().is_some_and(|e| e == "zip") {
            let mut archive =
                zip::ZipArchive::new(File::open(&file)?).with_context(|| format!("opening {}", file.display()))?;
            let names: Vec<String> =
                archive.file_names().filter(|n| is_history(Path::new(n), prefix)).map(String::from).collect();
            for name in names {
                add(Box::new(archive.by_name(&name)?), &name)?;
            }
        }
    }
    Ok(out)
}

/// Songs only, without the rows an export (or two overlapping ones) repeats.
fn songs(plays: Vec<Play>) -> Vec<(NewSpan, Value)> {
    let mut out: BTreeMap<String, (NewSpan, Value)> = BTreeMap::new();
    for p in plays {
        let (Some(uri), Some(track), Some(artist)) = (p.spotify_track_uri, p.track, p.artist) else { continue };
        if p.ms_played <= 0 {
            continue;
        }
        let id = format!("{}/{}/{}", p.ts.timestamp(), uri.trim_start_matches("spotify:track:"), p.ms_played);
        let span = NewSpan {
            kind: "listen".into(),
            label: artist,
            start: p.ts - Duration::milliseconds(p.ms_played),
            end: p.ts,
            external_id: id.clone(),
        };
        out.insert(id, (span, json!({ "track": track, "album": p.album, "uri": uri })));
    }
    out.into_values().collect()
}

fn account_songs(plays: Vec<AccountPlay>) -> Vec<(NewSpan, Value)> {
    let mut out: BTreeMap<String, (NewSpan, Value)> = BTreeMap::new();
    for p in plays.into_iter().filter(|p| p.ms_played > 0) {
        let Ok(end) = NaiveDateTime::parse_from_str(&p.end_time, "%Y-%m-%d %H:%M") else { continue };
        let end = end.and_utc();
        let id = format!("{}/{}/{}/{}", end.timestamp(), p.artist_name, p.track_name, p.ms_played);
        let span = NewSpan {
            kind: "listen".into(),
            label: p.artist_name,
            start: end - Duration::milliseconds(p.ms_played),
            end,
            external_id: id.clone(),
        };
        out.insert(id, (span, json!({ "track": p.track_name })));
    }
    out.into_values().collect()
}

pub async fn import(pool: &PgPool, path: &Path, tz: Tz, apply: bool) -> Result<String> {
    let mut report = String::new();
    let mut tx = pool.begin().await?;
    let mut any = false;
    let found = [(SOURCE, songs(read(path, PREFIX)?)), (ACCOUNT_SOURCE, account_songs(read(path, ACCOUNT_PREFIX)?))];
    for (key, rows) in found {
        let (Some(first), Some(last)) = (rows.iter().map(|r| r.0.start).min(), rows.iter().map(|r| r.0.end).max())
        else {
            continue;
        };
        any = true;
        let source = write::source_id(pool, key).await?;
        let changed = write::upsert_spans_with(&mut tx, tz, source, "listen", &rows).await?;
        let hours: f64 = rows.iter().map(|r| (r.0.end - r.0.start).as_seconds_f64() / 3600.0).sum();
        let day = |t: DateTime<Utc>| t.with_timezone(&tz).date_naive();
        writeln!(
            report,
            "{key}: {} plays, {hours:.0} hours, {} to {}, {changed} new or changed",
            rows.len(),
            day(first),
            day(last)
        )?;
    }
    ensure!(any, "no {PREFIX}*.json or {ACCOUNT_PREFIX}*.json found");
    finish(tx, SOURCE, "", &mut report, apply).await?;
    Ok(report)
}

pub struct SpotifyConnector {
    config: sandiego_core::config::Spotify,
    app: OAuthApp,
    tz: Tz,
    pool: PgPool,
}

impl SpotifyConnector {
    pub fn new(config: sandiego_core::config::Spotify, app: OAuthApp, tz: Tz, pool: PgPool) -> Self {
        Self { config, app, tz, pool }
    }

    async fn recent(&self, token: &str) -> Result<reqwest::Response> {
        let url = "https://api.spotify.com/v1/me/player/recently-played?limit=50";
        Ok(self.app.http.get(url).bearer_auth(token).send().await?)
    }
}

/// `played_at` is taken as the end of the play. It began a song's length earlier, or when the play before it ended.
fn recent_songs(body: &Value) -> Vec<(NewSpan, Value)> {
    let mut plays: Vec<(DateTime<Utc>, &Value)> = body["items"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|i| Some((DateTime::parse_from_rfc3339(i["played_at"].as_str()?).ok()?.to_utc(), &i["track"])))
        .collect();
    plays.sort_by_key(|p| p.0);
    let mut out = Vec::new();
    let mut before: Option<DateTime<Utc>> = None;
    for (end, track) in plays {
        let previous = before.replace(end);
        let (Some(name), Some(ms)) = (track["name"].as_str(), track["duration_ms"].as_i64()) else { continue };
        // Exports file a play under the album's artist, so the same is done here.
        let artist = track["album"]["artists"][0]["name"].as_str().or(track["artists"][0]["name"].as_str());
        let Some(artist) = artist else { continue };
        let start = end - Duration::milliseconds(ms);
        out.push((
            NewSpan {
                kind: "listen".into(),
                label: artist.to_string(),
                start: previous.map_or(start, |p| start.max(p)),
                end,
                external_id: end.timestamp_millis().to_string(),
            },
            json!({ "track": name, "album": track["album"]["name"], "uri": track["uri"] }),
        ));
    }
    out
}

impl Connector for SpotifyConnector {
    fn name(&self) -> &'static str {
        SERVICE.name
    }
    fn interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(self.config.poll_seconds)
    }

    async fn poll(&mut self) -> Result<Polled> {
        let mut response = self.recent(&self.app.access(&self.pool, false).await?).await?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            response = self.recent(&self.app.access(&self.pool, true).await?).await?;
        }
        let status = response.status();
        if !status.is_success() {
            bail!("Spotify answered {status}: {}", response.text().await.unwrap_or_default());
        }
        let mut rows = recent_songs(&response.json().await?);
        let source = write::source_id(&self.pool, RECENT_SOURCE).await?;
        let mut warnings = Vec::new();
        let known: Option<DateTime<Utc>> =
            sqlx::query_scalar("SELECT max(end_ts) FROM span WHERE source_id = $1 AND kind = 'listen'")
                .bind(source)
                .fetch_one(&self.pool)
                .await?;
        if let Some(oldest) = rows.first().map(|r| r.0.end) {
            if rows.len() == 50 && known.is_some_and(|k| k < oldest) {
                warnings.push("more than 50 songs since the last poll; some are missing until the next export".into());
            }
            // What came before the oldest play is unknown now but may have been known last time; keep that version.
            if known.is_some_and(|k| k >= oldest) {
                rows.remove(0);
            }
        }
        let newest = rows.last().map(|r| r.0.end).max(known);
        let mut tx = self.pool.begin().await?;
        let changed = write::upsert_spans_with(&mut tx, self.tz, source, "listen", &rows).await?;
        tx.commit().await?;
        Ok(Polled { changed, newest, warnings, feeds: Vec::new() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn songs_once_and_podcasts_never() {
        let row = |uri: &str, ms: i64| {
            format!(
                r#"{{"ts": "2026-06-01T12:03:00Z", "ip_addr": "192.0.2.1", "ms_played": {ms}, "spotify_track_uri": {uri},
                "master_metadata_track_name": "Song", "master_metadata_album_artist_name": "Band",
                "master_metadata_album_album_name": null, "episode_name": null}}"#
            )
        };
        let song = r#""spotify:track:abc""#;
        let text = format!("[{}, {}, {}, {}]", row(song, 180_000), row(song, 180_000), row(song, 0), row("null", 5));
        let out = songs(serde_json::from_str(&text).unwrap());
        assert_eq!(out.len(), 1);
        assert_eq!((out[0].0.end - out[0].0.start).num_minutes(), 3);
        assert_eq!(out[0].0.label, "Band");
        assert!(!out[0].1.to_string().contains("192.0.2.1"));
    }

    #[test]
    fn recent_plays_end_when_played() {
        let item = |at: &str, ms: i64| {
            json!({ "played_at": at, "track": { "name": "Song", "duration_ms": ms, "uri": "spotify:track:x",
                "artists": [{ "name": "Guest" }], "album": { "name": "Record", "artists": [{ "name": "Band" }] } } })
        };
        // Newest first, as Spotify sends them. The second song was cut off after one minute.
        let body =
            json!({ "items": [item("2026-06-01T12:04:00.000Z", 200_000), item("2026-06-01T12:03:00.000Z", 180_000)] });
        let out = recent_songs(&body);
        assert_eq!(out.iter().map(|r| (r.0.end - r.0.start).num_seconds()).collect::<Vec<_>>(), [180, 60]);
        assert_eq!(out[0].0.label, "Band");
    }

    #[test]
    fn account_plays() {
        let text = r#"[{"endTime": "2026-10-30 20:52", "artistName": "Band", "trackName": "Song", "msPlayed": 60000},
            {"endTime": "2026-10-30 20:52", "artistName": "Band", "trackName": "Song", "msPlayed": 0}]"#;
        let out = account_songs(serde_json::from_str(text).unwrap());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0.start.to_rfc3339(), "2026-10-30T20:51:00+00:00");
    }
}
