use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use tracing::info;

use crate::extract::{ExtractOpts, run_extract};
use crate::pg::load_into_postgis;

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
pub struct ExportOpts {
    pub database_url: String,
    pub work_dir: PathBuf,
    pub output: PathBuf,
    pub max_zoom: u8,
    pub concurrency: u16,
}

#[derive(Debug, Clone)]
pub struct BuildOpts {
    pub input: PathBuf,
    pub output: PathBuf,
    pub work_dir: PathBuf,
    pub sql_dir: PathBuf,
    pub database_url: String,
    pub filter: bool,
    pub max_zoom: u8,
    pub concurrency: u16,
    pub extract: ExtractOpts,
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

/// Stage 4: export tiles from PostGIS `power_history_tile` via `martin cp` and convert
/// the resulting MBTiles archive into PMTiles via `pmtiles convert`.
pub fn run_export(opts: &ExportOpts) -> Result<()> {
    let t0 = Instant::now();
    fs::create_dir_all(&opts.work_dir)
        .with_context(|| format!("creating {}", opts.work_dir.display()))?;
    if let Some(parent) = opts.output.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }

    let pool_size = opts.concurrency.max(4) + 4;
    let config_path = opts.work_dir.join("martin-history.yaml");
    let config_yaml = format!(
        "postgres:\n  connection_string: ${{DATABASE_URL}}\n  pool_size: {pool_size}\n  auto_publish:\n    tables: false\n    functions: false\n  functions:\n    power_history:\n      schema: public\n      function: power_history_tile\n      minzoom: 0\n      maxzoom: {}\n",
        opts.max_zoom
    );
    fs::write(&config_path, config_yaml)
        .with_context(|| format!("writing {}", config_path.display()))?;

    let mbtiles_path = opts.work_dir.join("power-history.mbtiles");
    if mbtiles_path.exists() {
        fs::remove_file(&mbtiles_path)
            .with_context(|| format!("removing stale {}", mbtiles_path.display()))?;
    }

    info!(
        output = %mbtiles_path.display(),
        max_zoom = opts.max_zoom,
        concurrency = opts.concurrency,
        "Stage 4a: exporting tiles via martin cp"
    );
    let mut martin = Command::new("martin");
    martin
        .env("DATABASE_URL", &opts.database_url)
        .arg("cp")
        .arg("--config")
        .arg(&config_path)
        .arg("--mode")
        .arg("tile")
        .arg("--source")
        .arg("power_history")
        .arg("--min-zoom")
        .arg("0")
        .arg("--max-zoom")
        .arg(opts.max_zoom.to_string())
        .arg("--concurrency")
        .arg(opts.concurrency.to_string())
        .arg("--mbtiles-type")
        .arg("flat")
        .arg("--skip-agg-tiles-hash")
        .arg("--no-tui")
        .arg("--output-file")
        .arg(&mbtiles_path);
    run_command(martin, "martin cp")?;

    let t_conv = Instant::now();
    info!(
        input = %mbtiles_path.display(),
        output = %opts.output.display(),
        "Stage 4b: converting MBTiles to PMTiles"
    );
    let mut pmtiles = Command::new("pmtiles");
    pmtiles
        .arg("convert")
        .arg("--force")
        .arg(&mbtiles_path)
        .arg(&opts.output);
    run_command(pmtiles, "pmtiles convert")?;

    let size_bytes = fs::metadata(&opts.output).map(|m| m.len()).unwrap_or(0);
    info!(
        output = %opts.output.display(),
        size_mb = format!("{:.2}", size_bytes as f64 / (1024.0 * 1024.0)),
        convert_s = t_conv.elapsed().as_secs(),
        export_elapsed_s = t0.elapsed().as_secs(),
        "Completed Martin -> PMTiles export"
    );
    Ok(())
}

/// Run the full history archive pipeline: optional `osmium tags-filter` ->
/// Rust temporal deduplication -> PostGIS `COPY` + unified tile SQL ->
/// `martin cp` + `pmtiles convert`.
pub async fn run_build(opts: &BuildOpts) -> Result<()> {
    let t0 = Instant::now();
    fs::create_dir_all(&opts.work_dir)
        .with_context(|| format!("creating {}", opts.work_dir.display()))?;

    let osh_input = if opts.filter {
        let filtered = opts.work_dir.join("power-history.osh.pbf");
        run_osmium_filter(&opts.input, &filtered)?;
        filtered
    } else {
        opts.input.clone()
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

    run_export(&ExportOpts {
        database_url: opts.database_url.clone(),
        work_dir: opts.work_dir.clone(),
        output: opts.output.clone(),
        max_zoom: opts.max_zoom,
        concurrency: opts.concurrency,
    })?;

    info!(
        output = %opts.output.display(),
        lines = loaded.lines_loaded,
        points = loaded.points_loaded,
        extracted_lines = stats.emitted.lines,
        extracted_points = stats.emitted.points,
        total_elapsed_s = t0.elapsed().as_secs(),
        "History PMTiles pipeline complete"
    );
    Ok(())
}
