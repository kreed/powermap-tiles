use std::ffi::OsString;
use std::io;
use std::path::Path;

use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Applet {
    Worker,
    History,
    Multicall,
}

fn resolve_applet(argv0: Option<&OsString>) -> Applet {
    let Some(name) = argv0
        .and_then(|s| Path::new(s).file_name())
        .and_then(|s| s.to_str())
    else {
        return Applet::Multicall;
    };
    match name {
        "powermap-worker" => Applet::Worker,
        "powermap-history" => Applet::History,
        _ => Applet::Multicall,
    }
}

#[derive(Parser, Debug)]
#[command(name = "powermap", version, about)]
struct MulticallCli {
    #[command(subcommand)]
    command: MulticallCommand,
}

#[derive(Subcommand, Debug)]
enum MulticallCommand {
    /// Bootstrap, minutely OSM replication, and low-zoom refresh daemon
    Worker(powermap_worker::CliArgs),
    /// OSM full-history (.osh.pbf) to PostGIS + Martin PMTiles + R2 ETL
    History(powermap_history::CliArgs),
}

fn init_tracing(default_filter: &str, to_stderr: bool) {
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| default_filter.into());
    if to_stderr {
        tracing_subscriber::fmt()
            .with_writer(io::stderr)
            .with_env_filter(env_filter)
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(env_filter).init();
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<OsString> = std::env::args_os().collect();
    match resolve_applet(args.first()) {
        Applet::Worker => {
            init_tracing("powermap_worker=info", false);
            let cli = powermap_worker::Cli::parse_from(args);
            powermap_worker::run(cli.args).await
        }
        Applet::History => {
            init_tracing("powermap_history=info", true);
            let cli = powermap_history::Cli::parse_from(args);
            powermap_history::run(cli.args).await
        }
        Applet::Multicall => match MulticallCli::parse_from(args).command {
            MulticallCommand::Worker(worker_args) => {
                init_tracing("powermap_worker=info", false);
                powermap_worker::run(worker_args).await
            }
            MulticallCommand::History(history_args) => {
                init_tracing("powermap_history=info", true);
                powermap_history::run(history_args).await
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatches_by_argv0_basename() {
        assert_eq!(
            resolve_applet(Some(&OsString::from("/usr/local/bin/powermap-worker"))),
            Applet::Worker
        );
        assert_eq!(
            resolve_applet(Some(&OsString::from("powermap-worker"))),
            Applet::Worker
        );
        assert_eq!(
            resolve_applet(Some(&OsString::from("/usr/local/bin/powermap-history"))),
            Applet::History
        );
        assert_eq!(
            resolve_applet(Some(&OsString::from("powermap-history"))),
            Applet::History
        );
        assert_eq!(
            resolve_applet(Some(&OsString::from("/usr/local/bin/powermap"))),
            Applet::Multicall
        );
        assert_eq!(resolve_applet(None), Applet::Multicall);
    }

    #[test]
    fn parses_multicall_subcommands_and_direct_applets() {
        let m_worker = MulticallCli::try_parse_from([
            "powermap",
            "worker",
            "--database-url",
            "postgres://u:p@h/db",
            "apply-sql",
        ])
        .unwrap();
        assert!(matches!(m_worker.command, MulticallCommand::Worker(_)));

        let direct_worker = powermap_worker::Cli::try_parse_from([
            "powermap-worker",
            "--database-url",
            "postgres://u:p@h/db",
            "refresh-lowzoom",
        ])
        .unwrap();
        assert_eq!(direct_worker.args.database_url, "postgres://u:p@h/db");

        let m_hist = MulticallCli::try_parse_from([
            "powermap",
            "history",
            "export",
            "--database-url",
            "postgres://u:p@h/db",
        ])
        .unwrap();
        assert!(matches!(m_hist.command, MulticallCommand::History(_)));

        let direct_hist = powermap_history::Cli::try_parse_from([
            "powermap-history",
            "export",
            "--database-url",
            "postgres://u:p@h/db",
        ])
        .unwrap();
        assert!(matches!(
            direct_hist.args.command,
            powermap_history::Command::Export { .. }
        ));
    }
}
