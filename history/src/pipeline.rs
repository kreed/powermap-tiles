use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use tracing::{info, warn};

use crate::export::{ExportOpts, run_export};
use crate::extract::{ExtractOpts, run_extract};
use crate::pg::{cleanup_history_tables, load_into_postgis};
use crate::pg_copy::{LINES_TSV_NAME, POINTS_TSV_NAME};
use crate::r2::{R2Config, upload_pmtiles};

pub const DEFAULT_HISTORY_PBF_URL: &str =
    "https://planet.openstreetmap.org/pbf/full-history/history-latest.osm.pbf";

/// Canonical `osmium tags-filter` expressions matching the power infrastructure
/// history layers (keeps deletion tombstones and tag-removal versions intact).
pub const OSMIUM_TAG_FILTERS: &[&str] = &[
    "w/power=line,cable,construction,disused",
    "w/construction:power=line,cable",
    "w/disused:power=line,cable",
    "nwr/power=substation,sub_station,station,plant,generator,construction,disused",
    "nwr/construction:power=substation,sub_station,station,plant,generator",
    "nwr/disused:power=substation,sub_station,station,plant,generator",
];

#[derive(Debug, Clone)]
pub struct BuildOpts {
    pub input: Option<PathBuf>,
    pub input_url: String,
    pub output: PathBuf,
    pub work_dir: PathBuf,
    pub sql_dir: PathBuf,
    pub database_url: String,
    pub filter: bool,
    pub keep_tables: bool,
    pub max_zoom: u8,
    pub concurrency: u16,
    pub extract: ExtractOpts,
    pub r2: Option<R2Config>,
}

fn run_command(mut cmd: Command, label: &str) -> Result<()> {
    let status = cmd
        .status()
        .with_context(|| format!("failed to spawn `{label}` (is it installed and on PATH?)"))?;
    if !status.success() {
        bail!("`{label}` exited with {status}");
    }
    Ok(())
}

/// Stage 0 (optional): download the full planet history `.osm.pbf` via `curl`.
pub fn run_download(url: &str, dest: &Path) -> Result<()> {
    let t0 = Instant::now();
    info!(%url, dest = %dest.display(), "Stage 0: downloading OSM full-history PBF");
    let mut cmd = Command::new("curl");
    cmd.args([
        "-fsSL",
        "--retry",
        "5",
        "--retry-delay",
        "10",
        "--retry-all-errors",
        "-o",
    ])
    .arg(dest)
    .arg(url);
    run_command(cmd, "curl")?;
    let size_gb =
        fs::metadata(dest).map(|m| m.len()).unwrap_or(0) as f64 / (1024.0 * 1024.0 * 1024.0);
    info!(
        dest = %dest.display(),
        size_gb = format!("{size_gb:.2}"),
        elapsed_s = t0.elapsed().as_secs(),
        "Completed OSM history download"
    );
    Ok(())
}

/// Stage 1: pre-filter a full OSM history file down to power infrastructure objects
/// while preserving deletion tombstones and tag-removal versions.
pub fn run_osmium_filter(input: &Path, output: &Path) -> Result<()> {
    let t0 = Instant::now();
    info!(
        input = %input.display(),
        output = %output.display(),
        "Stage 1: filtering power objects via osmium tags-filter"
    );
    let mut cmd = Command::new("osmium");
    cmd.arg("tags-filter")
        .arg("--overwrite")
        .arg(input)
        .args(OSMIUM_TAG_FILTERS)
        .arg("-o")
        .arg(output);
    run_command(cmd, "osmium tags-filter")?;
    info!(
        output = %output.display(),
        elapsed_s = t0.elapsed().as_secs(),
        "Completed osmium tags-filter"
    );
    Ok(())
}

/// Run the full history archive pipeline: optional download -> optional `osmium tags-filter` ->
/// Rust temporal deduplication -> PostGIS `COPY` + unified tile SQL ->
/// direct `sqlx` + `pmtiles` export -> Postgres cleanup -> optional R2 upload.
pub async fn run_build(opts: &BuildOpts) -> Result<()> {
    let t0 = Instant::now();
    fs::create_dir_all(&opts.work_dir)
        .with_context(|| format!("creating {}", opts.work_dir.display()))?;

    let (raw_input, downloaded_raw) = match &opts.input {
        Some(path) => (path.clone(), false),
        None => {
            let dest = opts.work_dir.join("history-latest.osm.pbf");
            run_download(&opts.input_url, &dest)?;
            (dest, true)
        }
    };

    let should_filter = opts.filter || downloaded_raw;
    let osh_input = if should_filter {
        let filtered = opts.work_dir.join("power-history.osh.pbf");
        let res = run_osmium_filter(&raw_input, &filtered);
        if downloaded_raw && let Err(err) = fs::remove_file(&raw_input) {
            warn!(%err, file = %raw_input.display(), "failed to delete downloaded raw history PBF");
        }
        res?;
        filtered
    } else {
        raw_input
    };

    info!(
        input = %osh_input.display(),
        out_dir = %opts.work_dir.display(),
        "Stage 2: reconstructing [vf, vt) intervals into PostGIS COPY TSVs"
    );
    let stats = run_extract(&osh_input, &opts.work_dir, opts.extract)?;

    info!(
        sql_dir = %opts.sql_dir.display(),
        "Stage 3: loading intervals into PostGIS and building low-zoom MV"
    );
    let loaded = load_into_postgis(&opts.database_url, &opts.sql_dir, &opts.work_dir).await?;

    // Remove intermediate TSVs once loaded into PostGIS to keep scratch footprint low.
    for name in [LINES_TSV_NAME, POINTS_TSV_NAME] {
        let p = opts.work_dir.join(name);
        let _ = fs::remove_file(p);
    }

    let export_res = run_export(&ExportOpts {
        database_url: opts.database_url.clone(),
        output: opts.output.clone(),
        max_zoom: opts.max_zoom,
        concurrency: opts.concurrency,
    })
    .await;

    if !opts.keep_tables
        && let Err(err) = cleanup_history_tables(&opts.database_url, &opts.sql_dir).await
    {
        warn!(%err, "failed to drop ephemeral history tables after export");
    }

    let exported = export_res?;

    if let Some(r2_cfg) = &opts.r2 {
        upload_pmtiles(&opts.output, r2_cfg).await?;
    }

    info!(
        output = %opts.output.display(),
        lines = loaded.lines_loaded,
        points = loaded.points_loaded,
        extracted_lines = stats.emitted.lines,
        extracted_points = stats.emitted.points,
        filled_tiles = exported.filled_tiles,
        size_mb = format!("{:.2}", exported.size_bytes as f64 / (1024.0 * 1024.0)),
        uploaded_to_r2 = opts.r2.is_some(),
        total_elapsed_s = t0.elapsed().as_secs(),
        "History PMTiles pipeline complete"
    );
    Ok(())
}
