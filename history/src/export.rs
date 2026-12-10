//! Direct PostGIS (`power_history_tile`) to clustered PMTiles v3 exporter using
//! `sqlx` + `pmtiles::PmTilesWriter` (no intermediate MBTiles or `martin`/`pmtiles` CLIs).

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use flate2::Compression as GzCompression;
use flate2::write::GzEncoder;
use futures::stream::{self, StreamExt};
use pmtiles::{Compression, PmTilesWriter, TileCoord, TileId, TileType};
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Row};
use tracing::info;

const WORLD_HALF_M: f64 = 20_037_508.342_789_244;
const WORLD_SPAN_M: f64 = WORLD_HALF_M * 2.0;

#[derive(Debug, Clone)]
pub struct ExportOpts {
    pub database_url: String,
    pub output: PathBuf,
    pub max_zoom: u8,
    pub concurrency: u16,
}

#[derive(Debug, Clone, Copy)]
pub struct ExportStats {
    pub filled_tiles: u64,
    pub size_bytes: u64,
}

/// Query PostGIS for all `(x, y)` cells at `max_zoom` whose bounding box intersects any row in
/// `power_line_history`, `power_line_history_lowzoom`, or `power_point_history`.
/// Because `power_history_tile` uses `geom && ST_TileEnvelope(z, x, y)`, every non-empty tile
/// at any zoom `0..=max_zoom` is guaranteed to be an ancestor of at least one cell returned here.
async fn fetch_occupied_max_zoom_cells(pool: &PgPool, max_zoom: u8) -> Result<Vec<(u32, u32)>> {
    let t0 = Instant::now();
    let n = 1_i64 << max_zoom;
    let tile_span = WORLD_SPAN_M / (n as f64);

    // 1-meter EPSG:3857 padding guarantees features lying exactly on a tile edge include both neighbors.
    let sql = "
        WITH boxes AS (
            SELECT ST_XMin(geom) AS x0, ST_YMin(geom) AS y0, ST_XMax(geom) AS x1, ST_YMax(geom) AS y1
            FROM power_line_history
            UNION ALL
            SELECT ST_XMin(geom), ST_YMin(geom), ST_XMax(geom), ST_YMax(geom)
            FROM power_line_history_lowzoom
            UNION ALL
            SELECT ST_XMin(geom), ST_YMin(geom), ST_XMax(geom), ST_YMax(geom)
            FROM power_point_history
        ),
        ranges AS (
            SELECT
                GREATEST(0, LEAST($1 - 1, floor((x0 - 1.0 + $2) / $3)::int)) AS tx0,
                GREATEST(0, LEAST($1 - 1, floor((x1 + 1.0 + $2) / $3)::int)) AS tx1,
                GREATEST(0, LEAST($1 - 1, floor(($2 - (y1 + 1.0)) / $3)::int)) AS ty0,
                GREATEST(0, LEAST($1 - 1, floor(($2 - (y0 - 1.0)) / $3)::int)) AS ty1
            FROM boxes
        )
        SELECT DISTINCT tx, ty
        FROM ranges
        CROSS JOIN LATERAL generate_series(tx0, tx1) AS tx
        CROSS JOIN LATERAL generate_series(ty0, ty1) AS ty
    ";

    let rows = sqlx::query(sql)
        .bind(n as i32)
        .bind(WORLD_HALF_M)
        .bind(tile_span)
        .fetch_all(pool)
        .await
        .context("computing occupied tile grid in PostGIS")?;

    let cells: Vec<(u32, u32)> = rows
        .into_iter()
        .map(|r| (r.get::<i32, _>(0) as u32, r.get::<i32, _>(1) as u32))
        .collect();

    info!(
        max_zoom,
        occupied_cells = cells.len(),
        total_cells = n * n,
        elapsed_s = t0.elapsed().as_secs(),
        "Computed occupied tile grid"
    );
    Ok(cells)
}

/// Expand occupied `max_zoom` cells into all ancestor `(z, x, y)` tiles for `0..=max_zoom`,
/// sorted in ascending PMTiles Hilbert `TileId` order for clustered streaming writes.
fn build_hilbert_tile_schedule(max_zoom: u8, max_zoom_cells: &[(u32, u32)]) -> Vec<TileCoord> {
    let mut coords: Vec<TileCoord> = Vec::new();
    let mut seen: HashSet<(u32, u32)> = HashSet::new();

    for z in 0..=max_zoom {
        let shift = max_zoom - z;
        seen.clear();
        let mut level_ids: Vec<TileId> = Vec::new();
        for &(cx, cy) in max_zoom_cells {
            let tx = cx >> shift;
            let ty = cy >> shift;
            if seen.insert((tx, ty))
                && let Ok(coord) = TileCoord::new(z, tx, ty)
            {
                level_ids.push(TileId::from(coord));
            }
        }
        level_ids.sort_unstable();
        coords.extend(level_ids.into_iter().map(TileCoord::from));
    }
    coords
}

async fn fetch_function_metadata(pool: &PgPool) -> Result<String> {
    let comment: Option<String> = sqlx::query_scalar(
        "SELECT obj_description('power_history_tile(integer, integer, integer)'::regprocedure, 'pg_proc')",
    )
    .fetch_one(pool)
    .await
    .context("reading TileJSON metadata comment from power_history_tile")?;
    Ok(comment.unwrap_or_else(|| "{}".to_owned()))
}

fn gzip_bytes(raw: &[u8]) -> Result<Vec<u8>> {
    let mut enc = GzEncoder::new(Vec::with_capacity(raw.len() / 2), GzCompression::default());
    enc.write_all(raw)?;
    enc.finish().context("finishing gzip tile compression")
}

/// Export all occupied tiles in `0..=max_zoom` from `power_history_tile(z, x, y)` directly into
/// a clustered PMTiles v3 archive at `opts.output`.
pub async fn run_export(opts: &ExportOpts) -> Result<ExportStats> {
    let t0 = Instant::now();
    if let Some(parent) = opts.output.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }

    let concurrency = usize::from(opts.concurrency.max(1));
    let pool = PgPoolOptions::new()
        .max_connections((concurrency as u32).saturating_add(4))
        .acquire_timeout(Duration::from_secs(30))
        .connect(&opts.database_url)
        .await
        .context("connecting to PostGIS for PMTiles export")?;

    let metadata = fetch_function_metadata(&pool).await?;
    let max_zoom_cells = fetch_occupied_max_zoom_cells(&pool, opts.max_zoom).await?;
    let schedule = build_hilbert_tile_schedule(opts.max_zoom, &max_zoom_cells);
    let candidate_tiles = schedule.len() as u64;

    info!(
        output = %opts.output.display(),
        max_zoom = opts.max_zoom,
        concurrency,
        candidate_tiles,
        "Stage 4: exporting power_history_tile directly to clustered PMTiles"
    );

    let tmp_path = temp_output_path(&opts.output);
    let file =
        File::create(&tmp_path).with_context(|| format!("creating {}", tmp_path.display()))?;
    let mut writer = PmTilesWriter::new(TileType::Mvt)
        .precompressed(Compression::Gzip)
        .min_zoom(0)
        .max_zoom(opts.max_zoom)
        .bounds(-180.0, -85.051_128_78, 180.0, 85.051_128_78)
        .center(0.0, 20.0)
        .center_zoom(2)
        .metadata(metadata)
        .create(file)
        .context("initializing PmTilesWriter")?;

    // `buffered(concurrency)` runs up to `concurrency` PostGIS queries + gzip encodes in parallel
    // while yielding tiles in exact ascending Hilbert TileId order for clustered PMTiles streaming.
    let mut tile_stream = stream::iter(schedule)
        .map(|coord| {
            let pool = pool.clone();
            async move {
                let raw: Vec<u8> = sqlx::query_scalar("SELECT power_history_tile($1, $2, $3)")
                    .bind(i32::from(coord.z()))
                    .bind(coord.x() as i32)
                    .bind(coord.y() as i32)
                    .fetch_one(&pool)
                    .await
                    .with_context(|| {
                        format!(
                            "querying power_history_tile({}, {}, {})",
                            coord.z(),
                            coord.x(),
                            coord.y()
                        )
                    })?;
                if raw.is_empty() {
                    return Ok::<(TileCoord, Option<Vec<u8>>), anyhow::Error>((coord, None));
                }
                let gz = tokio::task::spawn_blocking(move || gzip_bytes(&raw))
                    .await
                    .context("gzip worker task panicked")??;
                Ok((coord, Some(gz)))
            }
        })
        .buffered(concurrency);

    let mut filled_tiles = 0u64;
    let mut empty_tiles = 0u64;
    let mut processed = 0u64;
    let mut last_log = Instant::now();

    while let Some(item) = tile_stream.next().await {
        let (coord, payload) = item?;
        processed += 1;
        if let Some(gz) = payload {
            writer.add_tile(coord, &gz).with_context(|| {
                format!("writing tile {}/{}/{}", coord.z(), coord.x(), coord.y())
            })?;
            filled_tiles += 1;
        } else {
            empty_tiles += 1;
        }
        if last_log.elapsed() >= Duration::from_secs(10) {
            let pct = (processed * 100)
                .checked_div(candidate_tiles)
                .unwrap_or(100);
            info!(
                processed,
                candidate_tiles,
                pct,
                filled_tiles,
                empty_tiles,
                elapsed_s = t0.elapsed().as_secs(),
                "Exporting PMTiles"
            );
            last_log = Instant::now();
        }
    }

    writer.finalize().context("finalizing PMTiles archive")?;
    pool.close().await;

    fs::rename(&tmp_path, &opts.output).with_context(|| {
        format!(
            "renaming {} to {}",
            tmp_path.display(),
            opts.output.display()
        )
    })?;

    let size_bytes = fs::metadata(&opts.output).map(|m| m.len()).unwrap_or(0);
    info!(
        output = %opts.output.display(),
        candidate_tiles,
        filled_tiles,
        empty_tiles,
        size_mb = format!("{:.2}", size_bytes as f64 / (1024.0 * 1024.0)),
        elapsed_s = t0.elapsed().as_secs(),
        "Completed pure-Rust PMTiles export"
    );

    Ok(ExportStats {
        filled_tiles,
        size_bytes,
    })
}

fn temp_output_path(output: &Path) -> PathBuf {
    let mut name = output
        .file_name()
        .map(|s| s.to_os_string())
        .unwrap_or_else(|| "power-history.pmtiles".into());
    name.push(".tmp");
    output.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_strictly_ascending_hilbert_schedule_across_zooms() {
        let cells = vec![(0, 0), (1, 0), (3, 3), (3, 2)];
        let schedule = build_hilbert_tile_schedule(2, &cells);

        // z0: (0,0) = 1; z1: (0,0), (1,1) = 2; z2: 4 cells => 7 tiles total
        assert_eq!(schedule.len(), 7);
        let ids: Vec<u64> = schedule.iter().map(|&c| TileId::from(c).value()).collect();
        assert!(
            ids.windows(2).all(|w| w[0] < w[1]),
            "tile IDs must be strictly ascending Hilbert order: {ids:?}"
        );
    }

    #[test]
    fn gzip_roundtrip_produces_valid_gzip_header() {
        let gz = gzip_bytes(b"hello world vector tile payload").unwrap();
        assert_eq!(&gz[..2], &[0x1f, 0x8b]);
    }
}
