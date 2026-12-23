use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{Context, Result, bail};
use sqlx::PgPool;
use sqlx::pool::PoolConnection;
use tokio::process::Command;
use tracing::{info, warn};

const MIB: u64 = 1024 * 1024;

/// Session-level Postgres advisory lock key ("PMOSM2PG" in ASCII) serializing
/// `osm2pgsql` / `osm2pgsql-replication` runs so concurrent `backfill` and
/// minutely replication cycles never write to flatnodes or slim tables at once.
pub const OSM2PGSQL_ADVISORY_LOCK_KEY: i64 = 0x504D_4F53_4D32_5047;

/// Non-blocking acquire of the shared `osm2pgsql` advisory lock (used by the
/// periodic replication loop so a running backfill causes a clean skip).
pub async fn try_acquire_osm2pgsql_lock(
    pool: &PgPool,
) -> Result<Option<PoolConnection<sqlx::Postgres>>> {
    let mut conn = pool
        .acquire()
        .await
        .context("acquiring connection for osm2pgsql advisory lock")?;
    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(OSM2PGSQL_ADVISORY_LOCK_KEY)
        .fetch_one(&mut *conn)
        .await
        .context("acquiring osm2pgsql advisory lock")?;
    if locked { Ok(Some(conn)) } else { Ok(None) }
}

/// Blocking acquire of the shared `osm2pgsql` advisory lock (used by `backfill`
/// to wait politely for any in-flight minutely replication cycle to finish).
pub async fn acquire_osm2pgsql_lock(pool: &PgPool) -> Result<PoolConnection<sqlx::Postgres>> {
    let mut conn = pool
        .acquire()
        .await
        .context("acquiring connection for osm2pgsql advisory lock")?;
    let immediate: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(OSM2PGSQL_ADVISORY_LOCK_KEY)
        .fetch_one(&mut *conn)
        .await
        .context("trying osm2pgsql advisory lock")?;
    if !immediate {
        info!("waiting for active osm2pgsql/replication run to release advisory lock");
        sqlx::query("SELECT pg_advisory_lock($1)")
            .bind(OSM2PGSQL_ADVISORY_LOCK_KEY)
            .execute(&mut *conn)
            .await
            .context("waiting for osm2pgsql advisory lock")?;
    }
    Ok(conn)
}

/// Explicitly release the shared `osm2pgsql` advisory lock, closing the
/// connection if the unlock fails so PostgreSQL releases it server-side.
pub async fn release_osm2pgsql_lock(mut conn: PoolConnection<sqlx::Postgres>) {
    if let Err(err) = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(OSM2PGSQL_ADVISORY_LOCK_KEY)
        .execute(&mut *conn)
        .await
    {
        warn!(%err, "failed to release osm2pgsql advisory lock; closing connection");
        let _ = conn.close().await;
    }
}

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

    let avail = fs4::available_space(cur)
        .with_context(|| format!("failed to query available disk space for {}", cur.display()))?;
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
    fn build_base_args(&self, mode_flag: &str) -> Vec<String> {
        let mut args = vec![
            mode_flag.into(),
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
        args
    }

    pub fn build_import_args(&self, pbf_path: &Path) -> Vec<String> {
        let mut args = self.build_base_args("--create");
        args.push(pbf_path.display().to_string());
        args
    }

    pub fn build_stdin_pbf_import_args(&self) -> Vec<String> {
        let mut args = self.build_base_args("--create");
        args.push("--input-reader=pbf".into());
        args.push("-".into());
        args
    }

    pub fn build_append_args(&self, osc_path: &Path) -> Vec<String> {
        let mut args = self.build_base_args("--append");
        args.push(osc_path.display().to_string());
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
    let part = dest.with_extension("part");
    let _ = tokio::fs::remove_file(&part).await;
    info!(%url, dest = %dest.display(), "downloading OSM PBF");
    let status = Command::new("curl")
        .args(["-fsSL", "--retry", "5", "--retry-delay", "5", "-o"])
        .arg(&part)
        .arg(url)
        .status()
        .await
        .context("failed to spawn curl")?;

    if !status.success() {
        let _ = tokio::fs::remove_file(&part).await;
        bail!("curl failed with exit status {status}");
    }
    tokio::fs::rename(&part, dest)
        .await
        .with_context(|| format!("failed to finalize download {}", dest.display()))?;
    Ok(())
}

pub fn is_history_filename(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".osh")
        || lower.ends_with(".osh.pbf")
        || lower.ends_with(".osh.xml")
        || lower.ends_with(".osh.bz2")
        || lower.ends_with(".osh.gz")
}

/// Detect whether `path` is an OSM full-history file (`.osh` / `history-latest.osm.pbf`).
/// Checks both `.osh*` filename conventions and PBF `header.with_history` via `osmium fileinfo`.
pub async fn is_history_osm_file(path: &Path) -> Result<bool> {
    if is_history_filename(path) {
        return Ok(true);
    }
    let output = Command::new("osmium")
        .args(["fileinfo", "-g", "header.with_history"])
        .arg(path)
        .output()
        .await
        .context("failed to spawn osmium fileinfo")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "osmium fileinfo failed on {} with {}: {}",
            path.display(),
            output.status,
            stderr.trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim() == "yes")
}

async fn read_osm_header_option(path: &Path, key: &str) -> Option<String> {
    let output = Command::new("osmium")
        .args(["fileinfo", "-g", &format!("header.option.{key}")])
        .arg(path)
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let val = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if val.is_empty() { None } else { Some(val) }
}

pub async fn read_osm_timestamp(path: &Path) -> Option<String> {
    if let Some(ts) = read_osm_header_option(path, "osmosis_replication_timestamp").await {
        return Some(ts);
    }
    read_osm_header_option(path, "timestamp").await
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

/// Stream the current snapshot from a full-history `.osh.pbf` into `osm2pgsql --create`
/// via `osmium time-filter -f pbf,pbf_compression=none ... -o - | osm2pgsql --input-reader=pbf -`.
/// Avoids materializing a second ~85 GB planet snapshot on disk.
pub async fn run_initial_import_from_history(
    cfg: &Osm2pgsqlConfig,
    history_pbf: &Path,
) -> Result<()> {
    let timestamp = read_osm_timestamp(history_pbf).await;
    let args = cfg.build_stdin_pbf_import_args();
    let history_path = history_pbf.to_path_buf();
    info!(
        pbf = %history_path.display(),
        timestamp = timestamp.as_deref().unwrap_or("none"),
        "running initial osm2pgsql Flex import streamed from full-history PBF via osmium time-filter"
    );

    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut osmium = std::process::Command::new("osmium");
        osmium.args([
            "time-filter",
            "--no-progress",
            "-f",
            "pbf,pbf_compression=none",
        ]);
        if let Some(ts) = &timestamp {
            osmium.arg(format!(
                "--output-header=osmosis_replication_timestamp={ts}"
            ));
            osmium.arg(format!("--output-header=timestamp={ts}"));
        }
        osmium
            .arg(&history_path)
            .args(["-o", "-"])
            .stdout(Stdio::piped());

        let mut osmium_child = osmium
            .spawn()
            .context("failed to spawn osmium time-filter")?;
        let pipe = osmium_child
            .stdout
            .take()
            .context("osmium time-filter stdout pipe missing")?;

        let mut osm2pgsql_child = std::process::Command::new("osm2pgsql")
            .args(&args)
            .stdin(Stdio::from(pipe))
            .spawn()
            .context("failed to spawn osm2pgsql")?;

        let osm2pgsql_status = osm2pgsql_child
            .wait()
            .context("failed waiting for osm2pgsql")?;
        let osmium_status = osmium_child
            .wait()
            .context("failed waiting for osmium time-filter")?;

        if !osm2pgsql_status.success() {
            bail!(
                "osm2pgsql initial import failed with exit status {osm2pgsql_status} \
                 (osmium time-filter: {osmium_status})"
            );
        }
        if !osmium_status.success() {
            bail!("osmium time-filter failed with exit status {osmium_status}");
        }
        Ok(())
    })
    .await
    .context("streaming history import task panicked")??;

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

pub async fn run_append(cfg: &Osm2pgsqlConfig, osc_path: &Path) -> Result<()> {
    let args = cfg.build_append_args(osc_path);
    info!(osc = %osc_path.display(), "running osm2pgsql --append Flex backfill");
    let status = Command::new("osm2pgsql")
        .args(&args)
        .status()
        .await
        .context("failed to spawn osm2pgsql --append")?;

    if !status.success() {
        bail!("osm2pgsql --append failed with exit status {status}");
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

        let stdin_args = cfg.build_stdin_pbf_import_args();
        assert!(stdin_args.contains(&"--input-reader=pbf".to_string()));
        assert_eq!(stdin_args.last().unwrap(), "-");

        let append_args = cfg.build_append_args(Path::new("/tmp/backfill.osc"));
        assert_eq!(append_args[0], "--append");
        assert!(append_args.contains(&"--slim".to_string()));
        assert!(append_args.contains(&"--output=flex".to_string()));
        assert!(append_args.contains(&"--flat-nodes=/flatnodes/nodes.bin".to_string()));
        assert_eq!(append_args.last().unwrap(), "/tmp/backfill.osc");
    }

    #[test]
    fn detects_osh_history_filenames() {
        assert!(is_history_filename(Path::new("/tmp/foo.osh")));
        assert!(is_history_filename(Path::new("/tmp/foo.osh.pbf")));
        assert!(is_history_filename(Path::new("/tmp/FOO.OSH.XML")));
        assert!(!is_history_filename(Path::new(
            "/tmp/planet-latest.osm.pbf"
        )));
        assert!(!is_history_filename(Path::new("/tmp/synthetic.osm")));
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
