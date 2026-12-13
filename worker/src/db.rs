use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use sqlx::migrate::Migrator;
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Row};
use tracing::{info, warn};

static MIGRATOR: Migrator = sqlx::migrate!("../migrations");

pub async fn connect_with_retry(database_url: &str, max_attempts: u32) -> Result<PgPool> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        match PgPoolOptions::new()
            .max_connections(4)
            .acquire_timeout(Duration::from_secs(10))
            .connect(database_url)
            .await
        {
            Ok(pool) => return Ok(pool),
            Err(err) if attempt < max_attempts => {
                warn!(attempt, max_attempts, %err, "waiting for postgres");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(err) => {
                return Err(err).context("failed to connect to PostgreSQL");
            }
        }
    }
}

pub async fn ensure_postgis(pool: &PgPool) -> Result<()> {
    sqlx::raw_sql("CREATE EXTENSION IF NOT EXISTS postgis;")
        .execute(pool)
        .await
        .context("failed to ensure postgis extension")?;
    Ok(())
}

async fn has_meta_key(pool: &PgPool, key: &str) -> Result<bool> {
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

async fn set_meta_timestamp(pool: &PgPool, key: &str) -> Result<()> {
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

pub async fn is_import_completed(pool: &PgPool) -> Result<bool> {
    has_meta_key(pool, "import_completed_at").await
}

pub async fn mark_import_completed(pool: &PgPool) -> Result<()> {
    set_meta_timestamp(pool, "import_completed_at").await
}

pub async fn is_bootstrapped(pool: &PgPool) -> Result<bool> {
    has_meta_key(pool, "bootstrap_completed_at").await
}

pub async fn drop_dependent_views(pool: &PgPool) -> Result<()> {
    sqlx::raw_sql("DROP MATERIALIZED VIEW IF EXISTS power_line_lowzoom;")
        .execute(pool)
        .await
        .context("failed to drop dependent views before bootstrap")?;
    Ok(())
}

pub async fn mark_bootstrapped(pool: &PgPool) -> Result<()> {
    set_meta_timestamp(pool, "bootstrap_completed_at").await
}

pub async fn apply_migrations(pool: &PgPool) -> Result<()> {
    let start = Instant::now();
    MIGRATOR
        .run(pool)
        .await
        .context("failed to apply sqlx database migrations")?;
    info!(
        elapsed_ms = start.elapsed().as_millis(),
        count = MIGRATOR.migrations.len(),
        "database migrations up to date"
    );
    Ok(())
}

pub fn list_sql_files(sql_dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files: Vec<PathBuf> = fs::read_dir(sql_dir)
        .with_context(|| format!("failed to read SQL directory {}", sql_dir.display()))?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.extension().and_then(|s| s.to_str()) == Some("sql"))
        .collect();
    files.sort();
    Ok(files)
}

pub const HISTORY_SQL_FILES: &[&str] = &["00_helpers.sql", "04_history_tile_function.sql"];

pub async fn apply_sql_dir(pool: &PgPool, sql_dir: &Path) -> Result<()> {
    let files = list_sql_files(sql_dir)?;
    for path in files {
        info!(file = %path.display(), "applying SQL file");
        let sql = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(pool)
            .await
            .with_context(|| format!("failed to execute {}", path.display()))?;
    }
    Ok(())
}

pub async fn apply_history_sql(pool: &PgPool, sql_dir: &Path) -> Result<()> {
    for name in HISTORY_SQL_FILES {
        let path = sql_dir.join(name);
        info!(file = %path.display(), "applying history SQL file");
        let sql = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(pool)
            .await
            .with_context(|| format!("failed to execute {}", path.display()))?;
    }
    Ok(())
}

pub async fn refresh_lowzoom(pool: &PgPool) -> Result<()> {
    sqlx::raw_sql("REFRESH MATERIALIZED VIEW CONCURRENTLY power_line_lowzoom;")
        .execute(pool)
        .await
        .context("failed to refresh power_line_lowzoom")?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct ReplicationState {
    pub base_url: String,
    pub timestamp: String,
    pub lag_seconds: i64,
}

pub async fn replication_state(pool: &PgPool) -> Result<Option<ReplicationState>> {
    let exists: bool =
        sqlx::query_scalar("SELECT to_regclass('public.osm2pgsql_properties') IS NOT NULL")
            .fetch_one(pool)
            .await?;
    if !exists {
        return Ok(None);
    }

    let row = sqlx::query(
        "SELECT \
             u.value AS base_url, \
             t.value AS ts, \
             GREATEST(0, EXTRACT(EPOCH FROM (now() - t.value::timestamptz))::bigint) AS lag_secs \
         FROM osm2pgsql_properties u \
         JOIN osm2pgsql_properties t ON t.property = 'replication_timestamp' \
         WHERE u.property = 'replication_base_url'",
    )
    .fetch_optional(pool)
    .await?;

    Ok(row.map(|r| ReplicationState {
        base_url: r.get(0),
        timestamp: r.get(1),
        lag_seconds: r.get(2),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_sql_files_in_sorted_order() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../sql");
        let files = list_sql_files(&dir).expect("sql dir should exist");
        let names: Vec<String> = files
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec![
                "00_helpers.sql",
                "01_indexes.sql",
                "02_lowzoom.sql",
                "03_tile_function.sql",
                "04_history_tile_function.sql"
            ]
        );
    }

    #[test]
    fn embedded_migrations_are_ordered_and_concurrent_safe() {
        assert!(!MIGRATOR.migrations.is_empty());
        let versions: Vec<i64> = MIGRATOR.migrations.iter().map(|m| m.version).collect();
        assert!(
            versions.windows(2).all(|w| w[0] < w[1]),
            "migrations must be strictly ascending: {versions:?}"
        );
        for m in MIGRATOR.migrations.iter() {
            let sql = m.sql.as_str();
            if sql.to_ascii_uppercase().contains("CONCURRENTLY") {
                assert!(
                    m.no_tx,
                    "migration {} uses CONCURRENTLY and must start with `-- no-transaction`",
                    m.version
                );
                let stmt_count = sql
                    .split(';')
                    .filter(|s| {
                        s.lines()
                            .any(|l| !l.trim().is_empty() && !l.trim_start().starts_with("--"))
                    })
                    .count();
                assert_eq!(
                    stmt_count, 1,
                    "migration {} uses CONCURRENTLY and must contain a single SQL statement (Postgres wraps multi-statement simple queries in an implicit transaction)",
                    m.version
                );
            }
        }
    }
}
