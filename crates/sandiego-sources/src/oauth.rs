//! Signing in to services that use OAuth, and keeping their tokens fresh.
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

/// What differs between services.
pub struct Service {
    /// The connector's name, also used in addresses.
    pub name: &'static str,
    pub title: &'static str,
    pub authorize: &'static str,
    pub token: &'static str,
    pub scopes: &'static str,
    /// Send the client's ID and secret as a header instead of form fields.
    pub basic: bool,
    /// Renew when less than this is left.
    pub margin: Duration,
}

/// An application registered with one of them.
#[derive(Clone)]
pub struct OAuthApp {
    pub service: &'static Service,
    client_id: String,
    client_secret: String,
    redirect: String,
    pub http: reqwest::Client,
}

#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    /// Absent when the old one stays valid.
    refresh_token: Option<String>,
    expires_in: i64,
}

impl OAuthApp {
    pub fn new(service: &'static Service, client_id: String, client_secret: String, public_url: &str) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("sandiego/", env!("CARGO_PKG_VERSION")))
            .timeout(std::time::Duration::from_secs(60))
            .build()?;
        let redirect = format!("{}/connect/{}/callback", public_url.trim_end_matches('/'), service.name);
        Ok(Self { service, client_id, client_secret, redirect, http })
    }

    pub fn authorize_url(&self, state: &str) -> Result<String> {
        let query = [
            ("response_type", "code"),
            ("client_id", &self.client_id),
            ("redirect_uri", &self.redirect),
            ("scope", self.service.scopes),
            ("state", state),
        ];
        Ok(self.http.get(self.service.authorize).query(&query).build()?.url().to_string())
    }

    async fn token(&self, form: &[(&str, &str)], old_refresh: Option<&str>) -> Result<Value> {
        let mut form = form.to_vec();
        let mut request = self.http.post(self.service.token);
        if self.service.basic {
            request = request.basic_auth(&self.client_id, Some(&self.client_secret));
        } else {
            form.push(("client_id", &self.client_id));
            form.push(("client_secret", &self.client_secret));
        }
        let response = request.form(&form).send().await?;
        let status = response.status();
        if !status.is_success() {
            // The error body names the reason and holds no secrets.
            let why = response.text().await.unwrap_or_default();
            bail!("{} sign-in failed ({status}): {why}", self.service.title);
        }
        let t: Tokens = response.json().await?;
        let refresh = t.refresh_token.or(old_refresh.map(String::from)).context("no refresh token was given")?;
        let expires = Utc::now() + Duration::seconds(t.expires_in);
        Ok(json!({ "access_token": t.access_token, "refresh_token": refresh, "expires": expires }))
    }

    /// Finish signing in with the code the service sent back.
    pub async fn connect(&self, pool: &PgPool, code: &str) -> Result<()> {
        let form = [("grant_type", "authorization_code"), ("code", code), ("redirect_uri", self.redirect.as_str())];
        let credentials = self.token(&form, None).await?;
        sqlx::query(
            "INSERT INTO connector_secret (connector, credentials) VALUES ($1, $2)
             ON CONFLICT (connector) DO UPDATE SET credentials = excluded.credentials",
        )
        .bind(self.service.name)
        .bind(credentials)
        .execute(pool)
        .await?;
        Ok(())
    }

    /// A valid access token. Some refresh tokens work only once, so a new pair is saved before it is used, and the row
    /// stays locked meanwhile.
    pub async fn access(&self, pool: &PgPool, force: bool) -> Result<String> {
        let mut tx = pool.begin().await?;
        let held: Option<Value> =
            sqlx::query_scalar("SELECT credentials FROM connector_secret WHERE connector = $1 FOR UPDATE")
                .bind(self.service.name)
                .fetch_optional(&mut *tx)
                .await?;
        let mut held = held.context("not connected yet: press Connect on the status page")?;
        let expires: DateTime<Utc> = serde_json::from_value(held["expires"].clone())?;
        if force || expires - Utc::now() < self.service.margin {
            let refresh = held["refresh_token"].as_str().context("no refresh token")?.to_string();
            held = self
                .token(&[("grant_type", "refresh_token"), ("refresh_token", &refresh)], Some(&refresh))
                .await
                .context("if this persists, sign in again on the status page")?;
            sqlx::query("UPDATE connector_secret SET credentials = $2 WHERE connector = $1")
                .bind(self.service.name)
                .bind(&held)
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
        }
        Ok(held["access_token"].as_str().context("no access token")?.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_in_address_is_complete() {
        let app = OAuthApp::new(&crate::oura::SERVICE, "id".into(), "secret".into(), "https://x.example/").unwrap();
        let url = app.authorize_url("abc").unwrap();
        assert!(url.contains("redirect_uri=https%3A%2F%2Fx.example%2Fconnect%2Foura%2Fcallback"), "{url}");
        assert!(url.contains("state=abc") && !url.contains("secret"));
    }
}
