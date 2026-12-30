use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use sqlx::migrate::Migrator;
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Row};
use tracing::{info, warn};

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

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

pub async fn is_import_completed(pool: &PgPool) -> Result<bool> {
    crate::meta::has_key(pool, "import_completed_at").await
}

pub async fn mark_import_completed(pool: &PgPool) -> Result<()> {
    crate::meta::set_timestamp(pool, "import_completed_at").await
}

pub async fn is_history_completed(pool: &PgPool) -> Result<bool> {
    crate::meta::has_key(pool, "history_completed_at").await
}

pub async fn mark_history_completed(pool: &PgPool) -> Result<()> {
    crate::meta::set_timestamp(pool, "history_completed_at").await
}

pub async fn is_bootstrapped(pool: &PgPool) -> Result<bool> {
    crate::meta::has_key(pool, "bootstrap_completed_at").await
}

pub async fn drop_dependent_views(pool: &PgPool) -> Result<()> {
    sqlx::raw_sql(
        "DROP MATERIALIZED VIEW IF EXISTS power_line_lowzoom;
         DROP MATERIALIZED VIEW IF EXISTS power_circuit_substation;
         DROP MATERIALIZED VIEW IF EXISTS power_circuit_geom;
         DO $$
         BEGIN
             IF EXISTS (
                 SELECT 1 FROM pg_class c
                 JOIN pg_namespace n ON n.oid = c.relnamespace
                 WHERE n.nspname = 'public'
                   AND c.relname = 'power_circuit_summary'
                   AND c.relkind = 'm'
             ) THEN
                 DROP MATERIALIZED VIEW power_circuit_summary;
             END IF;
         END
         $$;",
    )
    .execute(pool)
    .await
    .context("failed to drop dependent views before bootstrap")?;
    Ok(())
}

pub async fn mark_bootstrapped(pool: &PgPool) -> Result<()> {
    crate::meta::set_timestamp(pool, "bootstrap_completed_at").await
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

pub async fn refresh_lowzoom(pool: &PgPool) -> Result<()> {
    let circuit_summary_is_matview: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM pg_class c
             JOIN pg_namespace n ON n.oid = c.relnamespace
             WHERE n.nspname = 'public'
               AND c.relname = 'power_circuit_summary'
               AND c.relkind = 'm'
         )",
    )
    .fetch_one(pool)
    .await?;
    if circuit_summary_is_matview {
        sqlx::raw_sql("REFRESH MATERIALIZED VIEW CONCURRENTLY power_circuit_summary;")
            .execute(pool)
            .await
            .context("failed to refresh power_circuit_summary")?;
    }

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
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("sql");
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
                "04_history_tile_function.sql",
                "05_history_outbox.sql",
                "06_grid_outbox.sql"
            ]
        );
    }

    /// Count top-level SQL statements while ignoring semicolons inside single-quoted
    /// string literals and `--` line comments.
    fn count_sql_statements(sql: &str) -> usize {
        let bytes = sql.as_bytes();
        let mut i = 0;
        let mut in_single_quote = false;
        let mut has_token = false;
        let mut stmts = 0;

        while i < bytes.len() {
            if in_single_quote {
                if bytes[i] == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    in_single_quote = false;
                }
                i += 1;
                continue;
            }
            if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if bytes[i] == b'\'' {
                in_single_quote = true;
                has_token = true;
                i += 1;
                continue;
            }
            if bytes[i] == b';' {
                if has_token {
                    stmts += 1;
                    has_token = false;
                }
                i += 1;
                continue;
            }
            if !bytes[i].is_ascii_whitespace() {
                has_token = true;
            }
            i += 1;
        }
        if has_token {
            stmts += 1;
        }
        stmts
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
                let stmt_count = count_sql_statements(sql);
                assert_eq!(
                    stmt_count, 1,
                    "migration {} uses CONCURRENTLY and must contain a single SQL statement (Postgres wraps multi-statement simple queries in an implicit transaction)",
                    m.version
                );
            }
        }
    }
}
