use anyhow::Result;
use clap::Parser;
use powermap::worker;

#[tokio::main]
async fn main() -> Result<()> {
    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| "powermap=info,powermap_worker=info".into());
    tracing_subscriber::fmt().with_env_filter(env_filter).init();

    let cli = worker::Cli::parse();
    worker::run(cli.args).await
}
