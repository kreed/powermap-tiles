use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use tokio::process::Command;
use tracing::{info, warn};

#[derive(Debug, Clone)]
pub struct Osm2pgsqlConfig {
    pub database_url: String,
    pub flex_lua_path: PathBuf,
    pub flatnodes_path: Option<PathBuf>,
    pub cache_mb: u32,
    pub processes: u32,
    pub max_diff_size_mb: u32,
}

impl Osm2pgsqlConfig {
    pub fn build_import_args(&self, pbf_path: &Path) -> Vec<String> {
        let mut args = vec![
            "--create".into(),
            "--slim".into(),
            "--output=flex".into(),
            format!("--style={}", self.flex_lua_path.display()),
            format!("--database={}", self.database_url),
            format!("--cache={}", self.cache_mb),
            format!("--number-processes={}", self.processes),
        ];
        if let Some(flatnodes) = &self.flatnodes_path {
            args.push(format!("--flat-nodes={}", flatnodes.display()));
        }
        args.push(pbf_path.display().to_string());
        args
    }

    pub fn build_replication_update_args(&self) -> Vec<String> {
        let mut args = vec![
            "update".into(),
            format!("--database={}", self.database_url),
            format!("--max-diff-size={}", self.max_diff_size_mb),
            "--".into(),
            "--slim".into(),
            "--output=flex".into(),
            format!("--style={}", self.flex_lua_path.display()),
            format!("--cache={}", self.cache_mb),
            format!("--number-processes={}", self.processes),
        ];
        if let Some(flatnodes) = &self.flatnodes_path {
            args.push(format!("--flat-nodes={}", flatnodes.display()));
        }
        args
    }
}

pub async fn download_pbf(url: &str, dest: &Path) -> Result<()> {
    info!(%url, dest = %dest.display(), "downloading OSM PBF");
    let status = Command::new("curl")
        .args(["-fsSL", "--retry", "5", "--retry-delay", "5", "-o"])
        .arg(dest)
        .arg(url)
        .status()
        .await
        .context("failed to spawn curl")?;

    if !status.success() {
        bail!("curl failed with exit status {status}");
    }
    Ok(())
}

pub async fn run_initial_import(cfg: &Osm2pgsqlConfig, pbf_path: &Path) -> Result<()> {
    let args = cfg.build_import_args(pbf_path);
    info!(pbf = %pbf_path.display(), "running initial osm2pgsql Flex import");
    let status = Command::new("osm2pgsql")
        .args(&args)
        .status()
        .await
        .context("failed to spawn osm2pgsql")?;

    if !status.success() {
        bail!("osm2pgsql initial import failed with exit status {status}");
    }
    Ok(())
}

const DEFAULT_REPLICATION_SERVER: &str = "https://planet.openstreetmap.org/replication/minute/";

pub async fn init_replication(cfg: &Osm2pgsqlConfig, pbf_path: Option<&Path>) -> Result<()> {
    info!("initializing osm2pgsql-replication metadata");

    if let Some(path) = pbf_path
        && path.exists()
    {
        let status = Command::new("osm2pgsql-replication")
            .args([
                "init",
                &format!("--database={}", cfg.database_url),
                &format!("--osm-file={}", path.display()),
            ])
            .status()
            .await
            .context("failed to spawn osm2pgsql-replication init")?;

        if status.success() {
            return Ok(());
        }
        warn!(
            %status,
            server = DEFAULT_REPLICATION_SERVER,
            "osm2pgsql-replication init with --osm-file failed; falling back to --server"
        );
    }

    let status = Command::new("osm2pgsql-replication")
        .args([
            "init",
            &format!("--database={}", cfg.database_url),
            &format!("--server={DEFAULT_REPLICATION_SERVER}"),
        ])
        .status()
        .await
        .context("failed to spawn osm2pgsql-replication init --server")?;

    if !status.success() {
        bail!("osm2pgsql-replication init --server failed with exit status {status}");
    }
    Ok(())
}

pub async fn run_replication_update(cfg: &Osm2pgsqlConfig) -> Result<()> {
    let args = cfg.build_replication_update_args();
    let status = Command::new("osm2pgsql-replication")
        .args(&args)
        .status()
        .await
        .context("failed to spawn osm2pgsql-replication update")?;

    if !status.success() {
        bail!("osm2pgsql-replication update failed with exit status {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_import_args_with_flatnodes() {
        let cfg = Osm2pgsqlConfig {
            database_url: "postgres://u:p@db/power".into(),
            flex_lua_path: PathBuf::from("/app/flex/power.lua"),
            flatnodes_path: Some(PathBuf::from("/flatnodes/nodes.bin")),
            cache_mb: 2048,
            processes: 4,
            max_diff_size_mb: 50,
        };
        let args = cfg.build_import_args(Path::new("/tmp/planet.osm.pbf"));
        assert!(args.contains(&"--output=flex".to_string()));
        assert!(args.contains(&"--flat-nodes=/flatnodes/nodes.bin".to_string()));
        assert_eq!(args.last().unwrap(), "/tmp/planet.osm.pbf");
    }

    #[test]
    fn builds_replication_args_without_flatnodes() {
        let cfg = Osm2pgsqlConfig {
            database_url: "postgres://u:p@db/power".into(),
            flex_lua_path: PathBuf::from("/app/flex/power.lua"),
            flatnodes_path: None,
            cache_mb: 512,
            processes: 2,
            max_diff_size_mb: 25,
        };
        let args = cfg.build_replication_update_args();
        assert_eq!(args[0], "update");
        assert!(args.contains(&"--max-diff-size=25".to_string()));
        assert!(!args.iter().any(|a| a.starts_with("--flat-nodes=")));
    }
}
