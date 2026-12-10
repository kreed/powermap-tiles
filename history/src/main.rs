mod dedup;
mod extract;
mod pg;
mod pg_copy;
mod pipeline;
mod power;
mod store;

use std::io;
use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};

use crate::dedup::DEFAULT_START_TS;
use crate::extract::{ExtractOpts, run_extract};
use crate::pg::load_into_postgis;
use crate::pipeline::{BuildOpts, ExportOpts, run_build, run_export};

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
    /// End-to-end pipeline: optional `osmium` -> TSV extraction -> PostGIS COPY & SQL -> `martin cp` -> PMTiles
    Build {
        /// Input OSM full-history file (.osh.pbf or .osh.xml when paired with --filter)
        #[arg(short, long)]
        input: PathBuf,

        /// Output PMTiles archive path (default: <work-dir>/power-history.pmtiles)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Working directory for intermediate filtered .osh.pbf, COPY TSVs, and .mbtiles files
        #[arg(long, env = "WORK_DIR", default_value = "/tmp/powermap-history")]
        work_dir: PathBuf,

        /// Path to repository SQL directory containing `00_helpers.sql` and `history/*.sql`
        #[arg(long, env = "SQL_DIR", default_value = "sql")]
        sql_dir: PathBuf,

        /// PostgreSQL/PostGIS connection URL for ephemeral history load & Martin export
        #[arg(long, env = "DATABASE_URL")]
        database_url: String,

        /// Run `osmium tags-filter` first (required when input is an unfiltered planet history)
        #[arg(long)]
        filter: bool,

        /// Maximum tile zoom exported by `martin cp`
        #[arg(long, env = "MAX_ZOOM", default_value_t = 10)]
        max_zoom: u8,

        /// Concurrent connections used by `martin cp`
        #[arg(long, env = "CONCURRENCY", default_value_t = 16)]
        concurrency: u16,

        #[command(flatten)]
        extract: CommonExtractArgs,
    },

    /// Extract temporally deduplicated intervals from an `.osh.pbf` into PostGIS COPY TSV files
    Extract {
        /// Input OSM full-history file (.osh.pbf), ideally pre-filtered with `osmium tags-filter`
        #[arg(short, long)]
        input: PathBuf,

        /// Directory to write `power_line_history.tsv` and `power_point_history.tsv`
        #[arg(short, long, default_value = "/tmp/powermap-history")]
        out_dir: PathBuf,

        #[command(flatten)]
        extract: CommonExtractArgs,
    },

    /// Load extracted TSV files into PostGIS, build indexes & low-zoom MV, and install `power_history_tile`
    Load {
        /// Directory containing `power_line_history.tsv` and `power_point_history.tsv`
        #[arg(long, env = "WORK_DIR", default_value = "/tmp/powermap-history")]
        in_dir: PathBuf,

        /// Path to repository SQL directory containing `00_helpers.sql` and `history/*.sql`
        #[arg(long, env = "SQL_DIR", default_value = "sql")]
        sql_dir: PathBuf,

        /// PostgreSQL/PostGIS connection URL
        #[arg(long, env = "DATABASE_URL")]
        database_url: String,
    },

    /// Export tiles from PostGIS `power_history_tile` via `martin cp` + `pmtiles convert`
    Export {
        /// PostgreSQL/PostGIS connection URL
        #[arg(long, env = "DATABASE_URL")]
        database_url: String,

        /// Working directory for temporary `martin-history.yaml` and `.mbtiles`
        #[arg(long, env = "WORK_DIR", default_value = "/tmp/powermap-history")]
        work_dir: PathBuf,

        /// Output PMTiles archive path (default: <work-dir>/power-history.pmtiles)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Maximum tile zoom exported by `martin cp`
        #[arg(long, env = "MAX_ZOOM", default_value_t = 10)]
        max_zoom: u8,

        /// Concurrent connections used by `martin cp`
        #[arg(long, env = "CONCURRENCY", default_value_t = 16)]
        concurrency: u16,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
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
            sql_dir,
            database_url,
            filter,
            max_zoom,
            concurrency,
            extract,
        } => {
            let output = output.unwrap_or_else(|| work_dir.join("power-history.pmtiles"));
            run_build(&BuildOpts {
                input,
                output,
                work_dir,
                sql_dir,
                database_url,
                filter,
                max_zoom,
                concurrency,
                extract: extract.into(),
            })
            .await
        }
        Command::Extract {
            input,
            out_dir,
            extract,
        } => {
            run_extract(&input, &out_dir, extract.into())?;
            Ok(())
        }
        Command::Load {
            in_dir,
            sql_dir,
            database_url,
        } => {
            load_into_postgis(&database_url, &sql_dir, &in_dir).await?;
            Ok(())
        }
        Command::Export {
            database_url,
            work_dir,
            output,
            max_zoom,
            concurrency,
        } => {
            let output = output.unwrap_or_else(|| work_dir.join("power-history.pmtiles"));
            run_export(&ExportOpts {
                database_url,
                work_dir,
                output,
                max_zoom,
                concurrency,
            })
        }
    }
}
