//! iCloud MCP server: Mail (IMAP/SMTP), Calendar (CalDAV) and Contacts
//! (CardDAV) over stdio.

mod calendar;
mod config;
mod contacts;
mod contentline;
mod dav;
mod email;
mod error;
mod server;
mod util;

use rmcp::{ServiceExt, transport::stdio};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // stdout carries JSON-RPC, so all logging goes to stderr.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_env_filter(
            EnvFilter::try_from_env("ICLOUD_MCP_LOG").unwrap_or_else(|_| EnvFilter::new("icloud_mcp=info,rmcp=warn")),
        )
        .init();

    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("failed to install the TLS crypto provider"))?;

    let cfg = config::Config::from_env();
    tracing::info!(
        "icloud-mcp v{} starting; credentials {}; time zone {}",
        env!("CARGO_PKG_VERSION"),
        if cfg.credentials.is_some() { "configured" } else { "NOT configured" },
        cfg.timezone
    );

    let service = server::ICloudServer::new(cfg).serve(stdio()).await?;
    tokio::select! {
        r = service.waiting() => { r?; }
        _ = tokio::signal::ctrl_c() => tracing::info!("interrupted, shutting down"),
    }
    Ok(())
}
