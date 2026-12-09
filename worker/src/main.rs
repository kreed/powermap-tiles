mod db;
mod metrics;
mod replication;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::Result;
use clap::{Parser, Subcommand};
use tracing::{error, info, warn};

use crate::metrics::Metrics;
use crate::replication::Osm2pgsqlConfig;

#[derive(Parser, Debug)]
#[command(name = "powermap-worker", version, about)]
struct Cli {
    /// PostgreSQL connection URI
    #[arg(long, env = "DATABASE_URL")]
    database_url: String,

    /// Path to osm2pgsql Flex Lua script
    #[arg(long, env = "FLEX_LUA_PATH", default_value = "/app/flex/power.lua")]
    flex_lua_path: PathBuf,

    /// Directory containing idempotent SQL scripts (01_*.sql, 02_*.sql, ...)
    #[arg(long, env = "SQL_DIR", default_value = "/app/sql")]
    sql_dir: PathBuf,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Run bootstrap (if needed), apply SQL, and enter the minutely replication loop
    Run {
        /// URL to download initial .osm.pbf if database is empty and --pbf-path is not set
        #[arg(
            long,
            env = "PBF_URL",
            default_value = "https://planet.openstreetmap.org/pbf/planet-latest.osm.pbf"
        )]
        pbf_url: String,

        /// Local .osm.pbf path to use for initial bootstrap (skips download)
        #[arg(long, env = "PBF_PATH")]
        pbf_path: Option<PathBuf>,

        /// Scratch directory for temporary PBF downloads
        #[arg(long, env = "WORK_DIR", default_value = "/tmp/powermap")]
        work_dir: PathBuf,

        /// Optional osm2pgsql --flat-nodes file path (recommended for planet imports)
        #[arg(long, env = "FLATNODES_PATH")]
        flatnodes_path: Option<PathBuf>,

        /// osm2pgsql RAM cache in MB
        #[arg(long, env = "OSM2PGSQL_CACHE_MB", default_value_t = 2048)]
        cache_mb: u32,

        /// osm2pgsql worker processes
        #[arg(long, env = "OSM2PGSQL_PROCESSES", default_value_t = 4)]
        processes: u32,

        /// Max diff size in MB per replication cycle
        #[arg(long, env = "MAX_DIFF_SIZE_MB", default_value_t = 500)]
        max_diff_size_mb: u32,

        /// Interval between replication cycles in seconds (0 = bootstrap once and exit)
        #[arg(long, env = "REPLICATION_INTERVAL_SECS", default_value_t = 60)]
        replication_interval_secs: u64,

        /// Interval between low-zoom materialized view refreshes in seconds
        #[arg(long, env = "LOWZOOM_REFRESH_INTERVAL_SECS", default_value_t = 900)]
        lowzoom_refresh_interval_secs: u64,

        /// Skip replication init & loop (useful for CI/local one-shot imports)
        #[arg(long, env = "DISABLE_REPLICATION", default_value_t = false)]
        disable_replication: bool,

        /// Minimum free space (MiB) required on the flatnodes filesystem before running osm2pgsql
        #[arg(long, env = "MIN_FLATNODES_FREE_MB", default_value_t = 4096)]
        min_flatnodes_free_mb: u64,

        /// Minimum free space (MiB) required on the scratch/temp filesystem before running osm2pgsql
        #[arg(long, env = "MIN_SCRATCH_FREE_MB", default_value_t = 2048)]
        min_scratch_free_mb: u64,

        /// Bind address for /healthz, /readyz, and /metrics
        #[arg(long, env = "METRICS_ADDR", default_value = "0.0.0.0:9101")]
        metrics_addr: SocketAddr,
    },
    /// Idempotently apply SQL indexes, materialized views, and Martin tile functions
    ApplySql,
    /// Refresh the power_line_lowzoom materialized view concurrently
    RefreshLowzoom,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "powermap_worker=info".into()),
        )
        .init();

    let cli = Cli::parse();

    match cli.command {
        Command::ApplySql => {
            let pool = db::connect_with_retry(&cli.database_url, 30).await?;
            db::ensure_postgis(&pool).await?;
            db::apply_migrations(&pool).await?;
            db::apply_sql_dir(&pool, &cli.sql_dir).await?;
            info!("SQL scripts applied");
        }
        Command::RefreshLowzoom => {
            let client = db::connect_with_retry(&cli.database_url, 30).await?;
            let start = Instant::now();
            db::refresh_lowzoom(&client).await?;
            info!(
                elapsed_ms = start.elapsed().as_millis(),
                "lowzoom materialized view refreshed"
            );
        }
        Command::Run {
            pbf_url,
            pbf_path,
            work_dir,
            flatnodes_path,
            cache_mb,
            processes,
            max_diff_size_mb,
            replication_interval_secs,
            lowzoom_refresh_interval_secs,
            disable_replication,
            min_flatnodes_free_mb,
            min_scratch_free_mb,
            metrics_addr,
        } => {
            let scratch_dir = std::env::var_os("TMPDIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| work_dir.clone());
            let metrics = Arc::new(Metrics::default());
            let metrics_server = Arc::clone(&metrics);
            tokio::spawn(async move {
                if let Err(err) = metrics::serve(metrics_addr, metrics_server).await {
                    error!(%err, "metrics server exited with error");
                }
            });

            let client = db::connect_with_retry(&cli.database_url, 60).await?;
            db::ensure_postgis(&client).await?;

            let osm_cfg = Osm2pgsqlConfig {
                database_url: cli.database_url.clone(),
                flex_lua_path: cli.flex_lua_path.clone(),
                flatnodes_path,
                cache_mb,
                processes,
                max_diff_size_mb,
            };

            if !db::is_bootstrapped(&client).await? {
                let (effective_pbf, should_delete) = if !db::is_import_completed(&client).await? {
                    info!("database not bootstrapped; starting initial bootstrap");
                    db::drop_dependent_views(&client).await?;
                    let (pbf, del) = match pbf_path {
                        Some(path) => (path, false),
                        None => {
                            tokio::fs::create_dir_all(&work_dir).await?;
                            let dest = work_dir.join("bootstrap.osm.pbf");
                            replication::download_pbf(&pbf_url, &dest).await?;
                            (dest, true)
                        }
                    };

                    replication::run_initial_import(&osm_cfg, &pbf).await?;
                    db::mark_import_completed(&client).await?;
                    (Some(pbf), del)
                } else {
                    info!("completed osm2pgsql import marker detected; resuming post-import setup");
                    (pbf_path, false)
                };

                if !disable_replication {
                    replication::init_replication(&osm_cfg, effective_pbf.as_deref()).await?;
                }
                if should_delete && let Some(pbf) = effective_pbf {
                    let _ = tokio::fs::remove_file(&pbf).await;
                }
                db::apply_migrations(&client).await?;
                db::apply_sql_dir(&client, &cli.sql_dir).await?;
                db::mark_bootstrapped(&client).await?;
            } else {
                info!("completed bootstrap marker detected; skipping bootstrap");
                db::apply_migrations(&client).await?;
                db::apply_sql_dir(&client, &cli.sql_dir).await?;
            }

            metrics.ready.store(true, Ordering::Relaxed);
            info!("worker ready");

            if disable_replication || replication_interval_secs == 0 {
                info!("replication disabled; exiting after bootstrap and SQL setup");
                return Ok(());
            }

            let mut repl_tick =
                tokio::time::interval(Duration::from_secs(replication_interval_secs));
            let mut lowzoom_tick =
                tokio::time::interval(Duration::from_secs(lowzoom_refresh_interval_secs));
            lowzoom_tick.tick().await; // skip immediate tick; SQL just created/populated the matview

            loop {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {
                        info!("received shutdown signal; exiting");
                        break;
                    }
                    _ = repl_tick.tick() => {
                        if let Some(flatnodes) = osm_cfg.flatnodes_path.as_deref()
                            && let Err(err) = replication::ensure_disk_headroom(
                                "flatnodes",
                                flatnodes,
                                min_flatnodes_free_mb,
                            )
                        {
                            metrics.replication_errors_total.fetch_add(1, Ordering::Relaxed);
                            error!(%err, "skipping replication cycle due to insufficient flatnodes disk space");
                            continue;
                        }
                        if let Err(err) = replication::ensure_disk_headroom(
                            "scratch",
                            &scratch_dir,
                            min_scratch_free_mb,
                        ) {
                            metrics.replication_errors_total.fetch_add(1, Ordering::Relaxed);
                            error!(%err, "skipping replication cycle due to insufficient scratch disk space");
                            continue;
                        }

                        if let Ok(Some(state)) = db::replication_state(&client).await {
                            metrics.replication_lag_seconds.store(state.lag_seconds, Ordering::Relaxed);
                            if let Some(target_server) =
                                replication::desired_replication_server(&state.base_url, state.lag_seconds)
                                && let Err(err) = replication::switch_replication_server(
                                    &osm_cfg,
                                    target_server,
                                    &state.timestamp,
                                )
                                .await
                            {
                                warn!(%err, %target_server, "failed to switch replication server; continuing with current server");
                            }
                        }

                        metrics.replication_runs_total.fetch_add(1, Ordering::Relaxed);
                        let start = Instant::now();
                        match replication::run_replication_update(&osm_cfg).await {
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
                                if let Ok(Some(state)) = db::replication_state(&client).await {
                                    metrics.replication_lag_seconds.store(state.lag_seconds, Ordering::Relaxed);
                                    if let Some(target_server) = replication::desired_replication_server(
                                        &state.base_url,
                                        state.lag_seconds,
                                    ) && let Err(err) = replication::switch_replication_server(
                                        &osm_cfg,
                                        target_server,
                                        &state.timestamp,
                                    )
                                    .await
                                    {
                                        warn!(%err, %target_server, "failed to switch replication server after catch-up");
                                    }
                                }
                            }
                            Err(err) => {
                                metrics.replication_errors_total.fetch_add(1, Ordering::Relaxed);
                                warn!(%err, "replication cycle failed; will retry on next tick");
                            }
                        }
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
                                warn!(%err, "lowzoom refresh failed; will retry on next tick");
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(())
}
