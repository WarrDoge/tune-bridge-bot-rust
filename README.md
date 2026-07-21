# Tune Bridge Bot (Rust)

Rust port of [tune-bridge-bot-golang](https://github.com/WarrDoge/tune-bridge-bot-golang).
Telegram bot that converts music links between Spotify, YouTube Music, and Apple Music using web scraping. No API keys required (except Telegram Bot Token).

## Features

- Convert music links between 3 major platforms
- 6-layer fallback extraction strategy for Spotify
- Multi-layer extraction for YouTube and Apple Music
- Fuzzy matching (Levenshtein) for search results
- Circuit breaker pattern for platform reliability
- Positive and negative caching (moka, TTL-based)
- DuckDuckGo search fallback for Spotify
- Concurrent semaphore-limited fetch/message dispatch

## Quick Start

### Prerequisites

- Rust 2021 edition (1.70+)
- Telegram Bot Token (get from [@BotFather](https://t.me/botfather))

### Build

```bash
cargo build --release
```

### Run

Set the required env var and run:

```bash
export TELEGRAM_BOT_TOKEN=your_token_here
./target/release/tune-bridge-bot
```

Optional env vars (with defaults):

| Variable | Default | Description |
|---|---|---|
| `BOT_DEBUG` | `false` | Enable debug logging |
| `HEALTH_PORT` | `8080` | Health check HTTP port |

### Test

```bash
cargo test
```

## Project Structure

```
src/
  main.rs          Entry point, config loading, tokio runtime
  bot.rs           Telegram dispatcher, message handler, link sender
  orchestrator.rs  Coordinates multi-platform search
  platform.rs      Spotify / YouTube / Apple Music extraction + search
  infra.rs         Cache, CircuitBreaker, HttpClient, Semaphore
  util.rs          Config, SongInfo, MusicLinks, text normalization, regex
```

## Architecture

- **Orchestrator** dispatches to platform-specific extractors/searchers
- **Extractor** trait: extract song info from a platform URL
- **Searcher** trait: find a song on a platform by artist+title
- **CircuitBreaker**: auto-recovery after configurable timeout
- **Caches**: moka future cache with positive and negative entries

### Extraction layers (Spotify)

1. OEmbed API (official)
2. Legacy OEmbed
3. `__NEXT_DATA__` embedded JSON
4. JSON-LD structured data
5. Open Graph tags
6. Text mirror (configurable, e.g. r.jina.ai)

## License

GNU General Public License v3.0
