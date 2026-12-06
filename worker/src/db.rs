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

pub async fn is_bootstrapped(client: &Client) -> Result<bool> {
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

    let completed: bool = client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM powermap_meta WHERE key = 'bootstrap_completed_at')",
            &[],
        )
        .await
        .context("failed to check bootstrap completion marker")?
        .get(0);
    Ok(completed)
}

pub async fn drop_dependent_views(client: &Client) -> Result<()> {
    client
        .batch_execute("DROP MATERIALIZED VIEW IF EXISTS power_line_lowzoom;")
        .await
        .context("failed to drop dependent views before bootstrap")?;
    Ok(())
}

pub async fn mark_bootstrapped(client: &Client) -> Result<()> {
    client
        .batch_execute(
            "CREATE TABLE IF NOT EXISTS powermap_meta (
                 key   text PRIMARY KEY,
                 value text NOT NULL
             );
             INSERT INTO powermap_meta (key, value)
             VALUES ('bootstrap_completed_at', now()::text)
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value;",
        )
        .await
        .context("failed to record bootstrap completion marker")?;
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

pub async fn replication_lag_seconds(client: &Client) -> Result<Option<i64>> {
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
            "SELECT GREATEST(0, EXTRACT(EPOCH FROM (now() - value::timestamptz))::bigint) \
             FROM osm2pgsql_properties \
             WHERE property = 'replication_timestamp'",
            &[],
        )
        .await?;

    Ok(row.map(|r| r.get::<_, i64>(0)))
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
