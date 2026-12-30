pub mod backfill;
pub(crate) mod db;
pub mod grid;
mod metrics;
pub mod query;
pub(crate) mod replication;
pub mod status;

pub use grid::{circuits, delta, seams};

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use sqlx::PgPool;
use tracing::{error, info, warn};

use self::metrics::Metrics;
use self::replication::Osm2pgsqlConfig;
use crate::history::extract::ExtractOpts;
use crate::history::pipeline::{self as history_pipeline, BuildOpts, DEFAULT_HISTORY_PBF_URL};
use crate::history::sync as history_sync;

#[derive(Parser, Debug)]
#[command(name = "powermap-worker", version, about)]
pub struct Cli {
    #[command(flatten)]
    pub args: CliArgs,
}

#[derive(Args, Debug)]
pub struct CliArgs {
    /// PostgreSQL connection URI (required for all commands except `history extract` and `ctl backfill --dry-run`)
    #[arg(long, global = true, env = "DATABASE_URL")]
    pub database_url: Option<String>,

    /// Path to osm2pgsql Flex Lua script
    #[arg(long, env = "FLEX_LUA_PATH", default_value = "/app/flex/power.lua")]
    pub flex_lua_path: PathBuf,

    /// Directory containing idempotent SQL scripts (00_*.sql, 01_*.sql, ..., history/*.sql)
    #[arg(long, global = true, env = "SQL_DIR", default_value = "/app/sql")]
    pub sql_dir: PathBuf,

    #[command(subcommand)]
    pub command: Command,
}

/// Shared osm2pgsql workspace, flatnodes, parallelism, and disk-headroom flags.
#[derive(Args, Debug, Clone)]
pub struct Osm2pgsqlArgs {
    /// Scratch directory for temporary PBF downloads / .osc changefiles
    #[arg(long, env = "WORK_DIR", default_value = "/tmp/powermap")]
    pub work_dir: PathBuf,

    /// Optional osm2pgsql --flat-nodes file path (recommended for planet imports)
    #[arg(long, env = "FLATNODES_PATH")]
    pub flatnodes_path: Option<PathBuf>,

    /// osm2pgsql worker processes
    #[arg(long, env = "OSM2PGSQL_PROCESSES", default_value_t = 4)]
    pub processes: u32,

    /// Minimum free space (MiB) required on the flatnodes filesystem before running osm2pgsql
    #[arg(long, env = "MIN_FLATNODES_FREE_MB", default_value_t = 4096)]
    pub min_flatnodes_free_mb: u64,

    /// Minimum free space (MiB) required on the scratch/temp filesystem before running osm2pgsql
    #[arg(long, env = "MIN_SCRATCH_FREE_MB", default_value_t = 2048)]
    pub min_scratch_free_mb: u64,
}

impl Osm2pgsqlArgs {
    fn to_config(
        &self,
        database_url: String,
        flex_lua_path: PathBuf,
        cache_mb: u32,
        max_diff_size_mb: u32,
    ) -> Osm2pgsqlConfig {
        Osm2pgsqlConfig {
            database_url,
            flex_lua_path,
            flatnodes_path: self.flatnodes_path.clone(),
            cache_mb,
            processes: self.processes,
            max_diff_size_mb,
        }
    }

    fn check_disk_headroom(&self) -> Result<()> {
        replication::check_osm2pgsql_disk_headroom(
            self.flatnodes_path.as_deref(),
            &self.work_dir,
            self.min_flatnodes_free_mb,
            self.min_scratch_free_mb,
        )
    }
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Run bootstrap (if needed), apply SQL, and enter the minutely replication loop
    Run {
        /// URL to download initial .osm.pbf (or full-history .osh.pbf) if database is empty and --pbf-path is not set
        #[arg(long, env = "PBF_URL", default_value = DEFAULT_HISTORY_PBF_URL)]
        pbf_url: String,

        /// Local .osm.pbf path to use for initial bootstrap (skips download)
        #[arg(long, env = "PBF_PATH")]
        pbf_path: Option<PathBuf>,

        #[command(flatten)]
        osm: Osm2pgsqlArgs,

        /// osm2pgsql RAM cache in MB
        #[arg(long, env = "OSM2PGSQL_CACHE_MB", default_value_t = 2048)]
        cache_mb: u32,

        /// Max diff size in MB per replication cycle
        #[arg(long, env = "MAX_DIFF_SIZE_MB", default_value_t = 500)]
        max_diff_size_mb: u32,

        /// Interval between replication cycles in seconds (0 = bootstrap once and exit)
        #[arg(long, env = "REPLICATION_INTERVAL_SECS", default_value_t = 60)]
        replication_interval_secs: u64,

        /// Interval between low-zoom materialized view refreshes in seconds
        #[arg(long, env = "LOWZOOM_REFRESH_INTERVAL_SECS", default_value_t = 900)]
        lowzoom_refresh_interval_secs: u64,

        /// Interval between full synchronous grid reconciliation passes in seconds (0 = disabled)
        #[arg(long, env = "GRID_REFRESH_INTERVAL_SECS", default_value_t = 21600)]
        grid_refresh_interval_secs: u64,

        /// Interval between continuous history outbox sync passes in seconds (0 = disabled)
        #[arg(long, env = "HISTORY_SYNC_INTERVAL_SECS", default_value_t = 300)]
        history_sync_interval_secs: u64,

        /// Interval between power_line_history_lowzoom refreshes in seconds (0 = disabled)
        #[arg(
            long,
            env = "HISTORY_LOWZOOM_REFRESH_INTERVAL_SECS",
            default_value_t = 21600
        )]
        history_lowzoom_refresh_interval_secs: u64,

        /// Skip replication init & loop (useful for CI/local one-shot imports)
        #[arg(long, env = "DISABLE_REPLICATION", default_value_t = false)]
        disable_replication: bool,

        /// Bind address for /healthz, /readyz, and /metrics
        #[arg(long, env = "METRICS_ADDR", default_value = "0.0.0.0:9101")]
        metrics_addr: SocketAddr,
    },
    /// Operational maintenance and diagnostics (`status`, `query`, `backfill`, `compute-grids`, `refresh-lowzoom`, `sync-history`, `cluster-history`, `trace-seams`)
    Ctl(CtlArgs),
    /// OSM full-history (.osh.pbf) ETL subcommands (`build`, `extract`, `load`)
    History(crate::history::CliArgs),
}

#[derive(Args, Debug)]
pub struct CtlArgs {
    #[command(subcommand)]
    pub command: CtlCommand,
}

#[derive(Subcommand, Debug)]
pub enum CtlCommand {
    /// Print read-only worker/database status (replication lag, outboxes, grids, table sizes)
    Status,
    /// Execute a single read-only SQL query inside a PostgreSQL READ ONLY transaction
    Query {
        /// SQL query to execute (reads from stdin if omitted or "-")
        sql: Option<String>,
        /// Statement timeout in seconds (0 = no timeout)
        #[arg(long, default_value_t = 30)]
        timeout_secs: u64,
        /// Maximum number of rows to print (0 = unlimited)
        #[arg(long, default_value_t = 1000)]
        max_rows: usize,
        /// Output format: table, tsv, or json
        #[arg(long, value_enum, default_value_t = query::OutputFormat::Table)]
        format: query::OutputFormat,
    },
    /// Refresh low-zoom materialized view(s) concurrently
    RefreshLowzoom {
        /// Also refresh history low-zoom views (`power_line_history_lowzoom`, `power_point_history_lowzoom`) concurrently
        #[arg(long, default_value_t = false)]
        history: bool,
    },
    /// Compute synchronous AC grid membership and refresh low-zoom tiles
    ComputeGrids,
    /// Run a real-time Stage 1 circuit delta pass (and fast Stage 2 if topology changed)
    SolveDelta,
    /// Drain the continuous history outbox (or reconcile live vs open history rows)
    SyncHistory {
        /// Enqueue all differences between live tables and open history rows before draining
        #[arg(long, default_value_t = false)]
        reconcile: bool,
        /// Refresh history low-zoom materialized views concurrently after syncing
        #[arg(long, default_value_t = false)]
        refresh_lowzoom: bool,
        /// Maximum dirty feature keys processed per transaction batch
        #[arg(long, default_value_t = history_sync::DEFAULT_SYNC_BATCH_SIZE)]
        batch_size: i64,
    },
    /// Spatially CLUSTER history table(s) on their GiST geometry index and ANALYZE
    ClusterHistory {
        /// Which history table(s) to cluster: all, lines, points, or polygons
        #[arg(long, value_enum, default_value_t = history_sync::HistoryClusterTarget::All)]
        table: history_sync::HistoryClusterTarget,
    },
    /// Find exact minimum-cut OSM ways/nodes/substations bridging colliding grid anchors
    TraceSeams {
        /// Optional first curated grid seed ID (e.g. ERCOT)
        #[arg(long, conflicts_with = "coord_a")]
        seed_a: Option<String>,
        /// Optional second curated grid seed ID (e.g. Eastern)
        #[arg(long, conflicts_with = "coord_b")]
        seed_b: Option<String>,
        /// Optional first custom anchor coordinate as "lat,lon" (e.g. "39.74,-104.99")
        #[arg(long, allow_hyphen_values = true, conflicts_with = "seed_a")]
        coord_a: Option<String>,
        /// Optional second custom anchor coordinate as "lat,lon" (e.g. "37.69,-97.34")
        #[arg(long, allow_hyphen_values = true, conflicts_with = "seed_b")]
        coord_b: Option<String>,
        /// Search radius (km) around custom --coord-a / --coord-b anchors
        #[arg(long, default_value_t = 80.0)]
        radius_km: f64,
        /// Maximum cut size to search before reporting broadly meshed
        #[arg(long, default_value_t = 25)]
        max_cut: usize,
    },
    /// Backfill or reprocess specific OSM features through flex/power.lua via osm2pgsql --append
    Backfill {
        /// OSM tag filter (`key` or `key=value`, repeatable; uses Overpass unless --file is set)
        #[arg(long = "tag")]
        tags: Vec<String>,

        /// Raw Overpass QL query or statement (e.g. 'nwr["power"="compensator"];' or 'way(123);')
        #[arg(long)]
        overpass: Option<String>,

        /// Local .osm, .osc, or .osm.pbf file to reprocess (optionally filtered with --tag)
        #[arg(long)]
        file: Option<PathBuf>,

        /// Bounding box for Overpass queries as "south,west,north,east"
        #[arg(long, allow_hyphen_values = true)]
        bbox: Option<String>,

        /// Disable automatic construction:power / disused:power lifecycle expansion for --tag power=...
        #[arg(long, default_value_t = false)]
        exact_tags: bool,

        /// Overpass API interpreter URL
        #[arg(
            long,
            env = "OVERPASS_URL",
            default_value = backfill::DEFAULT_OVERPASS_URL
        )]
        overpass_url: String,

        /// Overpass query timeout in seconds
        #[arg(long, default_value_t = backfill::DEFAULT_OVERPASS_TIMEOUT_SECS)]
        overpass_timeout_secs: u32,

        #[command(flatten)]
        osm: Osm2pgsqlArgs,

        /// osm2pgsql RAM cache in MB for --append
        #[arg(long, default_value_t = 512)]
        cache_mb: u32,

        /// Fetch/convert elements and print counts without modifying the database
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
}

fn require_database_url(database_url: Option<&str>) -> Result<&str> {
    database_url.context("--database-url / DATABASE_URL is required for this command")
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

async fn execute_worker_grid_pass(
    client: &PgPool,
    metrics: &Metrics,
    grid_tick: &mut tokio::time::Interval,
) {
    match grid::try_compute_and_store_grids(client).await {
        Ok(Some(summary)) => {
            metrics.grid_refresh_total.fetch_add(1, Ordering::Relaxed);
            metrics
                .grid_refresh_duration_ms
                .store(summary.elapsed_ms, Ordering::Relaxed);
            metrics
                .grid_seed_collisions
                .store(summary.collisions as u64, Ordering::Relaxed);
            grid_tick.reset();
            if let Ok(remaining) = delta::pending_dirty_count(client).await {
                metrics.grid_dirty_count.store(remaining, Ordering::Relaxed);
            }
            if let Err(err) = db::refresh_lowzoom(client).await {
                warn!(
                    err = format!("{err:#}"),
                    "lowzoom refresh after grid pass failed"
                );
            }
        }
        Ok(None) => {}
        Err(err) => {
            warn!(
                err = format!("{err:#}"),
                "synchronous grid pass failed; will retry on next tick"
            );
        }
    }
}

async fn execute_worker_delta_pass(
    client: &PgPool,
    metrics: &Metrics,
    grid_tick: &mut tokio::time::Interval,
) {
    match delta::try_run_delta_circuit_pass(client).await {
        Ok(delta::DeltaCircuitOutcome::NothingDirty | delta::DeltaCircuitOutcome::Locked) => {}
        Ok(delta::DeltaCircuitOutcome::NeedsFullSolve { reason }) => {
            info!(reason, "Stage 1 delta deferred to full two-stage grid pass");
            execute_worker_grid_pass(client, metrics, grid_tick).await;
        }
        Ok(delta::DeltaCircuitOutcome::Applied(summary)) => {
            metrics
                .circuit_delta_runs_total
                .fetch_add(1, Ordering::Relaxed);
            metrics
                .circuit_delta_duration_ms
                .store(summary.elapsed_ms, Ordering::Relaxed);
            if let Ok(remaining) = delta::pending_dirty_count(client).await {
                metrics.grid_dirty_count.store(remaining, Ordering::Relaxed);
            }
            if summary.topology_changed {
                match delta::try_run_fast_stage2_solve(client).await {
                    Ok(Some(s2)) => {
                        metrics
                            .grid_fast_stage2_runs_total
                            .fetch_add(1, Ordering::Relaxed);
                        metrics
                            .grid_fast_stage2_duration_ms
                            .store(s2.elapsed_ms, Ordering::Relaxed);
                        metrics
                            .grid_seed_collisions
                            .store(s2.collisions as u64, Ordering::Relaxed);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        warn!(
                            err = format!("{err:#}"),
                            "fast Stage 2 solve after circuit delta failed; full pass will reconcile"
                        );
                    }
                }
            }
        }
        Err(err) => {
            warn!(
                err = format!("{err:#}"),
                "Stage 1 circuit delta pass failed; will retry or reconcile on full pass"
            );
        }
    }
}

async fn maybe_switch_replication_server(
    client: &PgPool,
    osm_cfg: &Osm2pgsqlConfig,
    metrics: &Metrics,
    phase: &str,
) -> Option<bool> {
    let state = db::replication_state(client).await.ok()??;
    metrics
        .replication_lag_seconds
        .store(state.lag_seconds, Ordering::Relaxed);
    if let Some(target_server) =
        replication::desired_replication_server(&state.base_url, state.lag_seconds)
        && let Err(err) =
            replication::switch_replication_server(osm_cfg, target_server, &state.timestamp).await
    {
        warn!(%err, %target_server, phase, "failed to switch replication server; continuing with current server");
    }
    Some(state.lag_seconds < replication::HOUR_CATCHUP_THRESHOLD_SECS)
}

#[allow(clippy::too_many_arguments)]
async fn run_bootstrap(
    client: &PgPool,
    db_url: &str,
    sql_dir: &Path,
    osm_cfg: &Osm2pgsqlConfig,
    osm: &Osm2pgsqlArgs,
    pbf_url: &str,
    pbf_path: Option<PathBuf>,
    disable_replication: bool,
) -> Result<()> {
    if db::is_bootstrapped(client).await? {
        info!("completed bootstrap marker detected; skipping bootstrap");
        db::apply_migrations(client).await?;
        db::apply_sql_dir(client, sql_dir).await?;
        return Ok(());
    }

    let filtered_osh = osm.work_dir.join("power-history.osh.pbf");
    let (effective_pbf, should_delete) = if !db::is_import_completed(client).await? {
        info!("database not bootstrapped; starting initial bootstrap");
        osm.check_disk_headroom()?;
        db::drop_dependent_views(client).await?;
        let (pbf, del) = match pbf_path {
            Some(path) => (path, false),
            None => {
                tokio::fs::create_dir_all(&osm.work_dir).await?;
                let dest = osm.work_dir.join("bootstrap.osm.pbf");
                if dest.exists() {
                    info!(path = %dest.display(), "reusing previously downloaded bootstrap PBF");
                } else {
                    replication::download_pbf(pbf_url, &dest).await?;
                }
                (dest, true)
            }
        };

        if replication::is_history_osm_file(&pbf).await? {
            info!(
                pbf = %pbf.display(),
                "detected full-history OSM input; bootstrapping both live and history tables"
            );
            tokio::fs::create_dir_all(&osm.work_dir).await?;
            if !db::is_history_completed(client).await? && !filtered_osh.exists() {
                let part_osh = osm.work_dir.join("power-history.part.osh.pbf");
                let _ = tokio::fs::remove_file(&part_osh).await;
                let src = pbf.clone();
                let dst = part_osh.clone();
                tokio::task::spawn_blocking(move || {
                    history_pipeline::run_osmium_filter(&src, &dst)
                })
                .await
                .context("osmium tags-filter task panicked")??;
                tokio::fs::rename(&part_osh, &filtered_osh)
                    .await
                    .with_context(|| format!("failed to finalize {}", filtered_osh.display()))?;
            }
            replication::run_initial_import_from_history(osm_cfg, &pbf).await?;
            db::mark_import_completed(client).await?;
            if del {
                let _ = tokio::fs::remove_file(&pbf).await;
            }
            (None, false)
        } else {
            replication::run_initial_import(osm_cfg, &pbf).await?;
            db::mark_import_completed(client).await?;
            (Some(pbf), del)
        }
    } else {
        info!("completed osm2pgsql import marker detected; resuming post-import setup");
        (pbf_path, false)
    };

    if !db::is_history_completed(client).await? && filtered_osh.exists() {
        info!(
            osh = %filtered_osh.display(),
            "loading historical power archive from filtered .osh.pbf"
        );
        history_pipeline::run_build(&BuildOpts {
            input: Some(filtered_osh.clone()),
            input_url: String::new(),
            work_dir: osm.work_dir.clone(),
            sql_dir: sql_dir.to_path_buf(),
            database_url: db_url.to_owned(),
            filter: false,
            extract: ExtractOpts::default(),
        })
        .await?;
        let _ = tokio::fs::remove_file(&filtered_osh).await;
        db::mark_history_completed(client).await?;
    }

    if !disable_replication {
        replication::init_replication(osm_cfg, effective_pbf.as_deref()).await?;
    }
    if should_delete && let Some(pbf) = effective_pbf {
        let _ = tokio::fs::remove_file(&pbf).await;
    }
    db::apply_migrations(client).await?;
    db::apply_sql_dir(client, sql_dir).await?;
    db::mark_bootstrapped(client).await?;
    Ok(())
}

async fn run_replication_tick(
    client: &PgPool,
    osm_cfg: &Osm2pgsqlConfig,
    osm: &Osm2pgsqlArgs,
    metrics: &Metrics,
    grid_enabled: bool,
    grid_tick: &mut tokio::time::Interval,
    replication_caught_up: &mut bool,
) {
    if let Err(err) = osm.check_disk_headroom() {
        metrics
            .replication_errors_total
            .fetch_add(1, Ordering::Relaxed);
        error!(%err, "skipping replication cycle due to insufficient disk space");
        return;
    }

    let lock_conn = match replication::try_acquire_osm2pgsql_lock(client).await {
        Ok(Some(conn)) => conn,
        Ok(None) => {
            info!(
                "osm2pgsql advisory lock held by another process (e.g. backfill); skipping replication tick"
            );
            return;
        }
        Err(err) => {
            metrics
                .replication_errors_total
                .fetch_add(1, Ordering::Relaxed);
            warn!(%err, "failed to acquire osm2pgsql advisory lock; skipping replication tick");
            return;
        }
    };

    let _ = maybe_switch_replication_server(client, osm_cfg, metrics, "pre-update").await;

    metrics
        .replication_runs_total
        .fetch_add(1, Ordering::Relaxed);
    let start = Instant::now();
    let update_res = replication::run_replication_update(osm_cfg).await;
    replication::release_osm2pgsql_lock(lock_conn).await;
    match update_res {
        Ok(()) => {
            let ms = start.elapsed().as_millis() as u64;
            metrics.last_diff_duration_ms.store(ms, Ordering::Relaxed);
            info!(elapsed_ms = ms, "replication cycle complete");
            if let Some(flatnodes) = osm_cfg.flatnodes_path.as_deref()
                && let Ok((_, avail)) = replication::available_bytes(flatnodes)
                && avail < 512 * 1024 * 1024
            {
                error!(
                    avail_mb = avail / (1024 * 1024),
                    "flatnodes free space fell below 512 MiB during replication cycle; verify recent geometries for missing nodes"
                );
            }
            if let Some(caught_up) =
                maybe_switch_replication_server(client, osm_cfg, metrics, "post-update").await
            {
                *replication_caught_up = caught_up;
            }
            if grid_enabled && *replication_caught_up {
                execute_worker_delta_pass(client, metrics, grid_tick).await;
            }
        }
        Err(err) => {
            metrics
                .replication_errors_total
                .fetch_add(1, Ordering::Relaxed);
            warn!(
                err = format!("{err:#}"),
                "replication cycle failed; will retry on next tick"
            );
        }
    }
}

async fn connect_ctl_db(database_url: Option<&str>) -> Result<PgPool> {
    db::connect_with_retry(require_database_url(database_url)?, 30).await
}

async fn run_ctl(database_url: Option<String>, flex_lua_path: PathBuf, ctl: CtlArgs) -> Result<()> {
    match ctl.command {
        CtlCommand::Status => {
            status::print_status(&connect_ctl_db(database_url.as_deref()).await?).await?
        }
        CtlCommand::Query {
            sql,
            timeout_secs,
            max_rows,
            format,
        } => {
            let sql = query::resolve_sql_input(sql)?;
            let pool = connect_ctl_db(database_url.as_deref()).await?;
            query::run_query(
                &pool,
                &query::QueryOpts {
                    sql,
                    timeout_secs,
                    max_rows,
                    format,
                },
            )
            .await?;
        }
        CtlCommand::RefreshLowzoom { history } => {
            let client = connect_ctl_db(database_url.as_deref()).await?;
            let start = Instant::now();
            db::refresh_lowzoom(&client).await?;
            info!(
                elapsed_ms = start.elapsed().as_millis(),
                "lowzoom materialized view refreshed"
            );
            if history {
                history_sync::refresh_history_lowzoom(&client, true).await?;
            }
        }
        CtlCommand::ComputeGrids => {
            let client = connect_ctl_db(database_url.as_deref()).await?;
            let summary = grid::compute_and_store_grids(&client).await?;
            db::refresh_lowzoom(&client).await?;
            info!(
                grids = summary.grids,
                circuits = summary.circuits,
                members = summary.members,
                collisions = summary.collisions,
                elapsed_ms = summary.elapsed_ms,
                "two-stage circuits and synchronous grids computed and lowzoom refreshed"
            );
        }
        CtlCommand::SolveDelta => {
            let client = connect_ctl_db(database_url.as_deref()).await?;
            match delta::try_run_delta_circuit_pass(&client).await? {
                delta::DeltaCircuitOutcome::NothingDirty => {
                    info!("power_grid_dirty is empty; nothing to solve");
                }
                delta::DeltaCircuitOutcome::Locked => {
                    info!("grid solver advisory lock held by another session; skipping");
                }
                delta::DeltaCircuitOutcome::NeedsFullSolve { reason } => {
                    info!(
                        reason,
                        "delta pass requested full solve; running compute-grids"
                    );
                    let summary = grid::compute_and_store_grids(&client).await?;
                    db::refresh_lowzoom(&client).await?;
                    info!(
                        grids = summary.grids,
                        circuits = summary.circuits,
                        collisions = summary.collisions,
                        elapsed_ms = summary.elapsed_ms,
                        "full two-stage solve complete"
                    );
                }
                delta::DeltaCircuitOutcome::Applied(summary) => {
                    if summary.topology_changed {
                        let _ = delta::try_run_fast_stage2_solve(&client).await?;
                    }
                }
            }
        }
        CtlCommand::SyncHistory {
            reconcile,
            refresh_lowzoom,
            batch_size,
        } => {
            let client = connect_ctl_db(database_url.as_deref()).await?;
            if reconcile {
                let res = history_sync::reconcile_from_live(&client, batch_size).await?;
                info!(
                    lines_enqueued = res.lines_enqueued,
                    points_enqueued = res.points_enqueued,
                    polygons_enqueued = res.polygons_enqueued,
                    dirty_claimed = res.sync.dirty_claimed,
                    lines_updated = res.sync.lines_updated,
                    points_updated = res.sync.points_updated,
                    polygons_updated = res.sync.polygons_updated,
                    elapsed_ms = res.sync.elapsed_ms,
                    "history reconciliation complete"
                );
            } else {
                let res = history_sync::drain_outbox(&client, batch_size).await?;
                info!(
                    dirty_claimed = res.dirty_claimed,
                    lines_updated = res.lines_updated,
                    points_updated = res.points_updated,
                    polygons_updated = res.polygons_updated,
                    elapsed_ms = res.elapsed_ms,
                    "history outbox drain complete"
                );
            }
            if refresh_lowzoom {
                history_sync::refresh_history_lowzoom(&client, true).await?;
            }
        }
        CtlCommand::ClusterHistory { table } => {
            let client = connect_ctl_db(database_url.as_deref()).await?;
            for res in history_sync::cluster_history_tables(&client, table).await? {
                info!(
                    table = res.table,
                    index = res.index,
                    elapsed_ms = res.elapsed_ms,
                    "history table cluster complete"
                );
            }
        }
        CtlCommand::Backfill {
            tags,
            overpass,
            file,
            bbox,
            exact_tags,
            overpass_url,
            overpass_timeout_secs,
            osm,
            cache_mb,
            dry_run,
        } => {
            let (pool, db_url) = if dry_run {
                (None, database_url.unwrap_or_default())
            } else {
                let url = require_database_url(database_url.as_deref())?.to_owned();
                (Some(db::connect_with_retry(&url, 30).await?), url)
            };
            let osm_cfg = osm.to_config(db_url, flex_lua_path, cache_mb, 0);
            let opts = backfill::BackfillOpts {
                tags,
                overpass,
                file,
                bbox,
                exact_tags,
                overpass_url,
                overpass_timeout_secs,
                work_dir: osm.work_dir,
                dry_run,
                min_flatnodes_free_mb: osm.min_flatnodes_free_mb,
                min_scratch_free_mb: osm.min_scratch_free_mb,
                osm_cfg,
            };
            backfill::run_backfill(pool.as_ref(), &opts).await?;
        }
        CtlCommand::TraceSeams {
            seed_a,
            seed_b,
            coord_a,
            coord_b,
            radius_km,
            max_cut,
        } => {
            let client = connect_ctl_db(database_url.as_deref()).await?;
            seams::trace_grid_seams(
                &client,
                seed_a.as_deref(),
                seed_b.as_deref(),
                coord_a.as_deref(),
                coord_b.as_deref(),
                radius_km,
                max_cut,
            )
            .await?;
        }
    }
    Ok(())
}

pub async fn run(cli: CliArgs) -> Result<()> {
    match cli.command {
        Command::History(history_args) => {
            crate::history::run(history_args, cli.database_url, cli.sql_dir).await?
        }
        Command::Ctl(ctl_args) => run_ctl(cli.database_url, cli.flex_lua_path, ctl_args).await?,
        Command::Run {
            pbf_url,
            pbf_path,
            osm,
            cache_mb,
            max_diff_size_mb,
            replication_interval_secs,
            lowzoom_refresh_interval_secs,
            grid_refresh_interval_secs,
            history_sync_interval_secs,
            history_lowzoom_refresh_interval_secs,
            disable_replication,
            metrics_addr,
        } => {
            let db_url = require_database_url(cli.database_url.as_deref())?.to_owned();
            let metrics = Arc::new(Metrics::default());
            let metrics_server = Arc::clone(&metrics);
            tokio::spawn(async move {
                if let Err(err) = metrics::serve(metrics_addr, metrics_server).await {
                    error!(%err, "metrics server exited with error");
                }
            });

            let client = db::connect_with_retry(&db_url, 60).await?;
            db::ensure_postgis(&client).await?;

            let osm_cfg = osm.to_config(
                db_url.clone(),
                cli.flex_lua_path,
                cache_mb,
                max_diff_size_mb,
            );
            run_bootstrap(
                &client,
                &db_url,
                &cli.sql_dir,
                &osm_cfg,
                &osm,
                &pbf_url,
                pbf_path,
                disable_replication,
            )
            .await?;

            if let Ok(pending) = history_sync::dirty_count(&client).await {
                metrics
                    .history_dirty_count
                    .store(pending, Ordering::Relaxed);
            }
            if let Ok(pending) = delta::pending_dirty_count(&client).await {
                metrics.grid_dirty_count.store(pending, Ordering::Relaxed);
            }

            metrics.ready.store(true, Ordering::Relaxed);
            info!("worker ready");

            if disable_replication || replication_interval_secs == 0 {
                info!("replication disabled; exiting after bootstrap and SQL setup");
                return Ok(());
            }

            let skip_interval = |secs: u64| {
                let mut iv = tokio::time::interval(Duration::from_secs(secs.max(1)));
                iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                iv
            };
            let mut repl_tick = skip_interval(replication_interval_secs);
            let mut lowzoom_tick = skip_interval(lowzoom_refresh_interval_secs);
            lowzoom_tick.tick().await;

            let grid_enabled = grid_refresh_interval_secs > 0;
            let mut grid_tick = skip_interval(grid_refresh_interval_secs);
            if grid_enabled {
                let existing_members: i64 =
                    sqlx::query_scalar("SELECT count(*) FROM power_grid_membership")
                        .fetch_one(&client)
                        .await
                        .unwrap_or(0);
                if existing_members > 0 {
                    grid_tick.tick().await;
                }
            }

            let history_sync_enabled = history_sync_interval_secs > 0;
            let mut history_sync_tick = skip_interval(history_sync_interval_secs);

            let history_lowzoom_enabled = history_lowzoom_refresh_interval_secs > 0;
            let mut history_lowzoom_tick = skip_interval(history_lowzoom_refresh_interval_secs);
            history_lowzoom_tick.tick().await;

            let mut replication_caught_up = match db::replication_state(&client).await {
                Ok(Some(state)) => state.lag_seconds < replication::HOUR_CATCHUP_THRESHOLD_SECS,
                _ => true,
            };
            if (grid_enabled || history_sync_enabled) && !replication_caught_up {
                info!(
                    "replication backlog detected; deferring grid and history sync until caught up"
                );
            }

            loop {
                tokio::select! {
                    _ = shutdown_signal() => {
                        info!("received shutdown signal; exiting");
                        break;
                    }
                    _ = grid_tick.tick(), if grid_enabled && replication_caught_up => {
                        execute_worker_grid_pass(&client, &metrics, &mut grid_tick).await;
                    }
                    _ = history_sync_tick.tick(), if history_sync_enabled && replication_caught_up => {
                        match history_sync::drain_outbox(&client, history_sync::DEFAULT_SYNC_BATCH_SIZE).await {
                            Ok(summary) => {
                                metrics.history_sync_runs_total.fetch_add(1, Ordering::Relaxed);
                                let rows = summary.lines_updated
                                    + summary.points_updated
                                    + summary.polygons_updated;
                                metrics.history_sync_rows_total.fetch_add(rows, Ordering::Relaxed);
                                if let Ok(remaining) = history_sync::dirty_count(&client).await {
                                    metrics.history_dirty_count.store(remaining, Ordering::Relaxed);
                                }
                            }
                            Err(err) => {
                                metrics.history_sync_errors_total.fetch_add(1, Ordering::Relaxed);
                                if let Ok(remaining) = history_sync::dirty_count(&client).await {
                                    metrics.history_dirty_count.store(remaining, Ordering::Relaxed);
                                }
                                warn!(err = format!("{err:#}"), "continuous history sync pass failed; will retry on next tick");
                            }
                        }
                    }
                    _ = history_lowzoom_tick.tick(), if history_lowzoom_enabled && replication_caught_up => {
                        let start = Instant::now();
                        match history_sync::refresh_history_lowzoom(&client, false).await {
                            Ok(true) => {
                                let ms = start.elapsed().as_millis() as u64;
                                metrics.history_lowzoom_refresh_total.fetch_add(1, Ordering::Relaxed);
                                metrics.history_lowzoom_refresh_duration_ms.store(ms, Ordering::Relaxed);
                            }
                            Ok(false) => {}
                            Err(err) => {
                                metrics.history_sync_errors_total.fetch_add(1, Ordering::Relaxed);
                                warn!(err = format!("{err:#}"), "history lowzoom refresh failed; will retry on next tick");
                            }
                        }
                    }
                    _ = repl_tick.tick() => {
                        run_replication_tick(
                            &client,
                            &osm_cfg,
                            &osm,
                            &metrics,
                            grid_enabled,
                            &mut grid_tick,
                            &mut replication_caught_up,
                        )
                        .await;
                    }
                    _ = lowzoom_tick.tick() => {
                        let start = Instant::now();
                        match db::refresh_lowzoom(&client).await {
                            Ok(()) => {
                                let ms = start.elapsed().as_millis() as u64;
                                metrics.lowzoom_refresh_total.fetch_add(1, Ordering::Relaxed);
                                metrics.lowzoom_refresh_duration_ms.store(ms, Ordering::Relaxed);
                                info!(elapsed_ms = ms, "lowzoom materialized view refreshed");
                            }
                            Err(err) => {
                                warn!(err = format!("{err:#}"), "lowzoom refresh failed; will retry on next tick");
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ctl_and_history_subcommands() {
        let sync_cli = Cli::try_parse_from([
            "powermap-worker",
            "--database-url",
            "postgres://u:p@h/db",
            "ctl",
            "sync-history",
            "--reconcile",
        ])
        .unwrap();
        assert_eq!(
            sync_cli.args.database_url.as_deref(),
            Some("postgres://u:p@h/db")
        );
        assert!(matches!(
            sync_cli.args.command,
            Command::Ctl(CtlArgs {
                command: CtlCommand::SyncHistory {
                    reconcile: true,
                    ..
                }
            })
        ));

        let status_cli = Cli::try_parse_from(["powermap-worker", "ctl", "status"]).unwrap();
        assert!(matches!(
            status_cli.args.command,
            Command::Ctl(CtlArgs {
                command: CtlCommand::Status
            })
        ));

        let query_cli = Cli::try_parse_from([
            "powermap-worker",
            "ctl",
            "query",
            "--format",
            "json",
            "--max-rows",
            "50",
            "SELECT count(*) FROM power_line",
        ])
        .unwrap();
        assert!(matches!(
            query_cli.args.command,
            Command::Ctl(CtlArgs {
                command: CtlCommand::Query {
                    sql: Some(ref s),
                    format: query::OutputFormat::Json,
                    max_rows: 50,
                    ..
                }
            }) if s == "SELECT count(*) FROM power_line"
        ));

        assert!(Cli::try_parse_from(["powermap-worker", "ctl", "apply-sql"]).is_err());

        let grids_cli = Cli::try_parse_from(["powermap-worker", "ctl", "compute-grids"]).unwrap();
        assert!(matches!(
            grids_cli.args.command,
            Command::Ctl(CtlArgs {
                command: CtlCommand::ComputeGrids
            })
        ));

        let delta_cli = Cli::try_parse_from(["powermap-worker", "ctl", "solve-delta"]).unwrap();
        assert!(matches!(
            delta_cli.args.command,
            Command::Ctl(CtlArgs {
                command: CtlCommand::SolveDelta
            })
        ));

        let lowzoom_cli =
            Cli::try_parse_from(["powermap-worker", "ctl", "refresh-lowzoom", "--history"])
                .unwrap();
        assert!(matches!(
            lowzoom_cli.args.command,
            Command::Ctl(CtlArgs {
                command: CtlCommand::RefreshLowzoom { history: true }
            })
        ));

        let cluster_cli = Cli::try_parse_from([
            "powermap-worker",
            "--database-url",
            "postgres://u:p@h/db",
            "ctl",
            "cluster-history",
            "--table",
            "lines",
        ])
        .unwrap();
        assert!(matches!(
            cluster_cli.args.command,
            Command::Ctl(CtlArgs {
                command: CtlCommand::ClusterHistory {
                    table: history_sync::HistoryClusterTarget::Lines,
                }
            })
        ));

        let extract_cli = Cli::try_parse_from([
            "powermap-worker",
            "history",
            "extract",
            "--input",
            "/tmp/test.osh.pbf",
        ])
        .unwrap();
        assert!(extract_cli.args.database_url.is_none());
        assert!(matches!(
            extract_cli.args.command,
            Command::History(crate::history::CliArgs {
                command: crate::history::Command::Extract { .. }
            })
        ));
    }

    #[test]
    fn parses_backfill_and_global_flags() {
        let history_build = Cli::try_parse_from([
            "powermap-worker",
            "history",
            "build",
            "--database-url",
            "postgres://u:p@h/db",
            "--sql-dir",
            "/custom/sql",
        ])
        .unwrap();
        assert_eq!(
            history_build.args.database_url.as_deref(),
            Some("postgres://u:p@h/db")
        );
        assert_eq!(history_build.args.sql_dir, PathBuf::from("/custom/sql"));
        assert!(matches!(
            history_build.args.command,
            Command::History(crate::history::CliArgs {
                command: crate::history::Command::Build { .. }
            })
        ));

        let backfill_cli = Cli::try_parse_from([
            "powermap-worker",
            "ctl",
            "backfill",
            "--tag",
            "power=switchgear",
            "--tag",
            "power=compensator",
            "--bbox",
            "30.0,-100.0,32.0,-94.0",
            "--dry-run",
        ])
        .unwrap();
        assert!(matches!(
            backfill_cli.args.command,
            Command::Ctl(CtlArgs {
                command: CtlCommand::Backfill {
                    ref tags,
                    dry_run: true,
                    ..
                }
            }) if tags == &["power=switchgear", "power=compensator"]
        ));
    }
}
