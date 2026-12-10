mod dedup;
mod extract;
mod pg;
mod pg_copy;
mod pipeline;
mod power;
mod r2;
mod store;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};

use crate::dedup::DEFAULT_START_TS;
use crate::extract::{ExtractOpts, run_extract};
use crate::pg::{cleanup_history_tables, load_into_postgis};
use crate::pipeline::{BuildOpts, DEFAULT_HISTORY_PBF_URL, ExportOpts, run_build, run_export};
use crate::r2::{R2UploadArgs, upload_pmtiles};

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
    /// End-to-end pipeline: download/osmium -> TSV extraction -> PostGIS COPY & SQL -> martin cp -> PMTiles -> optional R2 upload
    Build {
        /// Local OSM full-history file (.osh.pbf). Omit to download --input-url automatically.
        #[arg(short, long, env = "HISTORY_PBF_PATH")]
        input: Option<PathBuf>,

        /// Planet history URL downloaded when --input is omitted
        #[arg(long, env = "HISTORY_PBF_URL", default_value = DEFAULT_HISTORY_PBF_URL)]
        input_url: String,

        /// Output PMTiles archive path (default: <work-dir>/power-history.pmtiles)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Working directory for downloads, filtered .osh.pbf, COPY TSVs, and .mbtiles files
        #[arg(long, env = "WORK_DIR", default_value = "/tmp/powermap-history")]
        work_dir: PathBuf,

        /// Path to SQL directory containing `00_helpers.sql` and `history/*.sql`
        #[arg(long, env = "SQL_DIR", default_value = "/app/sql")]
        sql_dir: PathBuf,

        /// PostgreSQL/PostGIS connection URL for ephemeral UNLOGGED tables & Martin export
        #[arg(long, env = "DATABASE_URL")]
        database_url: String,

        /// Run `osmium tags-filter` on local --input (always enabled when downloading --input-url)
        #[arg(long)]
        filter: bool,

        /// Keep ephemeral `power_*_history*` tables in Postgres after export (default: drop)
        #[arg(long, default_value_t = false)]
        keep_tables: bool,

        /// Maximum tile zoom exported by `martin cp`
        #[arg(long, env = "MAX_ZOOM", default_value_t = 10)]
        max_zoom: u8,

        /// Concurrent connections used by `martin cp`
        #[arg(long, env = "CONCURRENCY", default_value_t = 16)]
        concurrency: u16,

        #[command(flatten)]
        extract: CommonExtractArgs,

        #[command(flatten)]
        r2: R2UploadArgs,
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

        /// Path to SQL directory containing `00_helpers.sql` and `history/*.sql`
        #[arg(long, env = "SQL_DIR", default_value = "/app/sql")]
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

    /// Drop ephemeral `power_*_history*` tables and low-zoom MV from PostGIS
    Cleanup {
        /// Path to SQL directory containing `history/04_cleanup.sql`
        #[arg(long, env = "SQL_DIR", default_value = "/app/sql")]
        sql_dir: PathBuf,

        /// PostgreSQL/PostGIS connection URL
        #[arg(long, env = "DATABASE_URL")]
        database_url: String,
    },

    /// Upload an existing PMTiles archive to Cloudflare R2 (S3-compatible multipart upload)
    Upload {
        /// Local PMTiles file path to upload
        #[arg(short, long)]
        file: PathBuf,

        #[command(flatten)]
        r2: R2UploadArgs,
    },
}

pub async fn run(cli: CliArgs) -> Result<()> {
    match cli.command {
        Command::Build {
            input,
            input_url,
            output,
            work_dir,
            sql_dir,
            database_url,
            filter,
            keep_tables,
            max_zoom,
            concurrency,
            extract,
            r2,
        } => {
            // Validate R2 config up front so misconfiguration fails immediately, not after downloading 155 GB.
            let r2 = r2.resolve_optional()?;
            let output = output.unwrap_or_else(|| work_dir.join("power-history.pmtiles"));
            run_build(&BuildOpts {
                input,
                input_url,
                output,
                work_dir,
                sql_dir,
                database_url,
                filter,
                keep_tables,
                max_zoom,
                concurrency,
                extract: extract.into(),
                r2,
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
        Command::Cleanup {
            sql_dir,
            database_url,
        } => cleanup_history_tables(&database_url, &sql_dir).await,
        Command::Upload { file, r2 } => {
            let cfg = r2.resolve_required()?;
            upload_pmtiles(&file, &cfg).await
        }
    }
}
