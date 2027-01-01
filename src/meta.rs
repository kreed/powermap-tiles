//! Shared `powermap_meta` key-value timestamp helpers used by both the worker
//! bootstrap/lifecycle layer and the continuous history sync engine.

use anyhow::{Context, Result};
use sqlx::PgPool;

async fn meta_table_exists(pool: &PgPool) -> Result<bool> {
    sqlx::query_scalar("SELECT to_regclass('public.powermap_meta') IS NOT NULL")
        .fetch_one(pool)
        .await
        .context("failed to check powermap_meta table")
}

pub async fn ensure_table(pool: &PgPool) -> Result<()> {
    sqlx::raw_sql(
        "CREATE TABLE IF NOT EXISTS powermap_meta (
             key   text PRIMARY KEY,
             value text NOT NULL
         );",
    )
    .execute(pool)
    .await
    .context("failed to ensure powermap_meta table")?;
    Ok(())
}

pub async fn has_key(pool: &PgPool, key: &str) -> Result<bool> {
    if !meta_table_exists(pool).await? {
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

pub async fn get_value(pool: &PgPool, key: &str) -> Result<Option<String>> {
    if !meta_table_exists(pool).await? {
        return Ok(None);
    }

    let value: Option<String> =
        sqlx::query_scalar("SELECT value FROM powermap_meta WHERE key = $1")
            .bind(key)
            .fetch_optional(pool)
            .await
            .with_context(|| format!("failed to read powermap_meta key {key}"))?;
    Ok(value)
}

pub async fn set_value(pool: &PgPool, key: &str, value: &str) -> Result<()> {
    ensure_table(pool).await?;
    sqlx::query(
        "INSERT INTO powermap_meta (key, value)
         VALUES ($1, $2)
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind(key)
    .bind(value)
    .execute(pool)
    .await
    .with_context(|| format!("failed to record powermap_meta key {key}"))?;
    Ok(())
}

pub async fn list_by_prefix(pool: &PgPool, prefix: &str) -> Result<Vec<(String, String)>> {
    if !meta_table_exists(pool).await? {
        return Ok(Vec::new());
    }

    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT key, value FROM powermap_meta WHERE starts_with(key, $1) ORDER BY key",
    )
    .bind(prefix)
    .fetch_all(pool)
    .await
    .with_context(|| format!("failed to list powermap_meta keys with prefix {prefix}"))?;
    Ok(rows)
}

pub async fn delete_key(pool: &PgPool, key: &str) -> Result<()> {
    if !meta_table_exists(pool).await? {
        return Ok(());
    }

    sqlx::query("DELETE FROM powermap_meta WHERE key = $1")
        .bind(key)
        .execute(pool)
        .await
        .with_context(|| format!("failed to delete powermap_meta key {key}"))?;
    Ok(())
}

pub async fn set_timestamp(pool: &PgPool, key: &str) -> Result<()> {
    ensure_table(pool).await?;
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
