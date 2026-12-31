//! Pages (behind Cloudflare Access), the read-only API (bearer tokens), and health and metrics (open, no personal data).
mod api;
mod auth;
mod day;
mod log;
mod miles;
mod pages;

use anyhow::Result;
use axum::{
    Router,
    http::{HeaderValue, StatusCode, header},
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use sandiego_core::{
    config::{Config, Vehicle},
    db::READER,
};
use sandiego_sources::oauth::OAuthApp;
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::{collections::BTreeMap, str::FromStr, sync::Arc, time::Duration};
use tokio::sync::Notify;

#[derive(Clone)]
pub struct App {
    pub pool: PgPool,
    /// Logs in as the read-only account. Everything the API returns comes through here.
    pub reader: Option<PgPool>,
    pub access: Option<Arc<auth::Access>>,
    pub services: Services,
    pub tz: chrono_tz::Tz,
    pub public_url: Option<Arc<str>>,
    pub glass: f64,
    pub vehicles: Arc<[Vehicle]>,
}

/// Services that can be connected here, by name.
pub type Services = BTreeMap<&'static str, SignIn>;

/// Signing in to a service, and waking its connector afterwards.
#[derive(Clone)]
pub struct SignIn {
    pub app: OAuthApp,
    pub kick: Arc<Notify>,
}

/// An error page or message that never leaks internals; the details go to the log.
pub struct Failure(StatusCode, String);

impl Failure {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self(status, message.into())
    }
}

impl<E: Into<anyhow::Error>> From<E> for Failure {
    fn from(e: E) -> Self {
        tracing::error!("request failed: {:#}", e.into());
        Self(StatusCode::INTERNAL_SERVER_ERROR, "internal error".into())
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        (self.0, axum::Json(serde_json::json!({ "error": self.1 }))).into_response()
    }
}

pub async fn router(
    config: Config,
    pool: PgPool,
    reader_password: Option<String>,
    services: Services,
) -> Result<Router> {
    let reader = match reader_password {
        Some(password) => {
            let options =
                PgConnectOptions::from_str(&std::env::var("DATABASE_URL")?)?.username(READER).password(&password);
            Some(
                PgPoolOptions::new()
                    .max_connections(4)
                    .acquire_timeout(Duration::from_secs(10))
                    .connect_lazy_with(options),
            )
        }
        None => {
            tracing::warn!("SANDIEGO_READER_PASSWORD is not set, so the API is off");
            None
        }
    };
    if config.access.is_none() {
        tracing::warn!("no [access] section in the config, so the pages refuse everyone");
    }
    let app = App {
        pool,
        reader,
        access: config.access.map(|a| Arc::new(auth::Access::new(a))),
        services,
        tz: config.timezone,
        public_url: config.public_url.map(|u| u.trim_end_matches('/').into()),
        glass: config.water_glass_oz,
        vehicles: config.vehicles.into(),
    };

    let pages = Router::new()
        .route("/", get(log::today))
        .route("/log", post(log::add))
        .route("/log/undo", post(log::undo))
        .route("/day", get(day::latest))
        .route("/day/{date}", get(day::show))
        .route("/miles", get(miles::show).post(miles::add))
        .route("/status", get(pages::status))
        .route("/connect/{service}", get(pages::connect))
        .route("/connect/{service}/callback", get(pages::connected))
        .layer(middleware::from_fn_with_state(app.clone(), auth::same_site))
        .layer(middleware::from_fn_with_state(app.clone(), auth::require_access));
    let api = Router::new()
        .route("/metrics", get(api::metrics))
        .route("/daily", get(api::daily))
        .route("/samples", get(api::samples))
        .route("/spans", get(api::spans))
        .route("/query", post(api::query))
        .layer(middleware::from_fn_with_state(app.clone(), auth::require_token))
        .route("/openapi.json", get(api::openapi));
    Ok(Router::new()
        .merge(pages.layer(middleware::from_fn(fresh)))
        .nest("/api/v1", api.layer(middleware::from_fn(fresh)))
        .route("/healthz", get(pages::healthz))
        .route("/metrics", get(pages::prometheus))
        .route("/style.css", get(style))
        .route("/icon.svg", get(icon))
        .route("/manifest.webmanifest", get(manifest))
        .with_state(app))
}

async fn icon() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, HeaderValue::from_static("image/svg+xml"))], include_str!("../../templates/icon.svg"))
}

async fn manifest() -> impl IntoResponse {
    let body = serde_json::json!({
        "name": "Sandiego", "short_name": "Sandiego", "start_url": "/", "display": "standalone",
        "background_color": "#1a1916", "theme_color": "#1a1916",
        "icons": [{ "src": "/icon.svg", "sizes": "any", "type": "image/svg+xml", "purpose": "any" }]
    });
    ([(header::CONTENT_TYPE, HeaderValue::from_static("application/manifest+json"))], body.to_string())
}

const STYLE: &str = include_str!("../../templates/style.css");

/// The stylesheet's address changes with its content, so no browser or proxy can pair a new page with old styles.
pub fn style_url() -> String {
    static URL: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        let hash =
            STYLE.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3));
        format!("/style.css?v={hash:016x}")
    });
    URL.clone()
}

async fn style() -> impl IntoResponse {
    let headers = [
        (header::CONTENT_TYPE, HeaderValue::from_static("text/css; charset=utf-8")),
        (header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=31536000, immutable")),
    ];
    (headers, STYLE)
}

/// Pages hold personal data and change by the minute: no copy is reused without asking.
async fn fresh(request: axum::extract::Request, next: middleware::Next) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().entry(header::CACHE_CONTROL).or_insert(HeaderValue::from_static("private, no-store"));
    response
}
