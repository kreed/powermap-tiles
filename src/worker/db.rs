use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use sqlx::migrate::{Migrate, Migrator};
use sqlx::pool::PoolConnection;
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Row};
use tracing::{info, warn};

// `ignore_missing` allows retiring superseded one-off data-backfill migrations
// (e.g. `0026_promote_40kv_minor_lines.sql`) without breaking databases that
// already recorded them in `_sqlx_migrations`.
static MIGRATOR: Migrator = {
    let mut m = sqlx::migrate!("./migrations");
    m.ignore_missing = true;
    m
};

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

/// Session-level PostgreSQL advisory lock guard tying the lock lifetime to an
/// acquired pooled connection.
pub struct SessionAdvisoryLock {
    conn: PoolConnection<sqlx::Postgres>,
    key: i64,
    label: &'static str,
}

impl SessionAdvisoryLock {
    /// Attempt a non-blocking acquire via `pg_try_advisory_lock`.
    pub async fn try_acquire(pool: &PgPool, key: i64, label: &'static str) -> Result<Option<Self>> {
        let mut conn = pool
            .acquire()
            .await
            .with_context(|| format!("acquiring connection for {label} advisory lock"))?;
        let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(key)
            .fetch_one(&mut *conn)
            .await
            .with_context(|| format!("acquiring {label} advisory lock"))?;
        if locked {
            Ok(Some(Self { conn, key, label }))
        } else {
            Ok(None)
        }
    }

    /// Blocking acquire via fast-path `pg_try_advisory_lock` followed by `pg_advisory_lock`.
    pub async fn acquire(pool: &PgPool, key: i64, label: &'static str) -> Result<Self> {
        let mut conn = pool
            .acquire()
            .await
            .with_context(|| format!("acquiring connection for {label} advisory lock"))?;
        let immediate: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(key)
            .fetch_one(&mut *conn)
            .await
            .with_context(|| format!("trying {label} advisory lock"))?;
        if !immediate {
            info!(
                lock = label,
                "waiting for active run to release advisory lock"
            );
            sqlx::query("SELECT pg_advisory_lock($1)")
                .bind(key)
                .execute(&mut *conn)
                .await
                .with_context(|| format!("waiting for {label} advisory lock"))?;
        }
        Ok(Self { conn, key, label })
    }

    pub fn conn_mut(&mut self) -> &mut PoolConnection<sqlx::Postgres> {
        &mut self.conn
    }

    /// Release the advisory lock explicitly, closing the connection if unlock
    /// fails so PostgreSQL releases it server-side.
    pub async fn release(mut self) {
        if let Err(err) = sqlx::query("SELECT pg_advisory_unlock($1)")
            .bind(self.key)
            .execute(&mut *self.conn)
            .await
        {
            warn!(
                %err,
                lock = self.label,
                "failed to release advisory lock; closing connection"
            );
            let _ = self.conn.close().await;
        }
    }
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
    sqlx::raw_sql("DROP MATERIALIZED VIEW IF EXISTS power_line_lowzoom;")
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

/// Stamp `_sqlx_migrations` at the current compiled `MIGRATOR` head for freshly
/// bootstrapped databases (whose live and history schemas are already built from
/// `flex/power.lua` and `sql/`) and verify via `MIGRATOR.run`.
pub async fn stamp_migrations_at_head(pool: &PgPool) -> Result<()> {
    ensure_postgis(pool).await?;
    crate::meta::ensure_table(pool).await?;

    let mut conn = pool
        .acquire()
        .await
        .context("acquiring connection for migration stamping")?;
    conn.lock()
        .await
        .context("locking database for migration stamping")?;

    let stamp_res: Result<()> = async {
        conn.ensure_migrations_table("_sqlx_migrations")
            .await
            .context("ensuring _sqlx_migrations table")?;
        for m in MIGRATOR.migrations.iter() {
            if m.migration_type.is_down_migration() {
                continue;
            }
            sqlx::query(
                "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
                 VALUES ($1, $2, true, $3, 0)
                 ON CONFLICT (version) DO NOTHING",
            )
            .bind(m.version)
            .bind(&*m.description)
            .bind(&*m.checksum)
            .execute(&mut *conn)
            .await
            .with_context(|| format!("stamping migration version {}", m.version))?;
        }
        Ok(())
    }
    .await;

    let unlock_res = conn.unlock().await;
    drop(conn);
    stamp_res?;
    unlock_res.context("unlocking database after migration stamping")?;

    MIGRATOR
        .run(pool)
        .await
        .context("verifying stamped sqlx migrations")?;
    info!(
        count = MIGRATOR.migrations.len(),
        "stamped database migrations at current head"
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

pub async fn apply_sql_file(pool: &PgPool, path: &Path) -> Result<()> {
    let t0 = Instant::now();
    info!(file = %path.display(), "applying SQL file");
    let sql =
        fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .with_context(|| format!("failed to execute {}", path.display()))?;
    info!(
        file = %path.display(),
        elapsed_ms = t0.elapsed().as_millis(),
        "applied SQL file"
    );
    Ok(())
}

pub async fn apply_sql_dir(pool: &PgPool, sql_dir: &Path) -> Result<()> {
    for path in list_sql_files(sql_dir)? {
        apply_sql_file(pool, &path).await?;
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
                let stmt_count = super::super::reconcile::split_sql_statements(sql).len();
                assert_eq!(
                    stmt_count, 1,
                    "migration {} uses CONCURRENTLY and must contain a single SQL statement (Postgres wraps multi-statement simple queries in an implicit transaction)",
                    m.version
                );
            }
        }
    }
}
