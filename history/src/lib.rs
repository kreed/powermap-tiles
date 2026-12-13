mod dedup;
mod extract;
mod pg;
mod pg_copy;
mod pipeline;
mod power;
mod store;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};

use crate::dedup::DEFAULT_START_TS;
use crate::extract::{ExtractOpts, run_extract};
use crate::pg::{apply_history_sql, load_into_postgis};
use crate::pipeline::{BuildOpts, DEFAULT_HISTORY_PBF_URL, run_build};

#[derive(Parser, Debug)]
#[command(name = "powermap-history", version, about)]
pub struct Cli {
    #[command(flatten)]
    pub args: CliArgs,
}

#[derive(Args, Debug)]
pub struct CliArgs {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Args, Debug, Clone, Copy)]
pub struct CommonExtractArgs {
    /// Archive start timestamp in Unix seconds (default: 2012-01-01T00:00:00Z)
    #[arg(long, default_value_t = DEFAULT_START_TS)]
    pub start_ts: u32,

    /// Drop non-live intervals shorter than this duration in seconds (default: 604800 = 7 days)
    #[arg(long, default_value_t = 604_800)]
    pub min_duration_secs: u32,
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
pub enum Command {
    /// End-to-end pipeline: download/osmium -> TSV extraction -> PostGIS staging load & atomic swap
    Build {
        /// Local OSM full-history file (.osh.pbf). Omit to download --input-url automatically.
        #[arg(short, long, env = "HISTORY_PBF_PATH")]
        input: Option<PathBuf>,

        /// Planet history URL downloaded when --input is omitted
        #[arg(long, env = "HISTORY_PBF_URL", default_value = DEFAULT_HISTORY_PBF_URL)]
        input_url: String,

        /// Working directory for downloads, filtered .osh.pbf, and COPY TSVs
        #[arg(long, env = "WORK_DIR", default_value = "/tmp/powermap-history")]
        work_dir: PathBuf,

        /// Path to SQL directory containing `00_helpers.sql`, `04_history_tile_function.sql`, and `history/*.sql`
        #[arg(long, env = "SQL_DIR", default_value = "/app/sql")]
        sql_dir: PathBuf,

        /// PostgreSQL/PostGIS connection URL
        #[arg(long, env = "DATABASE_URL")]
        database_url: String,

        /// Run `osmium tags-filter` on local --input (always enabled when downloading --input-url)
        #[arg(long)]
        filter: bool,

        #[command(flatten)]
        extract: CommonExtractArgs,
    },

    /// Extract temporally deduplicated intervals from an `.osh.pbf` into PostGIS COPY TSV files
    Extract {
        /// Input OSM full-history file (.osh.pbf), ideally pre-filtered with `osmium tags-filter`
        #[arg(short, long)]
        input: PathBuf,

        /// Directory to write `power_*_history.tsv`
        #[arg(short, long, default_value = "/tmp/powermap-history")]
        out_dir: PathBuf,

        #[command(flatten)]
        extract: CommonExtractArgs,
    },

    /// Load extracted TSV files into PostGIS staging tables, build indexes & low-zoom MV, and swap atomically
    Load {
        /// Directory containing `power_*_history.tsv`
        #[arg(long, env = "WORK_DIR", default_value = "/tmp/powermap-history")]
        in_dir: PathBuf,

        /// Path to SQL directory containing `00_helpers.sql`, `04_history_tile_function.sql`, and `history/*.sql`
        #[arg(long, env = "SQL_DIR", default_value = "/app/sql")]
        sql_dir: PathBuf,

        /// PostgreSQL/PostGIS connection URL
        #[arg(long, env = "DATABASE_URL")]
        database_url: String,
    },

    /// Idempotently apply history SQL helpers and `power_history_tile` function
    ApplySql {
        /// Path to SQL directory containing `00_helpers.sql` and `04_history_tile_function.sql`
        #[arg(long, env = "SQL_DIR", default_value = "/app/sql")]
        sql_dir: PathBuf,

        /// PostgreSQL/PostGIS connection URL
        #[arg(long, env = "DATABASE_URL")]
        database_url: String,
    },
}

pub async fn run(cli: CliArgs) -> Result<()> {
    match cli.command {
        Command::Build {
            input,
            input_url,
            work_dir,
            sql_dir,
            database_url,
            filter,
            extract,
        } => {
            run_build(&BuildOpts {
                input,
                input_url,
                work_dir,
                sql_dir,
                database_url,
                filter,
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
        Command::ApplySql {
            sql_dir,
            database_url,
        } => {
            apply_history_sql(&database_url, &sql_dir).await?;
            Ok(())
        }
    }
}
