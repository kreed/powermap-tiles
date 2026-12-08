use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use tokio_postgres::{Client, NoTls};
use tracing::{info, warn};

pub async fn connect_with_retry(database_url: &str, max_attempts: u32) -> Result<Client> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        match tokio_postgres::connect(database_url, NoTls).await {
            Ok((client, connection)) => {
                tokio::spawn(async move {
                    if let Err(err) = connection.await {
                        warn!(%err, "postgres connection terminated");
                    }
                });
                return Ok(client);
            }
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

pub async fn ensure_postgis(client: &Client) -> Result<()> {
    client
        .batch_execute("CREATE EXTENSION IF NOT EXISTS postgis;")
        .await
        .context("failed to ensure postgis extension")?;
    Ok(())
}

async fn has_meta_key(client: &Client, key: &str) -> Result<bool> {
    let has_meta: bool = client
        .query_one(
            "SELECT to_regclass('public.powermap_meta') IS NOT NULL",
            &[],
        )
        .await
        .context("failed to check powermap_meta table")?
        .get(0);
    if !has_meta {
        return Ok(false);
    }

    let exists: bool = client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM powermap_meta WHERE key = $1)",
            &[&key],
        )
        .await
        .with_context(|| format!("failed to check powermap_meta key {key}"))?
        .get(0);
    Ok(exists)
}

async fn set_meta_timestamp(client: &Client, key: &str) -> Result<()> {
    client
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS powermap_meta (
                 key   text PRIMARY KEY,
                 value text NOT NULL
             );",
        )
        .await
        .context("failed to ensure powermap_meta table")?;
    client
        .execute(
            "INSERT INTO powermap_meta (key, value)
             VALUES ($1, now()::text)
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
            &[&key],
        )
        .await
        .with_context(|| format!("failed to record powermap_meta key {key}"))?;
    Ok(())
}

pub async fn is_import_completed(client: &Client) -> Result<bool> {
    has_meta_key(client, "import_completed_at").await
}

pub async fn mark_import_completed(client: &Client) -> Result<()> {
    set_meta_timestamp(client, "import_completed_at").await
}

pub async fn is_bootstrapped(client: &Client) -> Result<bool> {
    has_meta_key(client, "bootstrap_completed_at").await
}

pub async fn drop_dependent_views(client: &Client) -> Result<()> {
    client
        .batch_execute("DROP MATERIALIZED VIEW IF EXISTS power_line_lowzoom;")
        .await
        .context("failed to drop dependent views before bootstrap")?;
    Ok(())
}

pub async fn mark_bootstrapped(client: &Client) -> Result<()> {
    set_meta_timestamp(client, "bootstrap_completed_at").await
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

pub async fn apply_sql_dir(client: &Client, sql_dir: &Path) -> Result<()> {
    let files = list_sql_files(sql_dir)?;
    for path in files {
        info!(file = %path.display(), "applying SQL file");
        let sql = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        client
            .batch_execute(&sql)
            .await
            .with_context(|| format!("failed to execute {}", path.display()))?;
    }
    Ok(())
}

pub async fn refresh_lowzoom(client: &Client) -> Result<()> {
    client
        .batch_execute("REFRESH MATERIALIZED VIEW CONCURRENTLY power_line_lowzoom;")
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

pub async fn replication_state(client: &Client) -> Result<Option<ReplicationState>> {
    let exists: bool = client
        .query_one(
            "SELECT to_regclass('public.osm2pgsql_properties') IS NOT NULL",
            &[],
        )
        .await?
        .get(0);
    if !exists {
        return Ok(None);
    }

    let row = client
        .query_opt(
            "SELECT \
                 u.value AS base_url, \
                 t.value AS ts, \
                 GREATEST(0, EXTRACT(EPOCH FROM (now() - t.value::timestamptz))::bigint) AS lag_secs \
             FROM osm2pgsql_properties u \
             JOIN osm2pgsql_properties t ON t.property = 'replication_timestamp' \
             WHERE u.property = 'replication_base_url'",
            &[],
        )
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
            vec!["01_indexes.sql", "02_lowzoom.sql", "03_tile_function.sql"]
        );
    }
}
