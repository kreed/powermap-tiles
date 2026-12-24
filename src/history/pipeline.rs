use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use tracing::{info, warn};

use super::extract::{ExtractOpts, run_extract};
use super::pg::load_into_postgis;
use super::pg_copy::{LINES_TSV_NAME, POINTS_TSV_NAME, POLYGONS_TSV_NAME};

pub const DEFAULT_HISTORY_PBF_URL: &str =
    "https://planet.openstreetmap.org/pbf/full-history/history-latest.osm.pbf";

/// Full-parity `osmium tags-filter` expressions matching `flex/power.lua`
/// (keeps deletion tombstones and tag-removal versions intact).
pub const OSMIUM_TAG_FILTERS: &[&str] = &[
    "w/power=line,minor_line,cable,minor_cable,portal,construction,disused",
    "w/construction:power=line,minor_line,cable,minor_cable,portal",
    "w/disused:power=line,minor_line,cable,minor_cable,portal",
    "nwr/power=substation,sub_station,station,switchgear,plant,generator,compensator,converter,construction,disused",
    "nwr/construction:power=substation,sub_station,station,switchgear,plant,generator,compensator,converter",
    "nwr/disused:power=substation,sub_station,station,switchgear,plant,generator,compensator,converter",
    "n/power=tower,pole,portal,switch,transformer",
    "n/construction:power=tower,pole,portal,switch,transformer",
    "n/disused:power=tower,pole,portal,switch,transformer",
];

#[derive(Debug, Clone)]
pub struct BuildOpts {
    pub input: Option<PathBuf>,
    pub input_url: String,
    pub work_dir: PathBuf,
    pub sql_dir: PathBuf,
    pub database_url: String,
    pub filter: bool,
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
/// while preserving ALL versions (including deletion tombstones `visible=false` and
/// tag-removal versions) of every object that ever matched a power tag, plus all
/// versions of their referenced nodes and ways.
///
/// `osmium tags-filter` evaluates expressions per version, so running it alone drops
/// untagged deletion tombstones and tag-removal versions — leaving deleted features open
/// forever (`vt = MAX_VT_TS`). Running `tags-filter --omit-referenced` to collect matching
/// object IDs followed by `osmium getid --add-referenced --with-history` preserves the
/// complete lifecycle of every power object.
pub fn run_osmium_filter(input: &Path, output: &Path) -> Result<()> {
    let t0 = Instant::now();
    let ids_file = output.with_file_name(format!(
        "{}.ids.osh.pbf",
        output
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("power-history")
    ));
    let _ = fs::remove_file(&ids_file);

    info!(
        input = %input.display(),
        ids_file = %ids_file.display(),
        "Stage 1a: collecting power object IDs via osmium tags-filter --omit-referenced"
    );
    let mut filter_cmd = Command::new("osmium");
    filter_cmd
        .args([
            "tags-filter",
            "--no-progress",
            "--omit-referenced",
            "--overwrite",
        ])
        .arg(input)
        .args(OSMIUM_TAG_FILTERS)
        .args(["-f", "osh.pbf"])
        .arg("-o")
        .arg(&ids_file);
    run_command(filter_cmd, "osmium tags-filter")?;

    info!(
        input = %input.display(),
        output = %output.display(),
        "Stage 1b: extracting complete object histories via osmium getid --add-referenced --with-history"
    );
    let mut getid_cmd = Command::new("osmium");
    getid_cmd
        .args([
            "getid",
            "--no-progress",
            "--add-referenced",
            "--with-history",
            "--overwrite",
            "--id-osm-file",
        ])
        .arg(&ids_file)
        .arg(input)
        .args(["-f", "osh.pbf"])
        .arg("-o")
        .arg(output);
    let res = run_command(getid_cmd, "osmium getid");
    let _ = fs::remove_file(&ids_file);
    res?;

    info!(
        output = %output.display(),
        elapsed_s = t0.elapsed().as_secs(),
        "Completed osmium history filter"
    );
    Ok(())
}

/// Run the full history ETL pipeline: optional download -> optional `osmium tags-filter` ->
/// Rust temporal deduplication -> PostGIS staging COPY, geometry normalization, indexing,
/// and zero-downtime atomic swap for on-demand Martin serving (`power_history_tile`).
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
    let extract_input = osh_input.clone();
    let extract_out = opts.work_dir.clone();
    let extract_opts = opts.extract;
    let stats = tokio::task::spawn_blocking(move || {
        run_extract(&extract_input, &extract_out, extract_opts)
    })
    .await
    .context("history extract task panicked")??;

    info!(
        sql_dir = %opts.sql_dir.display(),
        "Stage 3: loading intervals into PostGIS staging tables and atomically swapping"
    );
    let loaded = load_into_postgis(&opts.database_url, &opts.sql_dir, &opts.work_dir).await?;

    // Remove intermediate TSVs once loaded into PostGIS to keep scratch footprint low.
    for name in [LINES_TSV_NAME, POINTS_TSV_NAME, POLYGONS_TSV_NAME] {
        let p = opts.work_dir.join(name);
        let _ = fs::remove_file(p);
    }

    info!(
        lines = loaded.lines_loaded,
        points = loaded.points_loaded,
        polygons = loaded.polygons_loaded,
        extracted_lines = stats.emitted.lines,
        extracted_points = stats.emitted.points,
        extracted_polygons = stats.emitted.polygons,
        total_elapsed_s = t0.elapsed().as_secs(),
        "History PostGIS load & atomic swap complete"
    );
    Ok(())
}
