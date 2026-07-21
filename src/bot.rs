use std::sync::Arc;
use teloxide::dispatching2::UpdateFilterExt;
use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup, ParseMode, Update, ChatId, Message};
use teloxide::Bot;
use teloxide::dptree;
use teloxide::prelude::*;
use tracing::{info, warn};

use crate::infra::*;
use crate::orchestrator::Orchestrator;
use crate::platform::{AppleMusic, AppleMusicConfig, Spotify, SpotifyConfig, YouTube, YouTubeConfig};
use crate::util::{Config, SongInfo, MusicLinks, md2};

/// The music bot instance
pub struct MusicBot {
    config: Config,
    telegram: Bot,
    http_client: HttpClient,
    orchestrator: Orchestrator,
    fetch_sem: TokioSemaphore,
    msg_sem: TokioSemaphore,
}

impl MusicBot {
    /// Create a new MusicBot instance
    pub async fn new(config: Config) -> Result<Self, String> {
        // Create HTTP client
        let http_client = HttpClient::new(
            config.request_timeout,
            config.retry_attempts,
            config.retry_min_delay,
            config.retry_max_delay,
        )?;

        // Create circuit breakers
        let spotify_breaker = CircuitBreaker::new(
            "Spotify",
            config.circuit_breaker_max_fails,
            config.circuit_breaker_timeout,
        );

        // Create platform implementations
        let spotify = Spotify::new(
            HttpClient::new(
                config.request_timeout,
                config.retry_attempts,
                config.retry_min_delay,
                config.retry_max_delay,
            )?,
            spotify_breaker,
            Cache::new(config.cache_ttl),
            NegativeCache::new(config.negative_cache_ttl),
            SpotifyConfig {
                cache_ttl: config.cache_ttl,
                negative_cache_ttl: config.negative_cache_ttl,
                text_mirror_url: config.text_mirror_url.clone(),
                debug: config.debug,
            },
        );

        let youtube = YouTube::new(
            HttpClient::new(
                config.request_timeout,
                config.retry_attempts,
                config.retry_min_delay,
                config.retry_max_delay,
            )?,
            Cache::new(config.cache_ttl),
            YouTubeConfig {
                cache_ttl: config.cache_ttl,
                debug: config.debug,
            },
        );

        let apple_music = AppleMusic::new(
            HttpClient::new(
                config.request_timeout,
                config.retry_attempts,
                config.retry_min_delay,
                config.retry_max_delay,
            )?,
            Cache::new(config.cache_ttl),
            AppleMusicConfig {
                cache_ttl: config.cache_ttl,
                debug: config.debug,
            },
        );

        let orchestrator = Orchestrator::new(spotify, youtube, apple_music);

        let telegram = Bot::new(&config.telegram_token);

        Ok(Self {
            config: config.clone(),
            telegram,
            http_client,
            orchestrator,
            fetch_sem: TokioSemaphore::new(config.max_concurrent_fetches),
            msg_sem: TokioSemaphore::new(config.max_concurrent_messages),
        })
    }

    /// Run the bot
    pub async fn run(self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let bot = self.telegram.clone();
        let config = Arc::new(self.config);
        let orch = Arc::new(self.orchestrator);
        let fetch_sem = Arc::new(self.fetch_sem);
        let msg_sem = Arc::new(self.msg_sem);

        info!("🎵 Music Link Converter Bot is running...");
        info!("📡 No API keys required - using web scraping!");

        // Build the handler tree using teloxide 0.7 dispatching2 API
        let handler = Update::filter_message()
            .branch(dptree::endpoint({
                move |msg: Message, bot: Bot| {
                    let orch = Arc::clone(&orch);
                    let config = Arc::clone(&config);
                    let fetch_sem = Arc::clone(&fetch_sem);
                    let msg_sem = Arc::clone(&msg_sem);
                    async move {
                        handle_message(
                            msg,
                            bot,
                            &*orch,
                            &*config,
                            &*fetch_sem,
                            &*msg_sem,
                        )
                        .await
                    }
                }
            }));

        teloxide::dispatching2::Dispatcher::builder(bot, handler)
            .build()
            .setup_ctrlc_handler()
            .dispatch()
            .await;

        Ok(())
    }
}

async fn handle_message(
    msg: Message,
    bot: Bot,
    orch: &Orchestrator,
    _config: &Config,
    _fetch_sem: &TokioSemaphore,
    msg_sem: &TokioSemaphore,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let chat_id = msg.chat.id;
    let reply_to_id = msg.id;
    let text = match msg.text() {
        Some(t) => t,
        None => return Ok(()),
    };

    // Handle commands
    if let Some(cmd) = text.strip_prefix('/') {
        match cmd {
            "start" => {
                bot.send_message(chat_id,
                    "🎵 *Welcome to Music Link Converter\\!*\\n\\nSend me a Spotify, YouTube/YouTube Music, or Apple Music link, and I'll find it on all platforms for you\\\\.\\n\\n_No API keys required_"
                )
                .parse_mode(ParseMode::MarkdownV2)
                .reply_to_message_id(reply_to_id)
                .send()
                .await?;
                return Ok(());
            }
            "help" => {
                bot.send_message(chat_id,
                    "📖 *How to use:*\\n\\n1\\\\. Send a music link from Spotify, YouTube/YouTube Music, or Apple Music\\n2\\\\. I'll search for the same song on all platforms\\n3\\\\. Get links for all three services\\\\!\\n\\n*Supported formats:*\\n• Spotify: `https://open\\\\.spotify\\\\.com/track/\\\\.\\\\.\\\\.`\\n• YouTube Music: `https://music\\\\.youtube\\\\.com/watch\\\\?v=\\\\.\\\\.\\\\.`\\n• YouTube: `https://www\\\\.youtube\\\\.com/watch\\\\?v=\\\\.\\\\.\\\\.` or `https://youtu\\\\.be/\\\\.\\\\.\\\\.`\\n• Apple Music: `https://music\\\\.apple\\\\.com/\\\\.\\\\.\\\\.`"
                )
                .parse_mode(ParseMode::MarkdownV2)
                .reply_to_message_id(reply_to_id)
                .send()
                .await?;
                return Ok(());
            }
            _ => {}
        }
    }

    let _permit = msg_sem.acquire().await.map_err(|e| e.to_string())?;

    // Extract song info
    let mut info = match orch.extract_song_info(text).await {
        Ok(Some(info)) => info,
        Ok(None) => {
            bot.send_message(chat_id,
                "❌ Please send a valid *music link* from Spotify, YouTube/YouTube Music, or Apple Music\\\\.'"
            )
            .parse_mode(ParseMode::MarkdownV2)
            .reply_to_message_id(reply_to_id)
            .send()
            .await?;
            return Ok(());
        }
        Err(_) => {
            bot.send_message(chat_id,
                "❌ Please send a valid *music link* from Spotify, YouTube/YouTube Music, or Apple Music\\\\.'"
            )
            .parse_mode(ParseMode::MarkdownV2)
            .reply_to_message_id(reply_to_id)
            .send()
            .await?;
            return Ok(());
        }
    };

    // Send initial response
    let artist_display = if info.artist.trim().is_empty() {
        "Unknown Artist".to_string()
    } else {
        info.artist.clone()
    };

    bot.send_message(
        chat_id,
        format!(
            "🔍 Found: *{}* by *{}*\\n\\nSearching other platforms…",
            md2(&info.title),
            md2(&artist_display),
        ),
    )
    .parse_mode(ParseMode::MarkdownV2)
    .reply_to_message_id(reply_to_id)
    .send()
    .await?;

    // Search on all platforms
    let mut links = orch.find_on_all_platforms(&info).await;

    // Enrich missing artist
    orch.enrich_artist_info(&mut info, &links).await;

    // Check if we found any links
    if links.spotify.is_empty()
        && links.youtube_music.is_empty()
        && links.apple_music.is_empty()
    {
        bot.send_message(chat_id,
            "😕 I couldn't find matches on other platforms\\\\. It might be a regional or rare release\\\\.'"
        )
        .parse_mode(ParseMode::MarkdownV2)
        .reply_to_message_id(reply_to_id)
        .send()
        .await?;
        return Ok(());
    }

    // Send results with inline keyboard
    send_links(&bot, ChatId::Id(chat_id), reply_to_id, &info, &links).await?;

    Ok(())
}

async fn send_links(
    bot: &Bot,
    chat_id: ChatId,
    reply_to_id: i32,
    info: &SongInfo,
    links: &MusicLinks,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let title = md2(&info.title);
    let artist_name = if info.artist.trim().is_empty() {
        "Unknown Artist".to_string()
    } else {
        info.artist.clone()
    };
    let artist = md2(&artist_name);

    let text = format!("✅ *{}* by *{}*\\n🎧 Pick a platform:", title, artist);

    let mut row1: Vec<InlineKeyboardButton> = Vec::new();
    if !links.spotify.is_empty() {
        row1.push(InlineKeyboardButton::url("Spotify".to_string(), links.spotify.parse().map_err(|e: url::ParseError| e.to_string())?));
    }
    if !links.youtube_music.is_empty() {
        row1.push(InlineKeyboardButton::url("YouTube Music".to_string(), links.youtube_music.parse().map_err(|e: url::ParseError| e.to_string())?));
    }
    if !links.apple_music.is_empty() {
        row1.push(InlineKeyboardButton::url("Apple Music".to_string(), links.apple_music.parse().map_err(|e: url::ParseError| e.to_string())?));
    }

    let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();
    if !row1.is_empty() {
        rows.push(row1);
    }
    if !info.original_url.is_empty() && !info.platform.is_empty() {
        let source_label = format!("Source: {}", info.platform);
        rows.push(vec![InlineKeyboardButton::url(source_label, info.original_url.parse().map_err(|e: url::ParseError| e.to_string())?)]);
    }

    let markup = if rows.is_empty() {
        None
    } else {
        Some(InlineKeyboardMarkup::new(rows))
    };

    let mut msg = bot.send_message(chat_id, text)
        .parse_mode(ParseMode::MarkdownV2)
        .reply_to_message_id(reply_to_id);

    if let Some(m) = markup {
        msg = msg.reply_markup(m);
    }

    if let Err(e) = msg.send().await {
        warn!("Failed to send links: {}", e);
    }

    Ok(())
}
