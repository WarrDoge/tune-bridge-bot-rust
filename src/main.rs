mod bot;
mod infra;
mod orchestrator;
mod platform;
mod util;

use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    // Initialize logging
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    // Load configuration
    let config = match util::Config::from_env() {
        Ok(cfg) => cfg,
        Err(e) => {
            tracing::error!("❌ Configuration error: {}", e);
            std::process::exit(1);
        }
    };

    // Create and run the bot
    match bot::MusicBot::new(config).await {
        Ok(music_bot) => {
            if let Err(e) = music_bot.run().await {
                tracing::error!("❌ Bot error: {}", e);
                std::process::exit(1);
            }
        }
        Err(e) => {
            tracing::error!("❌ Failed to create bot: {}", e);
            std::process::exit(1);
        }
    }

    tracing::info!("✅ Bot shut down successfully");
}
