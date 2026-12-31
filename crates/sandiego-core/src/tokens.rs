//! API tokens: shown once, stored hashed.
use anyhow::{Result, ensure};
use rand::Rng;
use sha2::{Digest, Sha256};
use sqlx::PgPool;

fn hash(token: &str) -> String {
    Sha256::digest(token).iter().map(|b| format!("{b:02x}")).collect()
}

pub async fn create(pool: &PgPool, name: &str, scope: &str) -> Result<String> {
    let bytes: [u8; 32] = rand::rng().random();
    let token = format!("sd_{}", bytes.iter().map(|b| format!("{b:02x}")).collect::<String>());
    let done =
        sqlx::query("INSERT INTO api_token (name, token_hash, scope) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING")
            .bind(name)
            .bind(hash(&token))
            .bind(scope)
            .execute(pool)
            .await?;
    ensure!(done.rows_affected() == 1, "a token named {name:?} already exists; revoke it first");
    Ok(token)
}

pub async fn revoke(pool: &PgPool, name: &str) -> Result<()> {
    let done = sqlx::query("DELETE FROM api_token WHERE name = $1").bind(name).execute(pool).await?;
    ensure!(done.rows_affected() == 1, "no token named {name:?}");
    Ok(())
}

/// The name of the consumer if the token is valid for this scope.
pub async fn check(pool: &PgPool, token: &str, scope: &str) -> Result<Option<String>> {
    Ok(sqlx::query_scalar("UPDATE api_token SET last_used = now() WHERE token_hash = $1 AND scope = $2 RETURNING name")
        .bind(hash(token))
        .bind(scope)
        .fetch_optional(pool)
        .await?)
}
