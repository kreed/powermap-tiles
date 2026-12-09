use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use tracing::info;

use crate::extract::{ExtractOpts, run_extract};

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
    pub input: PathBuf,
    pub output: PathBuf,
    pub work_dir: PathBuf,
    pub filter: bool,
    pub max_zoom: u8,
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

/// Stage 3: tile the temporally deduplicated GeoJSONSeq archive into PMTiles via `tippecanoe`.
pub fn run_tippecanoe(geojsonl: &Path, output: &Path, max_zoom: u8) -> Result<()> {
    let t0 = Instant::now();
    if let Some(parent) = output.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    info!(
        input = %geojsonl.display(),
        output = %output.display(),
        max_zoom,
        "Stage 3: building PMTiles via tippecanoe"
    );
    let mut cmd = Command::new("tippecanoe");
    cmd.arg("--force")
        .arg(format!("--output={}", output.display()))
        .arg("--name=ΩSM Historical Grid (2012–present)")
        .arg("--attribution=© OpenStreetMap contributors")
        .arg("--minimum-zoom=0")
        .arg(format!("--maximum-zoom={max_zoom}"))
        .arg("--read-parallel")
        .arg("--reorder")
        .arg("--coalesce")
        .arg("--drop-smallest-as-needed")
        .arg("--maximum-tile-bytes=350000")
        .arg("--drop-rate=1")
        .arg("--simplification=8")
        .arg("--simplify-only-low-zooms")
        .arg("--buffer=8")
        .arg(geojsonl);
    run_command(cmd, "tippecanoe")?;

    let size_bytes = fs::metadata(output).map(|m| m.len()).unwrap_or(0);
    info!(
        output = %output.display(),
        size_mb = format!("{:.2}", size_bytes as f64 / (1024.0 * 1024.0)),
        elapsed_s = t0.elapsed().as_secs(),
        "Completed tippecanoe build"
    );
    Ok(())
}

/// Run the full local history archive pipeline: optional `osmium tags-filter` ->
/// Rust temporal deduplication -> `tippecanoe` PMTiles build.
pub fn run_build(opts: &BuildOpts) -> Result<()> {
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

    let geojsonl = opts.work_dir.join("power-history.geojsonl");
    info!(
        input = %osh_input.display(),
        output = %geojsonl.display(),
        "Stage 2: reconstructing [vf, vt) intervals"
    );
    let stats = run_extract(&osh_input, Some(&geojsonl), opts.extract)?;

    run_tippecanoe(&geojsonl, &opts.output, opts.max_zoom)?;

    info!(
        output = %opts.output.display(),
        lines = stats.emitted.lines,
        points = stats.emitted.points,
        total_elapsed_s = t0.elapsed().as_secs(),
        "History PMTiles pipeline complete"
    );
    Ok(())
}
