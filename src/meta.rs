//! Shared `powermap_meta` key-value timestamp helpers used by both the worker
//! bootstrap/lifecycle layer and the continuous history sync engine.

use anyhow::{Context, Result};
use sqlx::PgPool;

pub async fn has_key(pool: &PgPool, key: &str) -> Result<bool> {
    let has_meta: bool =
        sqlx::query_scalar("SELECT to_regclass('public.powermap_meta') IS NOT NULL")
            .fetch_one(pool)
            .await
            .context("failed to check powermap_meta table")?;
    if !has_meta {
        return Ok(false);
    }

    let exists: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM powermap_meta WHERE key = $1)")
            .bind(key)
            .fetch_one(pool)
            .await
            .with_context(|| format!("failed to check powermap_meta key {key}"))?;
    Ok(exists)
}

pub async fn set_timestamp(pool: &PgPool, key: &str) -> Result<()> {
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS powermap_meta (
             key   text PRIMARY KEY,
             value text NOT NULL
         );",
    )
    .execute(pool)
    .await
    .context("failed to ensure powermap_meta table")?;
    sqlx::query(
        "INSERT INTO powermap_meta (key, value)
         VALUES ($1, now()::text)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind(key)
    .execute(pool)
    .await
    .with_context(|| format!("failed to record powermap_meta key {key}"))?;
    Ok(())
}
