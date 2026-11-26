//! Keeps a CalDAV calendar and a Notion database saying the same thing.
//!
//! The shape is deliberately boring: it is a CalDAV client, like the calendar
//! app on a phone. It asks the server "what changed since this token?",
//! applies what comes back to Notion, and only then stores the new token.
//! Nothing reaches into the server's database, so the server's schema stays
//! the server's business.

pub mod mapping;
pub mod notion;
pub mod ports;
pub mod types;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,sqlx=warn".into()),
        )
        .init();
    tracing::info!("notion-bridge: scaffold only, no stage implemented yet");
    Ok(())
}
