//! Pages (behind Cloudflare Access), the read-only API (bearer tokens), and health and metrics (open, no personal data).
mod api;
mod auth;
mod pages;

use anyhow::Result;
use axum::{
    Router,
    http::{HeaderValue, StatusCode, header},
    middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use sandiego_core::{config::Config, db::READER};
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use std::{str::FromStr, sync::Arc, time::Duration};

#[derive(Clone)]
pub struct App {
    pub pool: PgPool,
    /// Logs in as the read-only account. Everything the API returns comes through here.
    pub reader: Option<PgPool>,
    pub access: Option<Arc<auth::Access>>,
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

pub async fn router(config: Config, pool: PgPool, reader_password: Option<String>) -> Result<Router> {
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
    let app = App { pool, reader, access: config.access.map(|a| Arc::new(auth::Access::new(a))) };

    let pages = Router::new()
        .route("/", get(pages::status))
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
        .merge(pages)
        .nest("/api/v1", api)
        .route("/healthz", get(pages::healthz))
        .route("/metrics", get(pages::prometheus))
        .route("/style.css", get(style))
        .with_state(app))
}

async fn style() -> impl IntoResponse {
    ([(header::CONTENT_TYPE, HeaderValue::from_static("text/css"))], include_str!("../../templates/style.css"))
}
