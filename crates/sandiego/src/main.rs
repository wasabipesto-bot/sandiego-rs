mod web;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use sandiego_core::{
    config::{Config, Mode},
    days, db, legacy, rebuild, tokens,
};
use sandiego_sources::{
    asos, google_fit,
    homeassistant::{Client, HomeAssistantConnector},
    labels, mileage,
    oauth::{OAuthApp, Service},
    oura::{self, OuraConnector},
    phone, prometheus,
    spotify::{self, SpotifyConnector},
    timeline,
    weather::WeatherConnector,
};
use sqlx::PgPool;
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::{Notify, watch};

/// Your personal data, in one place you control.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[arg(long, env = "SANDIEGO_CONFIG", default_value = "config.toml", global = true)]
    config: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the web app, API, connectors and daily rebuild. Applies migrations first.
    Serve {
        #[arg(long, env = "SANDIEGO_LISTEN", default_value = "127.0.0.1:5922")]
        listen: std::net::SocketAddr,
    },
    /// Apply database migrations and refresh the catalog and views.
    Migrate,
    /// Recompute daily and five-minute values for the whole history.
    Rebuild,
    /// Copy the Python version's data from the `legacy` schema and print a comparison.
    MigrateLegacy,
    /// Fill in old data from a file or another store. Shows what it would do unless --apply is given.
    Import {
        #[command(subcommand)]
        command: ImportCommand,
    },
    /// Manage API tokens.
    Token {
        #[command(subcommand)]
        command: TokenCommand,
    },
    /// Ask a running server whether it is healthy; used by the container.
    Health {
        #[arg(long, default_value = "http://127.0.0.1:5922/healthz")]
        url: String,
    },
}

#[derive(Subcommand)]
enum ImportCommand {
    /// A phone's Google Timeline export (Timeline.json).
    GoogleTimeline {
        file: PathBuf,
        #[arg(long)]
        apply: bool,
    },
    /// The folder `Takeout/Fit/All Data` from a Google Takeout.
    GoogleFit {
        folder: PathBuf,
        /// Skip data from this day on, when something better took over.
        #[arg(long)]
        until: chrono::NaiveDate,
        #[arg(long)]
        apply: bool,
    },
    /// A spreadsheet with a date and an odometer reading per line, as CSV.
    Odometer {
        file: PathBuf,
        /// The vehicle's key in the config.
        #[arg(long)]
        vehicle: String,
        #[arg(long)]
        apply: bool,
    },
    /// Outdoor temperature and humidity from an airport weather station's public archive, for days without any.
    Station {
        /// The station's code without the leading K, such as JFK.
        #[arg(long)]
        station: String,
        #[arg(long)]
        from: chrono::NaiveDate,
        #[arg(long)]
        to: chrono::NaiveDate,
        #[arg(long)]
        apply: bool,
    },
    /// Spotify's extended streaming history: the .zip as it arrives, or a folder of them.
    Spotify {
        path: PathBuf,
        #[arg(long)]
        apply: bool,
    },
    /// Groups for labels, as CSV with the columns label, group and weight. For kind `listen` these are genres.
    Labels {
        file: PathBuf,
        #[arg(long)]
        kind: String,
        #[arg(long)]
        apply: bool,
    },
    /// Old Home Assistant values kept in Prometheus, for whole local days.
    Prometheus {
        #[arg(long)]
        from: chrono::NaiveDate,
        #[arg(long)]
        to: chrono::NaiveDate,
        /// Limit to these metrics or span kinds (`sleep` for nights); repeatable.
        #[arg(long)]
        only: Vec<String>,
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Subcommand)]
enum TokenCommand {
    /// Create a token and print it once.
    Create {
        name: String,
        #[arg(long, value_enum)]
        scope: Scope,
    },
    Revoke {
        name: String,
    },
    List,
}

#[derive(Clone, Copy, ValueEnum)]
enum Scope {
    Read,
    Ingest,
}

fn env(name: &str) -> Result<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty()).with_context(|| format!("{name} is not set"))
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,sqlx::postgres::notice=warn".into()),
        )
        .with_ansi(false)
        .init();
    let cli = Cli::parse();
    if let Command::Health { url } = &cli.command {
        reqwest::Client::new().get(url).timeout(Duration::from_secs(5)).send().await?.error_for_status()?;
        return Ok(());
    }
    let config = Config::load(&cli.config)?;
    let pool = db::connect(&env("DATABASE_URL")?, 10).await?;
    let reader = env("SANDIEGO_READER_PASSWORD").ok();
    match cli.command {
        Command::Serve { listen } => {
            db::migrate(&pool, &config, reader.as_deref()).await?;
            serve(config, pool, reader, listen).await?;
        }
        Command::Migrate => db::migrate(&pool, &config, reader.as_deref()).await?,
        Command::Rebuild => {
            rebuild::mark_all(&pool, config.timezone).await?;
            let days = rebuild::Rebuilder::load(&pool, config.timezone).await?.run_dirty(&pool, usize::MAX).await?;
            println!("{days} days rebuilt");
        }
        Command::MigrateLegacy => {
            db::migrate(&pool, &config, reader.as_deref()).await?;
            println!("{}", legacy::migrate(&pool, config.timezone).await?);
        }
        Command::Import { command } => {
            db::migrate(&pool, &config, reader.as_deref()).await?;
            let tz = config.timezone;
            let report = match command {
                ImportCommand::Prometheus { from, to, only, apply } => {
                    let settings = config.prometheus.as_ref().context("no [prometheus] section in the config")?;
                    prometheus::import(&pool, settings, tz, from, to, &only, apply).await?
                }
                ImportCommand::GoogleTimeline { file, apply } => {
                    timeline::import(&pool, &file, &config.places, tz, apply).await?
                }
                ImportCommand::GoogleFit { folder, until, apply } => {
                    google_fit::import(&pool, &folder, tz, days::start_of(tz, until), apply).await?
                }
                ImportCommand::Station { station, from, to, apply } => {
                    asos::import(&pool, &station, tz, from, to, apply).await?
                }
                ImportCommand::Spotify { path, apply } => spotify::import(&pool, &path, tz, apply).await?,
                ImportCommand::Labels { file, kind, apply } => labels::import(&pool, &file, &kind, apply).await?,
                ImportCommand::Odometer { file, vehicle, apply } => {
                    mileage::import(&pool, &file, &vehicle, &config.vehicles, tz, apply).await?
                }
            };
            print!("{report}");
        }
        Command::Token { command } => match command {
            TokenCommand::Create { name, scope } => {
                let scope = match scope {
                    Scope::Read => "read",
                    Scope::Ingest => "ingest",
                };
                println!("{}", tokens::create(&pool, &name, scope).await?);
            }
            TokenCommand::Revoke { name } => tokens::revoke(&pool, &name).await?,
            TokenCommand::List => {
                let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
                    "SELECT name, scope, to_char(last_used, 'YYYY-MM-DD HH24:MI') FROM api_token ORDER BY name",
                )
                .fetch_all(&pool)
                .await?;
                for (name, scope, used) in rows {
                    println!("{name}\t{scope}\tlast used {}", used.as_deref().unwrap_or("never"));
                }
            }
        },
        Command::Health { .. } => unreachable!("handled above"),
    }
    Ok(())
}

/// The application registered with a service, if its ID and secret are in the environment.
fn sign_in(config: &Config, service: &'static Service) -> Result<Option<OAuthApp>> {
    let name = service.name.to_uppercase();
    match (env(&format!("{name}_CLIENT_ID")), env(&format!("{name}_CLIENT_SECRET")), &config.public_url) {
        (Ok(id), Ok(secret), Some(url)) => Ok(Some(OAuthApp::new(service, id, secret, url)?)),
        _ => {
            tracing::warn!("{} is off: it needs {name}_CLIENT_ID, {name}_CLIENT_SECRET and public_url", service.title);
            Ok(None)
        }
    }
}

async fn serve(config: Config, pool: PgPool, reader: Option<String>, listen: std::net::SocketAddr) -> Result<()> {
    let (stop, stopped) = watch::channel(false);
    let mut tasks = tokio::task::JoinSet::new();
    let tz = config.timezone;
    if let Some(ha) = config.homeassistant.clone() {
        match env("HOME_ASSISTANT_API_KEY") {
            Ok(token) => {
                let client = Client::new(&ha.url, token)?;
                let helper = ha.entities.iter().find(|e| matches!(e.mode, Mode::Tap { .. })).map(|e| e.id.clone());
                let connector = HomeAssistantConnector::new(ha, client.clone(), tz, pool.clone());
                tasks.spawn(sandiego_sources::run(connector, pool.clone(), Arc::default(), stopped.clone()));
                if let Some(settings) = config.phone.clone() {
                    let url = config.public_url.clone();
                    tasks.spawn(phone::run(settings, helper, url, client, tz, pool.clone(), stopped.clone()));
                }
            }
            Err(e) => tracing::warn!("Home Assistant connector is off: {e:#}"),
        }
    }
    let mut services = web::Services::new();
    if let Some(settings) = config.oura.clone()
        && let Some(app) = sign_in(&config, &oura::SERVICE)?
    {
        let kick = Arc::new(Notify::new());
        let connector = OuraConnector::new(settings, app.clone(), tz, pool.clone());
        tasks.spawn(sandiego_sources::run(connector, pool.clone(), kick.clone(), stopped.clone()));
        services.insert(app.service.name, web::SignIn { app, kick });
    }
    if let Some(settings) = config.spotify.clone()
        && let Some(app) = sign_in(&config, &spotify::SERVICE)?
    {
        let kick = Arc::new(Notify::new());
        let connector = SpotifyConnector::new(settings, app.clone(), tz, pool.clone());
        tasks.spawn(sandiego_sources::run(connector, pool.clone(), kick.clone(), stopped.clone()));
        services.insert(app.service.name, web::SignIn { app, kick });
    }
    if let Some(settings) = config.weather.clone() {
        let connector = WeatherConnector::new(settings, tz, pool.clone())?;
        tasks.spawn(sandiego_sources::run(connector, pool.clone(), Arc::default(), stopped.clone()));
    }
    if !config.vehicles.is_empty() {
        tasks.spawn(mileage::run(pool.clone(), config.vehicles.clone(), tz, stopped.clone()));
    }
    tasks.spawn(rebuild_loop(config.clone(), pool.clone(), stopped.clone()));

    let app = web::router(config, pool, reader, services).await?;
    let listener = tokio::net::TcpListener::bind(listen).await.with_context(|| format!("listening on {listen}"))?;
    tracing::info!(%listen, version = env!("CARGO_PKG_VERSION"), "ready");
    axum::serve(listener, app).with_graceful_shutdown(shutdown()).await?;
    tracing::info!("stopping");
    let _ = stop.send(true);
    // Every write is a transaction, so cutting off a slow poll loses nothing.
    let _ = tokio::time::timeout(Duration::from_secs(5), async { while tasks.join_next().await.is_some() {} }).await;
    Ok(())
}

async fn rebuild_loop(config: Config, pool: PgPool, mut stop: watch::Receiver<bool>) {
    let rebuilder = loop {
        match rebuild::Rebuilder::load(&pool, config.timezone).await {
            Ok(r) => break r,
            Err(e) => tracing::error!("loading the catalog: {e:#}"),
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
    };
    loop {
        let wait = match rebuilder.run_dirty(&pool, 200).await {
            Ok(200) => Duration::ZERO,
            Ok(0) => Duration::from_secs(15),
            Ok(days) => {
                tracing::debug!(days, "rebuilt");
                Duration::from_secs(15)
            }
            Err(e) => {
                tracing::error!("daily rebuild: {e:#}");
                Duration::from_secs(60)
            }
        };
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            _ = stop.changed() => return,
        }
    }
}

async fn shutdown() {
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("signal handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}
