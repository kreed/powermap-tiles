//! PostGIS loader for historical interval TSV streams with atomic staging-table swap.

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use sqlx::PgPool;
use sqlx::postgres::{PgPoolCopyExt, PgPoolOptions};
use tokio::io::AsyncReadExt;
use tracing::info;

use crate::pg_copy::{LINES_TSV_NAME, POINTS_TSV_NAME, POLYGONS_TSV_NAME};

const COPY_CHUNK_BYTES: usize = 1024 * 1024;

async fn connect(database_url: &str) -> Result<PgPool> {
    PgPoolOptions::new()
        .max_connections(4)
        .acquire_timeout(Duration::from_secs(15))
        .connect(database_url)
        .await
        .context("connecting to PostGIS")
}

async fn exec_sql_file(pool: &PgPool, path: &Path) -> Result<()> {
    let t0 = Instant::now();
    info!(file = %path.display(), "Applying SQL file");
    let sql =
        fs::read_to_string(path).with_context(|| format!("reading SQL file {}", path.display()))?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
        .execute(pool)
        .await
        .with_context(|| format!("executing SQL file {}", path.display()))?;
    info!(
        file = %path.display(),
        elapsed_s = t0.elapsed().as_secs(),
        "Applied SQL file"
    );
    Ok(())
}

async fn copy_tsv(pool: &PgPool, copy_stmt: &str, tsv_path: &Path) -> Result<u64> {
    let t0 = Instant::now();
    info!(file = %tsv_path.display(), "Streaming COPY into PostGIS");

    let mut file = tokio::fs::File::open(tsv_path)
        .await
        .with_context(|| format!("opening {}", tsv_path.display()))?;
    let mut copy = pool
        .copy_in_raw(copy_stmt)
        .await
        .with_context(|| format!("starting `{copy_stmt}`"))?;

    let mut buf = vec![0u8; COPY_CHUNK_BYTES];
    loop {
        let n = file
            .read(&mut buf)
            .await
            .with_context(|| format!("reading {}", tsv_path.display()))?;
        if n == 0 {
            break;
        }
        copy.send(&buf[..n])
            .await
            .with_context(|| format!("sending chunk for {}", tsv_path.display()))?;
    }

    let rows = copy
        .finish()
        .await
        .with_context(|| format!("finishing COPY for {}", tsv_path.display()))?;
    info!(
        file = %tsv_path.display(),
        rows,
        elapsed_s = t0.elapsed().as_secs(),
        "Completed COPY into PostGIS"
    );
    Ok(rows)
}

#[derive(Debug, Clone, Copy)]
pub struct LoadStats {
    pub lines_loaded: u64,
    pub points_loaded: u64,
    pub polygons_loaded: u64,
}

/// Ensure PostGIS and install/update `00_helpers.sql` and `04_history_tile_function.sql`
/// on the history database without running a full ETL load.
pub async fn apply_history_sql(database_url: &str, sql_dir: &Path) -> Result<()> {
    let pool = connect(database_url).await?;
    sqlx::raw_sql("CREATE EXTENSION IF NOT EXISTS postgis;")
        .execute(&pool)
        .await
        .context("ensuring postgis extension")?;
    exec_sql_file(&pool, &sql_dir.join("00_helpers.sql")).await?;
    exec_sql_file(&pool, &sql_dir.join("04_history_tile_function.sql")).await?;
    pool.close().await;
    Ok(())
}

/// Load extracted TSV streams into `*_next` staging tables, normalize geometries, build
/// spatial indexes and `power_line_history_lowzoom_next`, convert to LOGGED tables,
/// atomically swap into live `power_*_history` names, and ensure `power_history_tile` is installed.
pub async fn load_into_postgis(
    database_url: &str,
    sql_dir: &Path,
    tsv_dir: &Path,
) -> Result<LoadStats> {
    let pool = connect(database_url).await?;

    let history_sql_dir = sql_dir.join("history");
    exec_sql_file(&pool, &sql_dir.join("00_helpers.sql")).await?;
    exec_sql_file(&pool, &history_sql_dir.join("01_schema.sql")).await?;

    let lines_loaded = copy_tsv(
        &pool,
        "COPY power_line_history_next (osm_id, kind, line_subtype, location, construction, disused, voltages, max_voltage, voltage_pretty, frequency, is_dc, cables, circuits, name, ref, refs, operator, operator_wikidata, start_date, wikidata, wikipedia, website, vf, vt, geom) FROM STDIN",
        &tsv_dir.join(LINES_TSV_NAME),
    )
    .await?;

    let points_loaded = copy_tsv(
        &pool,
        "COPY power_point_history_next (osm_type, osm_id, kind, substation, location, construction, disused, max_voltage, voltage_pretty, frequency, is_dc, fuel, capacity, capacity_pretty, name, ref, refs, operator, operator_wikidata, start_date, wikidata, wikipedia, website, vf, vt, geom) FROM STDIN",
        &tsv_dir.join(POINTS_TSV_NAME),
    )
    .await?;

    let polygons_loaded = copy_tsv(
        &pool,
        "COPY power_polygon_history_next (osm_type, osm_id, kind, substation, fuel, construction, disused, vf, vt, geom) FROM STDIN",
        &tsv_dir.join(POLYGONS_TSV_NAME),
    )
    .await?;

    exec_sql_file(&pool, &history_sql_dir.join("02_postload.sql")).await?;
    exec_sql_file(&pool, &history_sql_dir.join("03_swap.sql")).await?;
    exec_sql_file(&pool, &sql_dir.join("04_history_tile_function.sql")).await?;

    pool.close().await;
    Ok(LoadStats {
        lines_loaded,
        points_loaded,
        polygons_loaded,
    })
}
