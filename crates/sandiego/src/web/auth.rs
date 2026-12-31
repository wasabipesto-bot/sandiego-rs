use super::{App, Failure};
use anyhow::{Context, Result, bail};
use axum::{
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::Response,
};
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
use sandiego_core::{config, tokens};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// Checks the signed header Cloudflare Access adds to every request it lets through. Without this, anyone who
/// reached the port directly could pretend to have signed in.
pub struct Access {
    config: config::Access,
    http: reqwest::Client,
    keys: Mutex<Option<(Instant, JwkSet)>>,
}

const KEYS_MAX_AGE: Duration = Duration::from_secs(6 * 3600);
/// An unknown key id triggers a refetch, but not more often than this.
const KEYS_MIN_AGE: Duration = Duration::from_secs(60);

#[derive(serde::Deserialize)]
struct Claims {}

impl Access {
    pub fn new(config: config::Access) -> Self {
        Self { config, http: reqwest::Client::new(), keys: Mutex::new(None) }
    }

    async fn key(&self, kid: &str) -> Result<DecodingKey> {
        let mut held = self.keys.lock().await;
        let find = |set: &JwkSet| set.find(kid).map(DecodingKey::from_jwk).transpose();
        if let Some((at, set)) = &*held {
            let found = find(set)?;
            if at.elapsed() < KEYS_MAX_AGE && (found.is_some() || at.elapsed() < KEYS_MIN_AGE) {
                return found.context("unknown signing key");
            }
        }
        let url = format!("https://{}/cdn-cgi/access/certs", self.config.team_domain);
        let set: JwkSet =
            self.http.get(url).timeout(Duration::from_secs(10)).send().await?.error_for_status()?.json().await?;
        let found = find(&set)?;
        *held = Some((Instant::now(), set));
        found.context("unknown signing key")
    }

    async fn check(&self, headers: &HeaderMap) -> Result<()> {
        let Some(token) = headers.get("cf-access-jwt-assertion") else { bail!("no Access header") };
        let token = token.to_str()?;
        let kid = decode_header(token)?.kid.context("no key id")?;
        verify(token, &self.key(&kid).await?, &self.config)
    }
}

fn verify(token: &str, key: &DecodingKey, config: &config::Access) -> Result<()> {
    let mut rules = Validation::new(Algorithm::RS256);
    rules.set_audience(&[&config.audience]);
    rules.set_issuer(&[format!("https://{}", config.team_domain)]);
    rules.set_required_spec_claims(&["exp", "aud", "iss"]);
    decode::<Claims>(token, key, &rules)?;
    Ok(())
}

pub async fn require_access(State(app): State<App>, request: Request, next: Next) -> Result<Response, Failure> {
    // For looking at pages while developing. Not compiled into release builds.
    #[cfg(debug_assertions)]
    if std::env::var_os("SANDIEGO_DEV_OPEN").is_some() {
        return Ok(next.run(request).await);
    }
    let refused = Failure::new(StatusCode::FORBIDDEN, "open this page through its public address and sign in");
    let Some(access) = &app.access else { return Err(refused) };
    if let Err(e) = access.check(request.headers()).await {
        tracing::warn!("page refused: {e:#}");
        return Err(refused);
    }
    Ok(next.run(request).await)
}

/// Forms may only be sent from our own pages. The Access cookie rides along with requests from other sites too, so
/// without this any page you visit could log entries in your name.
pub async fn same_site(State(app): State<App>, request: Request, next: Next) -> Result<Response, Failure> {
    if request.method().is_safe() {
        return Ok(next.run(request).await);
    }
    let origin = request.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok());
    if origin.is_none() || origin != app.public_url.as_deref() {
        return Err(Failure::new(StatusCode::FORBIDDEN, "this form was not sent from Sandiego's own address"));
    }
    Ok(next.run(request).await)
}

pub async fn require_token(State(app): State<App>, request: Request, next: Next) -> Result<Response, Failure> {
    let token = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or_else(|| Failure::new(StatusCode::UNAUTHORIZED, "send an API token as Authorization: Bearer <token>"))?;
    if tokens::check(&app.pool, token.trim(), "read").await?.is_none() {
        return Err(Failure::new(StatusCode::UNAUTHORIZED, "unknown token"));
    }
    Ok(next.run(request).await)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonwebtoken::{EncodingKey, Header, encode};
    use serde_json::json;
    use std::process::Command;

    fn openssl(args: &[&str]) -> Vec<u8> {
        let out = Command::new("openssl").args(args).output().expect("openssl is needed for this test");
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        out.stdout
    }

    #[test]
    fn only_tokens_for_this_application_pass() {
        // A throwaway key made on the spot, so no private key sits in the repository.
        let private = std::env::temp_dir().join(format!("sandiego-test-{}.pem", std::process::id()));
        std::fs::write(&private, openssl(&["genrsa", "2048"])).unwrap();
        let public = openssl(&["rsa", "-in", private.to_str().unwrap(), "-pubout"]);
        let sign = EncodingKey::from_rsa_pem(&std::fs::read(&private).unwrap()).unwrap();
        std::fs::remove_file(&private).unwrap();
        let key = DecodingKey::from_rsa_pem(&public).unwrap();
        let config = config::Access { team_domain: "team.example".into(), audience: "app".into() };
        let now = chrono::Utc::now().timestamp();
        let check = |aud: &str, iss: &str, exp: i64| {
            let claims = json!({ "aud": [aud], "iss": iss, "exp": exp });
            verify(&encode(&Header::new(Algorithm::RS256), &claims, &sign).unwrap(), &key, &config).is_ok()
        };
        assert!(check("app", "https://team.example", now + 600));
        assert!(!check("another-app", "https://team.example", now + 600));
        assert!(!check("app", "https://other.example", now + 600));
        assert!(!check("app", "https://team.example", now - 600));

        let claims = json!({ "aud": ["app"], "iss": "https://team.example", "exp": now + 600 });
        let forged = encode(&Header::new(Algorithm::HS256), &claims, &EncodingKey::from_secret(&public)).unwrap();
        assert!(verify(&forged, &key, &config).is_err());
    }
}
