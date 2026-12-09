use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use tokio::process::Command;
use tracing::{info, warn};

const MIB: u64 = 1024 * 1024;

/// Return available unprivileged bytes on the filesystem backing `path`
/// (walking up to the nearest existing ancestor if `path` does not exist yet).
/// On ZFS/CSI PVCs this reflects `min(dataset quota free, pool free)`.
pub fn available_bytes(path: &Path) -> Result<(PathBuf, u64)> {
    let mut cur = path;
    while !cur.exists() {
        cur = cur.parent().with_context(|| {
            format!(
                "no existing ancestor directory found for {}",
                path.display()
            )
        })?;
    }

    let c_path = CString::new(cur.as_os_str().as_bytes())
        .with_context(|| format!("path contains interior NUL byte: {}", cur.display()))?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        bail!("statvfs({}) failed: {err}", cur.display());
    }

    let block_size = if stat.f_frsize > 0 {
        stat.f_frsize as u64
    } else {
        stat.f_bsize as u64
    };
    let avail = (stat.f_bavail as u64).saturating_mul(block_size);
    Ok((cur.to_path_buf(), avail))
}

/// Fail-closed pre-flight check ensuring `path`'s filesystem has at least
/// `min_free_mb` MiB available before invoking `osm2pgsql`.
pub fn ensure_disk_headroom(label: &str, path: &Path, min_free_mb: u64) -> Result<u64> {
    let (resolved, avail) = available_bytes(path)?;
    let min_bytes = min_free_mb.saturating_mul(MIB);
    if min_free_mb > 0 && avail < min_bytes {
        let avail_mb = avail / MIB;
        bail!(
            "{label} filesystem ({}) has only {avail_mb} MiB available, below required \
             {min_free_mb} MiB headroom; refusing to run osm2pgsql to prevent silent \
             flatnodes/diff corruption",
            resolved.display()
        );
    }
    Ok(avail)
}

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

pub const MINUTE_REPLICATION_SERVER: &str = "https://planet.openstreetmap.org/replication/minute/";
pub const HOUR_REPLICATION_SERVER: &str = "https://planet.openstreetmap.org/replication/hour/";
pub const HOUR_CATCHUP_THRESHOLD_SECS: i64 = 2 * 3600;

/// Decide whether to switch between OSM's hourly and minutely replication
/// feeds based on current backlog lag. Leaves non-standard servers untouched.
pub fn desired_replication_server(
    current_base_url: &str,
    lag_seconds: i64,
) -> Option<&'static str> {
    let normalized = current_base_url.trim_end_matches('/');
    let minute = MINUTE_REPLICATION_SERVER.trim_end_matches('/');
    let hour = HOUR_REPLICATION_SERVER.trim_end_matches('/');

    if normalized == minute && lag_seconds >= HOUR_CATCHUP_THRESHOLD_SECS {
        Some(HOUR_REPLICATION_SERVER)
    } else if normalized == hour && lag_seconds < HOUR_CATCHUP_THRESHOLD_SECS {
        Some(MINUTE_REPLICATION_SERVER)
    } else {
        None
    }
}

pub async fn switch_replication_server(
    cfg: &Osm2pgsqlConfig,
    server: &str,
    start_at: &str,
) -> Result<()> {
    info!(%server, %start_at, "switching osm2pgsql-replication server");
    let status = Command::new("osm2pgsql-replication")
        .args([
            "init",
            &format!("--database={}", cfg.database_url),
            &format!("--server={server}"),
            &format!("--start-at={start_at}"),
        ])
        .status()
        .await
        .context("failed to spawn osm2pgsql-replication init for server switch")?;

    if !status.success() {
        bail!("osm2pgsql-replication init --server={server} failed with exit status {status}");
    }
    Ok(())
}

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
            server = MINUTE_REPLICATION_SERVER,
            "osm2pgsql-replication init with --osm-file failed; falling back to --server"
        );
    }

    let status = Command::new("osm2pgsql-replication")
        .args([
            "init",
            &format!("--database={}", cfg.database_url),
            &format!("--server={MINUTE_REPLICATION_SERVER}"),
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

    #[test]
    fn switches_between_minute_and_hour_servers_based_on_lag() {
        assert_eq!(
            desired_replication_server(MINUTE_REPLICATION_SERVER, 3 * 3600),
            Some(HOUR_REPLICATION_SERVER)
        );
        assert_eq!(
            desired_replication_server(
                "https://planet.openstreetmap.org/replication/minute",
                2 * 3600
            ),
            Some(HOUR_REPLICATION_SERVER)
        );
        assert_eq!(
            desired_replication_server(MINUTE_REPLICATION_SERVER, 3600),
            None
        );
        assert_eq!(
            desired_replication_server(HOUR_REPLICATION_SERVER, 3600),
            Some(MINUTE_REPLICATION_SERVER)
        );
        assert_eq!(
            desired_replication_server(HOUR_REPLICATION_SERVER, 3 * 3600),
            None
        );
        assert_eq!(
            desired_replication_server(
                "https://download.geofabrik.de/europe/luxembourg-updates/",
                10 * 3600
            ),
            None
        );
    }

    #[test]
    fn disk_headroom_walks_ancestors_and_fails_closed() {
        let missing_child = Path::new("/tmp/powermap-nonexistent-dir/nodes.bin");
        let (resolved, avail) = available_bytes(missing_child).expect("statvfs on /tmp ancestor");
        assert!(resolved.exists());
        assert!(avail > 0);

        ensure_disk_headroom("test-zero", missing_child, 0).expect("0 MiB threshold passes");
        ensure_disk_headroom("test-small", missing_child, 1).expect("1 MiB threshold passes");

        let err = ensure_disk_headroom("flatnodes", missing_child, u64::MAX / MIB)
            .expect_err("impossible threshold must fail closed");
        let msg = err.to_string();
        assert!(
            msg.contains("refusing to run osm2pgsql"),
            "unexpected error: {msg}"
        );
    }
}
