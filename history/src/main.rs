mod dedup;
mod extract;
mod geojson;
mod pipeline;
mod power;
mod store;

use std::io;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};

use crate::dedup::DEFAULT_START_TS;
use crate::extract::{ExtractOpts, run_extract};
use crate::pipeline::{BuildOpts, run_build};

#[derive(Parser, Debug)]
#[command(name = "powermap-history", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Args, Debug, Clone, Copy)]
struct CommonExtractArgs {
    /// Archive start timestamp in Unix seconds (default: 2012-01-01T00:00:00Z)
    #[arg(long, default_value_t = DEFAULT_START_TS)]
    start_ts: u32,

    /// Drop non-live intervals shorter than this duration in seconds (default: 604800 = 7 days)
    #[arg(long, default_value_t = 604_800)]
    min_duration_secs: u32,
}

impl From<CommonExtractArgs> for ExtractOpts {
    fn from(a: CommonExtractArgs) -> Self {
        Self {
            start_ts: a.start_ts,
            min_duration_secs: a.min_duration_secs,
        }
    }
}

#[derive(Subcommand, Debug)]
enum Command {
    /// End-to-end pipeline: optional `osmium tags-filter` -> temporal extraction -> `tippecanoe` PMTiles
    Build {
        /// Input OSM full-history file (.osh.pbf or .osh.xml when paired with --filter)
        #[arg(short, long)]
        input: PathBuf,

        /// Output PMTiles archive path (default: <work-dir>/power-history.pmtiles)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Working directory for intermediate filtered .osh.pbf and .geojsonl files
        #[arg(long, env = "WORK_DIR", default_value = "/tmp/powermap-history")]
        work_dir: PathBuf,

        /// Run `osmium tags-filter` first (required when input is an unfiltered planet history)
        #[arg(long)]
        filter: bool,

        /// Maximum tile zoom passed to tippecanoe
        #[arg(long, env = "MAX_ZOOM", default_value_t = 10)]
        max_zoom: u8,

        #[command(flatten)]
        extract: CommonExtractArgs,
    },

    /// Extract temporally deduplicated GeoJSONSeq features from an `.osh.pbf` file
    Extract {
        /// Input OSM full-history file (.osh.pbf), ideally pre-filtered with `osmium tags-filter`
        #[arg(short, long)]
        input: PathBuf,

        /// Output newline-delimited GeoJSON path (omit or "-" for stdout)
        #[arg(short, long)]
        output: Option<PathBuf>,

        #[command(flatten)]
        extract: CommonExtractArgs,
    },
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "powermap_history=info".into()),
        )
        .init();

    match Cli::parse().command {
        Command::Build {
            input,
            output,
            work_dir,
            filter,
            max_zoom,
            extract,
        } => {
            let output = output.unwrap_or_else(|| work_dir.join("power-history.pmtiles"));
            run_build(&BuildOpts {
                input,
                output,
                work_dir,
                filter,
                max_zoom,
                extract: extract.into(),
            })
        }
        Command::Extract {
            input,
            output,
            extract,
        } => {
            run_extract(&input, output.as_deref(), extract.into())?;
            Ok(())
        }
    }
}
