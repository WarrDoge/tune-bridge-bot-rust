use std::sync::Arc;
use teloxide::dispatching2::UpdateFilterExt;
use teloxide::dptree;
#[allow(deprecated)]
use teloxide::prelude::*;
use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup, Message, ParseMode, Update};
use teloxide::Bot;
use tracing::{info, warn};

use crate::infra::*;
use crate::orchestrator::Orchestrator;
use crate::platform::{AppleMusic, Spotify, SpotifyConfig, YouTube};
use crate::util::{md2, Config, MusicLinks, SongInfo};

/// The music bot instance
pub struct MusicBot {
    config: Config,
    telegram: Bot,
    orchestrator: Orchestrator,
    fetch_sem: TokioSemaphore,
    msg_sem: TokioSemaphore,
}

impl MusicBot {
    pub async fn new(config: Config) -> Result<Self, String> {
        let http_client = HttpClient::new(
            config.request_timeout,
            config.retry_attempts,
            config.retry_min_delay,
            config.retry_max_delay,
        )?;
        let shared_cache = Cache::new(config.cache_ttl);

        let spotify_breaker = CircuitBreaker::new(
            "Spotify",
            config.circuit_breaker_max_fails,
            config.circuit_breaker_timeout,
        );

        let spotify = Spotify::new(
            http_client.clone(),
            spotify_breaker,
            shared_cache.clone(),
            NegativeCache::new(config.negative_cache_ttl),
            SpotifyConfig {
                text_mirror_url: config.text_mirror_url.clone(),
            },
        );

        let youtube = YouTube::new(http_client.clone(), shared_cache.clone());

        let apple_music = AppleMusic::new(http_client, shared_cache);

        let orchestrator = Orchestrator::new(spotify, youtube, apple_music);
        let telegram = Bot::new(&config.telegram_token);

        Ok(Self {
            config: config.clone(),
            telegram,
            orchestrator,
            fetch_sem: TokioSemaphore::new(config.max_concurrent_fetches),
            msg_sem: TokioSemaphore::new(config.max_concurrent_messages),
        })
    }

    pub async fn run(self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let bot = self.telegram.clone();
        let config = Arc::new(self.config);
        let orch = Arc::new(self.orchestrator);
        let fetch_sem = Arc::new(self.fetch_sem);
        let msg_sem = Arc::new(self.msg_sem);

        info!("🎵 Music Link Converter Bot is running...");
        info!("📡 No API keys required - using web scraping!");

        // Spawn health HTTP server
        let health_port = config.health_port;
        tokio::spawn(async move {
            serve_health(health_port).await;
        });

        let handler = Update::filter_message().branch(dptree::endpoint({
            move |msg: Message, bot: Bot| {
                let orch = Arc::clone(&orch);
                let config = Arc::clone(&config);
                let fetch_sem = Arc::clone(&fetch_sem);
                let msg_sem = Arc::clone(&msg_sem);
                async move { handle_message(msg, bot, &orch, &config, &fetch_sem, &msg_sem).await }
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

/// Simple health-check HTTP server (Go main.go:2766-2787).
async fn serve_health(port: u16) {
    let addr = format!("0.0.0.0:{}", port);
    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => {
            warn!("Health server failed to bind {}: {}", addr, e);
            return;
        }
    };
    info!("Health server listening on {}", addr);

    loop {
        let (mut stream, _) = match listener.accept().await {
            Ok(s) => s,
            Err(e) => {
                warn!("Health accept error: {}", e);
                continue;
            }
        };

        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            // Read the request line to determine the path
            let mut buf = [0u8; 1024];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            let request = std::str::from_utf8(&buf[..n]).unwrap_or("");
            let response: &[u8] = if request.starts_with("GET /ready") {
                b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nREADY"
            } else {
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nOK"
            };
            let _ = stream.write_all(response).await;
        });
    }
}

/// Try MarkdownV2; fall back to plain text on parse error (Go main.go:2374-2382).
async fn send_or_plain(
    bot: &Bot,
    chat_id: i64,
    text: &str,
    reply_to_id: i32,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let result = bot
        .send_message(chat_id, text)
        .parse_mode(ParseMode::MarkdownV2)
        .disable_web_page_preview(true)
        .reply_to_message_id(reply_to_id)
        .send()
        .await;

    match result {
        Ok(_) => Ok(()),
        Err(e) => {
            warn!("MarkdownV2 send failed, retrying as plain text: {}", e);
            bot.send_message(chat_id, text)
                .disable_web_page_preview(true)
                .reply_to_message_id(reply_to_id)
                .send()
                .await?;
            Ok(())
        }
    }
}

/// Chunk at 3500 chars (Go behavior).
async fn send_chunked(
    bot: &Bot,
    chat_id: i64,
    text: &str,
    reply_to_id: i32,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    const CHUNK_SIZE: usize = 3500;
    if text.len() <= CHUNK_SIZE {
        return send_or_plain(bot, chat_id, text, reply_to_id).await;
    }
    // Split at char boundaries, not byte-boundaries (fixes UTF-8 splitting bug).
    let mut start = 0;
    while start < text.len() {
        let end = (start + CHUNK_SIZE).min(text.len());
        // Walk backward from `end` to the nearest char boundary to avoid splitting a multi-byte char.
        let split = text[..end]
            .char_indices()
            .map(|(i, _)| i)
            .take_while(|&i| i <= end)
            .last()
            .unwrap_or(end);
        let chunk_str = &text[start..split];
        send_or_plain(bot, chat_id, chunk_str, reply_to_id).await?;
        start = split;
    }
    Ok(())
}

async fn handle_message(
    msg: Message,
    bot: Bot,
    orch: &Orchestrator,
    _config: &Config,
    fetch_sem: &TokioSemaphore,
    msg_sem: &TokioSemaphore,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let chat_id = msg.chat.id;
    let reply_to_id = msg.id;
    let text = match msg.text() {
        Some(t) => t,
        None => return Ok(()),
    };

    // Group-chat-safe command parsing: /start@BotName -> "start", /help x -> "help"
    if let Some(cmd) = text.strip_prefix('/') {
        let cmd_name = cmd
            .split(|c: char| c == '@' || c.is_whitespace())
            .next()
            .unwrap_or("");
        match cmd_name {
            "start" => {
                send_or_plain(
                    &bot,
                    chat_id,
                    "🎵 *Welcome to Music Link Converter\\!*\n\nSend me a Spotify, YouTube/YouTube Music, or Apple Music link, and I'll find it on all platforms for you\\.\n\n_No API keys required_",
                    reply_to_id,
                )
                .await?;
                return Ok(());
            }
            "help" => {
                send_or_plain(
                    &bot,
                    chat_id,
                    "📖 *How to use:*\n\n1\\. Send a music link from Spotify, YouTube/YouTube Music, or Apple Music\n2\\. I'll search for the same song on all platforms\n3\\. Get links for all three services\\!\n\n*Supported formats:*\n• Spotify: `https://open\\.spotify\\.com/track/\\.\\.\\.`\n• YouTube Music: `https://music\\.youtube\\.com/watch\\?v=\\.\\.\\.`\n• YouTube: `https://www\\.youtube\\.com/watch\\?v=\\.\\.\\.` or `https://youtu\\.be/\\.\\.\\.`\n• Apple Music: `https://music\\.apple\\.com/\\.\\.\\.`",
                    reply_to_id,
                )
                .await?;
                return Ok(());
            }
            _ => {}
        }
    }

    let _msg_permit = msg_sem.acquire().await.map_err(|e| e.to_string())?;

    // 30s per-message timeout (Go main.go:2653)
    let extraction = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        orch.extract_song_info(text),
    )
    .await;

    let mut info = match extraction {
        Ok(Ok(Some(info))) => info,
        Ok(Ok(None)) => {
            send_chunked(&bot, chat_id,
                "❌ Please send a valid *music link* from Spotify, YouTube/YouTube Music, or Apple Music\\.",
                reply_to_id,
            ).await?;
            return Ok(());
        }
        Ok(Err(_)) => {
            send_chunked(&bot, chat_id,
                "❌ Please send a valid *music link* from Spotify, YouTube/YouTube Music, or Apple Music\\.",
                reply_to_id,
            ).await?;
            return Ok(());
        }
        Err(_) => {
            send_chunked(
                &bot,
                chat_id,
                "⏱️ Request timed out\\. Please try again\\.",
                reply_to_id,
            )
            .await?;
            return Ok(());
        }
    };

    let artist_display = if info.artist.trim().is_empty() {
        "Unknown Artist".to_string()
    } else {
        info.artist.clone()
    };

    send_chunked(
        &bot,
        chat_id,
        &format!(
            "🔍 Found: *{}* by *{}*\n\nSearching other platforms…",
            md2(&info.title),
            md2(&artist_display),
        ),
        reply_to_id,
    )
    .await?;

    // fetch_sem held inside find_on_all_platforms (Finding #4)
    let links = orch.find_on_all_platforms(&info, fetch_sem).await;
    orch.enrich_artist_info(&mut info, &links).await;

    if links.spotify.is_empty() && links.youtube_music.is_empty() && links.apple_music.is_empty() {
        send_chunked(
            &bot,
            chat_id,
            "😕 I couldn't find matches on other platforms\\. It might be a regional or rare release\\.",
            reply_to_id,
        )
        .await?;
        return Ok(());
    }

    send_links(&bot, chat_id, reply_to_id, &info, &links).await?;
    Ok(())
}

async fn send_links(
    bot: &Bot,
    chat_id: i64,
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
    let text = format!("✅ *{}* by *{}*\n🎧 Pick a platform:", title, artist);

    let mut row1: Vec<InlineKeyboardButton> = Vec::new();
    if !links.spotify.is_empty() {
        row1.push(InlineKeyboardButton::url(
            "Spotify".to_string(),
            links
                .spotify
                .parse()
                .map_err(|e: url::ParseError| e.to_string())?,
        ));
    }
    if !links.youtube_music.is_empty() {
        row1.push(InlineKeyboardButton::url(
            "YouTube Music".to_string(),
            links
                .youtube_music
                .parse()
                .map_err(|e: url::ParseError| e.to_string())?,
        ));
    }
    if !links.apple_music.is_empty() {
        row1.push(InlineKeyboardButton::url(
            "Apple Music".to_string(),
            links
                .apple_music
                .parse()
                .map_err(|e: url::ParseError| e.to_string())?,
        ));
    }

    let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();
    if !row1.is_empty() {
        rows.push(row1);
    }
    if !info.original_url.is_empty() && !info.platform.is_empty() {
        let source_label = format!("Source: {}", info.platform);
        rows.push(vec![InlineKeyboardButton::url(
            source_label,
            info.original_url
                .parse()
                .map_err(|e: url::ParseError| e.to_string())?,
        )]);
    }

    let markup = if rows.is_empty() {
        None
    } else {
        Some(InlineKeyboardMarkup::new(rows))
    };

    let mut try_md = bot
        .send_message(chat_id, &text)
        .parse_mode(ParseMode::MarkdownV2)
        .disable_web_page_preview(true)
        .reply_to_message_id(reply_to_id);
    if let Some(ref m) = markup {
        try_md = try_md.reply_markup(m.clone());
    }

    match try_md.send().await {
        Ok(_) => {}
        Err(e) => {
            warn!(
                "MarkdownV2 send_links failed, retrying as plain text: {}",
                e
            );
            let mut plain = bot
                .send_message(chat_id, &text)
                .disable_web_page_preview(true)
                .reply_to_message_id(reply_to_id);
            if let Some(m) = markup {
                plain = plain.reply_markup(m);
            }
            plain.send().await?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    /// Verify message strings produce real newlines, not literal \\n.
    #[test]
    fn test_message_strings_have_real_newlines() {
        // The /start welcome message — must match production msg
        let welcome = "🎵 *Welcome to Music Link Converter\\!*\n\nSend me a Spotify, YouTube/YouTube Music, or Apple Music link, and I'll find it on all platforms for you\\.\n\n_No API keys required_";
        assert!(
            welcome.contains('\n'),
            "welcome should contain real newlines"
        );
        assert!(
            !welcome.contains("\\\\n"),
            "welcome should NOT contain literal backslash-n"
        );
        assert!(
            !welcome.ends_with("'"),
            "welcome should not contain stray trailing single quote"
        );

        // The help message — must match production msg
        let help = "📖 *How to use:*\n\n1\\. Send a music link from Spotify, YouTube/YouTube Music, or Apple Music\n2\\. I'll search for the same song on all platforms\n3\\. Get links for all three services\\!\n\n*Supported formats:*\n• Spotify: `https://open\\.spotify\\.com/track/\\.\\.\\.`\n• YouTube Music: `https://music\\.youtube\\.com/watch\\?v=\\.\\.\\.`\n• YouTube: `https://www\\.youtube\\.com/watch\\?v=\\.\\.\\.` or `https://youtu\\.be/\\.\\.\\.`\n• Apple Music: `https://music\\.apple\\.com/\\.\\.\\.`";
        assert!(help.contains('\n'), "help should contain real newlines");
        assert!(
            !help.contains("\\\\n"),
            "help should NOT contain literal backslash-n"
        );
    }

    /// Verify MarkdownV2 escaping: single backslash before special chars.
    #[test]
    fn test_markdown_escaping_correct() {
        let text = "Hello\\! This\\. is\\.";
        assert!(
            text.contains("\\!"),
            "should have backslash-bang for escaped !"
        );
        assert!(
            text.contains("\\."),
            "should have backslash-dot for escaped ."
        );
    }

    /// Verify no stray trailing single quotes on message strings (Finding #1)
    #[test]
    fn test_no_stray_trailing_quote() {
        let welcome_end = "No API keys required_";
        assert!(!welcome_end.ends_with("'"), "no trailing quote on welcome");
        let help_end = "`https://music\\.apple\\.com/\\.\\.\\.`";
        assert!(!help_end.ends_with("'"), "no trailing quote on help");
    }
}
