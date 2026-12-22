#![deny(unsafe_code)]
//! Mimir: a local proactive agent daemon and CLI.

mod calendar_import;
mod calendar_write;
mod cli;
mod client;
mod commands;
mod context_provider;
mod daemon;
mod delivery;
mod harness_runner;
mod mail_source;
mod server;
mod tools;

use clap::Parser;

#[tokio::main]
async fn main() {
    let cli = cli::Cli::parse();
    init_tracing();
    if let Err(err) = commands::dispatch(cli).await {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

fn init_tracing() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_env("MIMIR_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}
