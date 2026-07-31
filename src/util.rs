use serde::{Deserialize, Serialize};
use std::time::Duration;

/// Main configuration for the music bot
#[derive(Debug, Clone)]
pub struct Config {
    pub telegram_token: String,
    #[allow(dead_code)]
    pub debug: bool,
    pub max_concurrent_fetches: usize,
    pub max_concurrent_messages: usize,
    pub request_timeout: Duration,
    pub retry_attempts: u32,
    pub retry_min_delay: Duration,
    pub retry_max_delay: Duration,
    pub cache_ttl: Duration,
    pub negative_cache_ttl: Duration,
    pub fuzzy_match_threshold: f64,
    pub circuit_breaker_max_fails: u32,
    pub circuit_breaker_timeout: Duration,
    pub text_mirror_url: String,
    pub health_port: u16,
}

impl Config {
    /// Load configuration from environment variables with sensible defaults
    pub fn from_env() -> Result<Self, String> {
        let telegram_token = std::env::var("TELEGRAM_BOT_TOKEN")
            .map_err(|_| "TELEGRAM_BOT_TOKEN environment variable is required".to_string())?;

        if telegram_token.trim().is_empty() {
            return Err("TELEGRAM_BOT_TOKEN must not be empty".to_string());
        }

        let config = Config {
            telegram_token,
            debug: env_bool("BOT_DEBUG", false),
            max_concurrent_fetches: 8,
            max_concurrent_messages: 32,
            request_timeout: Duration::from_secs(12),
            retry_attempts: 2,
            retry_min_delay: Duration::from_millis(150),
            retry_max_delay: Duration::from_millis(350),
            cache_ttl: Duration::from_secs(24 * 3600),
            negative_cache_ttl: Duration::from_secs(5 * 60),
            fuzzy_match_threshold: 0.7,
            circuit_breaker_max_fails: 5,
            circuit_breaker_timeout: Duration::from_secs(60),
            text_mirror_url: "https://r.jina.ai/".to_string(),
            health_port: env_parse("HEALTH_PORT", 8080u16),
        };

        config.validate()?;
        Ok(config)
    }

    /// Validate config values: range checks matching Go main.go:128-162 semantics.
    pub fn validate(&self) -> Result<(), String> {
        if self.max_concurrent_fetches == 0 {
            return Err("max_concurrent_fetches must be >= 1".to_string());
        }
        if self.max_concurrent_messages == 0 {
            return Err("max_concurrent_messages must be >= 1".to_string());
        }
        if self.request_timeout < Duration::from_secs(1) {
            return Err("request_timeout must be >= 1s".to_string());
        }
        if self.cache_ttl < Duration::from_secs(60) {
            return Err("cache_ttl must be >= 60s".to_string());
        }
        if self.negative_cache_ttl < Duration::from_secs(10) {
            return Err("negative_cache_ttl must be >= 10s".to_string());
        }
        if self.circuit_breaker_max_fails < 1 {
            return Err("circuit_breaker_max_fails must be >= 1".to_string());
        }
        if self.circuit_breaker_timeout < Duration::from_secs(1) {
            return Err("circuit_breaker_timeout must be >= 1s".to_string());
        }
        if self.fuzzy_match_threshold < 0.0 || self.fuzzy_match_threshold > 1.0 {
            return Err("fuzzy_match_threshold must be in [0.0, 1.0]".to_string());
        }
        Ok(())
    }
}

fn env_bool(key: &str, default: bool) -> bool {
    match std::env::var(key) {
        Ok(v) => match v.trim().to_lowercase().as_str() {
            "1" | "true" | "yes" | "y" => true,
            "0" | "false" | "no" | "n" => false,
            _ => default,
        },
        Err(_) => default,
    }
}

fn env_parse<T: std::str::FromStr>(key: &str, default: T) -> T {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

// ============================================================================
// DATA TYPES
// ============================================================================

/// Metadata about a song extracted from a platform
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SongInfo {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub platform: String,
    pub original_url: String,
}

impl SongInfo {
    #[allow(dead_code)]
    pub fn display(&self) -> String {
        let artist = if self.artist.trim().is_empty() {
            "Unknown Artist"
        } else {
            &self.artist
        };
        format!("{} by {}", self.title, artist)
    }
}

/// Links for a song across different platforms
#[derive(Debug, Clone, Default)]
pub struct MusicLinks {
    pub spotify: String,
    pub youtube_music: String,
    pub apple_music: String,
}

// ============================================================================
// TEXT NORMALIZATION
// ============================================================================

use regex::Regex;
use std::sync::LazyLock;

pub(crate) static RE_PAREN_BLOCK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*[\(\[][^\)\]]*[\)\]]").unwrap());
pub(crate) static RE_FEAT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\s*(feat\.?|featuring)\s+[-–—·,]*[^-–—·,]+").unwrap());
pub(crate) static RE_MID_DOT_SEP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*[·•]\s*").unwrap());
pub(crate) static RE_DASH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s*[-–—]\s*").unwrap());
pub(crate) static RE_APPLE_MUSIC_SUFFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\s+(?:on|в|у|na|en|sur|su|auf|no|em|di|de|a)\s+apple\s*music").unwrap()
});
pub(crate) static RE_PLATFORM_NAMES: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:apple\s*music|spotify|youtube(?:\s*music)?)\b").unwrap()
});
pub(crate) static RE_VEVO: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)VEVO$").unwrap());
pub(crate) static RE_OFFICIAL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)Official$").unwrap());
pub(crate) static RE_CAMEL_CASE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"([a-z])([A-Z])").unwrap());

// Spotify patterns
pub static RE_SPOTIFY_TRACK: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|/)(?:intl-[a-z]{2}/)?track/([A-Za-z0-9]+)").unwrap());
pub static RE_SPOTIFY_ALBUM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|/)(?:intl-[a-z]{2}/)?album/([A-Za-z0-9]+)").unwrap());
pub static RE_SPOTIFY_URI: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"spotify:track:([A-Za-z0-9]+)").unwrap());
pub(crate) static RE_NEXT_DATA: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"<script id="__NEXT_DATA__" type="application/json">(.+?)</script>"#).unwrap()
});

// Search patterns
pub static RE_FIRST_URL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"https?://[^\s]+").unwrap());

/// Create a normalized search query from artist and title
pub fn normalize_query(artist: &str, title: &str) -> String {
    let clean = |s: &str| -> String {
        let s = RE_PAREN_BLOCK.replace_all(s, "");
        let s = RE_FEAT.replace_all(&s, "");
        let s = s.to_lowercase();
        let s = s.replace('\u{00A0}', " ");
        let s = RE_APPLE_MUSIC_SUFFIX.replace_all(&s, "");
        let s = RE_PLATFORM_NAMES.replace_all(&s, "").to_string();

        let fancy = [
            '\u{00AB}', '\u{00BB}', '\u{201C}', '\u{201D}', '\u{201E}', '\u{2019}', '\u{2018}',
        ];
        let s = fancy.into_iter().fold(s, |acc, c| acc.replace(c, ""));

        let s = s
            .replace(" - single", "")
            .replace(" - ep", "")
            .replace(" - album", "")
            .replace(" – single", "")
            .replace(" – ep", "")
            .replace(" remastered", "")
            .replace(" - remaster", "")
            .replace(" remaster", "")
            .replace(" - radio edit", "")
            .replace(" radio edit", "")
            .replace(" official video", "")
            .replace(" lyric video", "")
            .replace(" lyrics", "");

        s.split_whitespace().collect::<Vec<_>>().join(" ")
    };

    let a = clean(artist);
    let t = clean(title);
    format!("{} {}", a, t).trim().to_string()
}

/// Normalize a string for fuzzy matching
pub fn normalize_for_match(s: &str) -> String {
    let s = s.to_lowercase();
    let s = RE_PAREN_BLOCK.replace_all(&s, "");
    let s = s
        .replace(['-', '—', '–', '·', '.', ',', '!', '?', '/'], " ")
        .replace('&', " and ")
        .replace(['\'', '"'], " ");

    let fancy = [
        '\u{00AB}', '\u{00BB}', '\u{201C}', '\u{201D}', '\u{201E}', '\u{2019}', '\u{2018}',
    ];
    let s = fancy.iter().fold(s, |acc, &c| acc.replace(c, ""));

    let s = RE_PLATFORM_NAMES.replace_all(&s, "");
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Remove platform-specific noise from a string
pub fn clean_platform_noise(s: &str) -> String {
    let s = s.replace('\u{00A0}', " ");
    let s = RE_APPLE_MUSIC_SUFFIX.replace_all(&s, "");
    let s = RE_PLATFORM_NAMES.replace_all(&s, "").to_string();
    let fancy = [
        '\u{00AB}', '\u{00BB}', '\u{201C}', '\u{201D}', '\u{201E}', '\u{2019}', '\u{2018}',
    ];
    let s = fancy.into_iter().fold(s, |acc, c| acc.replace(c, ""));
    s.trim().to_string()
}

/// Clean both title and artist
pub fn clean_title_artist(title: &str, artist: &str) -> (String, String) {
    (clean_platform_noise(title), clean_platform_noise(artist))
}

/// Clean YouTube-specific info from title and artist
pub fn clean_youtube_info(title: &str, artist: &str) -> (String, String) {
    let artist = artist.strip_suffix(" - Topic").unwrap_or(artist);
    let artist = RE_VEVO.replace_all(artist, "");
    let artist = RE_OFFICIAL.replace_all(&artist, "");
    let artist = RE_CAMEL_CASE.replace_all(&artist, "$1 $2");
    let artist = artist.trim().to_string();

    // Remove artist prefix from title
    let title = if !artist.is_empty() {
        let prefix = artist.to_lowercase() + " - ";
        if title.to_lowercase().starts_with(&prefix) {
            title[prefix.len()..].to_string()
        } else {
            title.to_string()
        }
    } else {
        title.to_string()
    };

    (title.trim().to_string(), artist)
}

/// Check if a string looks like an album name
pub fn is_albumish(s: &str) -> bool {
    let ls = s.trim().to_lowercase();
    if ls.is_empty() {
        return false;
    }
    let hints = [
        "original soundtrack",
        "soundtrack",
        "ost",
        "score",
        "music from",
        "season ",
        " vol.",
        " volume ",
        ":",
    ];
    hints.iter().any(|h| ls.contains(h))
}

/// Check if a string looks like a list of artists
pub fn looks_like_artist_list(s: &str) -> bool {
    let ls = s.trim().to_lowercase();
    if ls.is_empty() {
        return false;
    }
    (ls.contains(',')
        || ls.contains(" & ")
        || ls.contains(" and ")
        || ls.contains(" feat")
        || ls.contains(" featuring "))
        && !ls.contains(':')
        && !ls.contains('-')
}

/// Calculate similarity score between two strings (0.0 to 1.0)
/// KEEP: fuzzy matching utility used in tests, available for runtime scoring.
#[allow(dead_code)]
pub fn calculate_similarity(s1: &str, s2: &str) -> f64 {
    if s1.is_empty() || s2.is_empty() {
        return 0.0;
    }

    let n1 = normalize_for_match(s1);
    let n2 = normalize_for_match(s2);

    if n1 == n2 {
        return 1.0;
    }

    let distance = strsim::levenshtein(&n1, &n2);
    let max_len = std::cmp::max(n1.len(), n2.len());

    if max_len == 0 {
        return 0.0;
    }

    1.0 - (distance as f64) / (max_len as f64)
}

/// Extract the first URL from text
pub fn first_url(s: &str) -> Option<String> {
    RE_FIRST_URL.find(s).map(|m| {
        let url = m.as_str();
        url.trim_end_matches(".,);!?]}>\"'").to_string()
    })
}

/// Extract title and artist from og:title
pub fn split_from_og_title(og_title: &str, og_desc: &str) -> (String, String) {
    if og_title.is_empty() {
        return (String::new(), String::new());
    }

    let t = og_title
        .strip_suffix(" | Spotify")
        .unwrap_or(og_title)
        .replace('\u{00A0}', " ")
        .trim()
        .to_string();

    // Case 1: "... by ..."
    let lower_t = t.to_lowercase();
    if let Some(idx) = lower_t.find(" by ") {
        return (t[..idx].trim().to_string(), t[idx + 4..].trim().to_string());
    }

    // Case 2: Dash variants
    let parts: Vec<&str> = RE_DASH.splitn(&t, 2).collect();
    if parts.len() != 2 {
        return (String::new(), String::new());
    }

    let left = parts[0].trim();
    let right = parts[1].trim();

    // Derive hint from description
    let hint_artist: String = if !og_desc.is_empty() {
        let desc_clean = og_desc.replace('\u{00A0}', " ");
        let desc_parts: Vec<&str> = RE_MID_DOT_SEP.splitn(&desc_clean, 2).collect();
        if !desc_parts.is_empty() {
            desc_parts[0].trim().to_string()
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    let ln = normalize_for_match(left);
    let rn = normalize_for_match(right);
    let an = normalize_for_match(&hint_artist);

    // Match hint
    if !an.is_empty() {
        if ln == an {
            return (right.to_string(), left.to_string()); // Artist — Title
        }
        if rn == an {
            return (left.to_string(), right.to_string()); // Title — Artist
        }
    }

    // Heuristic
    if looks_like_artist_list(right) {
        return (left.to_string(), right.to_string());
    }
    if looks_like_artist_list(left) {
        return (right.to_string(), left.to_string());
    }

    // Default: Title — Artist
    (left.to_string(), right.to_string())
}

/// Escape text for Telegram MarkdownV2
pub fn md2(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut result = String::with_capacity(s.len() * 2);

    for &c in &chars {
        match c {
            '_' | '*' | '[' | ']' | '(' | ')' | '~' | '`' | '>' | '#' | '+' | '-' | '=' | '|'
            | '{' | '}' | '.' | '!' => {
                result.push('\\');
                result.push(c);
            }
            _ => result.push(c),
        }
    }
    result
}

/// Resolve a Spotify short link by following the redirect
pub async fn resolve_spotify_short_link(short_url: &str) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("failed to build client: {}", e))?;

    let resp = client
        .get(short_url)
        .header(
            "User-Agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36",
        )
        .send()
        .await
        .map_err(|e| format!("failed to fetch short link: {}", e))?;

    let final_url = resp.url().to_string();
    if final_url.contains("open.spotify.com/track/") {
        let clean = final_url.split('?').next().unwrap_or(&final_url);
        return Ok(clean.to_string());
    }

    let body = resp
        .text()
        .await
        .map_err(|e| format!("failed to read body: {}", e))?;
    let re = Regex::new(r"open\.spotify\.com/track/([A-Za-z0-9]+)").unwrap();
    if let Some(caps) = re.captures(&body) {
        return Ok(format!("https://open.spotify.com/track/{}", &caps[1]));
    }

    Err("could not extract Spotify URL from short link".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_query() {
        assert_eq!(
            normalize_query("Billie Eilish", "bad guy"),
            "billie eilish bad guy"
        );
        assert_eq!(
            normalize_query("Taylor Swift", "Love Story (Taylor's Version)"),
            "taylor swift love story"
        );
        assert_eq!(
            normalize_query("Ed Sheeran", "Shape of You (feat. Stormzy)"),
            "ed sheeran shape of you"
        );
        assert_eq!(
            normalize_query("The Beatles", "Let It Be Remastered"),
            "the beatles let it be"
        );
    }

    #[test]
    fn test_normalize_for_match() {
        assert_eq!(normalize_for_match("Bad Guy"), "bad guy");
        assert_eq!(normalize_for_match("Love-Story"), "love story");
        assert_eq!(
            normalize_for_match("Don't Stop Me Now!"),
            "don t stop me now"
        );
        assert_eq!(normalize_for_match("Song (Remix)"), "song");
        assert_eq!(normalize_for_match("You & Me"), "you and me");
    }

    #[test]
    fn test_clean_youtube_info() {
        let (t, a) = clean_youtube_info("Bad Guy", "Billie Eilish - Topic");
        assert_eq!(t, "Bad Guy");
        assert_eq!(a, "Billie Eilish");

        let (t, a) = clean_youtube_info("Shape of You", "Ed SheeranVEVO");
        assert_eq!(t, "Shape of You");
        assert_eq!(a, "Ed Sheeran");

        let (t, a) = clean_youtube_info("Adele - Hello", "Adele");
        assert_eq!(t, "Hello");
        assert_eq!(a, "Adele");

        let (t, a) = clean_youtube_info("Shake It Off", "TaylorSwift");
        assert_eq!(t, "Shake It Off");
        assert_eq!(a, "Taylor Swift");
    }

    #[test]
    fn test_calculate_similarity() {
        assert!((calculate_similarity("bad guy", "bad guy") - 1.0).abs() < 0.01);
        assert!((calculate_similarity("Bad Guy", "bad guy") - 1.0).abs() < 0.01);
        assert!(calculate_similarity("bad guy", "badguy") > 0.8);
        assert!(calculate_similarity("hello", "world") < 0.3);
        assert!((calculate_similarity("", "") - 0.0).abs() < 0.01);
    }

    #[test]
    fn test_is_albumish() {
        assert!(is_albumish("Original Soundtrack"));
        assert!(is_albumish("Game OST"));
        assert!(is_albumish("Greatest Hits Vol. 1"));
        assert!(!is_albumish("Bad Guy"));
    }

    #[test]
    fn test_looks_like_artist_list() {
        assert!(looks_like_artist_list("Ed Sheeran, Justin Bieber"));
        assert!(looks_like_artist_list("Simon & Garfunkel"));
        assert!(looks_like_artist_list("Drake feat. Rihanna"));
        assert!(!looks_like_artist_list("Billie Eilish"));
        assert!(!looks_like_artist_list("Anti-Hero"));
    }

    #[test]
    fn test_first_url() {
        assert_eq!(
            first_url("Check this https://open.spotify.com/track/123").unwrap(),
            "https://open.spotify.com/track/123"
        );
        assert!(first_url("no url here").is_none());
    }

    #[test]
    fn test_md2() {
        assert_eq!(md2("Hello"), "Hello");
        assert_eq!(md2("Hello_World"), "Hello\\_World");
        assert_eq!(md2("Hello*World"), "Hello\\*World");
    }

    #[test]
    fn test_config_from_env_missing_token() {
        // When TELEGRAM_BOT_TOKEN is missing, it should error
        std::env::remove_var("TELEGRAM_BOT_TOKEN");
        let result = Config::from_env();
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("TELEGRAM_BOT_TOKEN"));
    }

    #[test]
    fn test_config_empty_token_rejected() {
        std::env::set_var("TELEGRAM_BOT_TOKEN", "");
        let result = Config::from_env();
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("must not be empty"));
    }

    #[test]
    fn test_config_validate_range_checks() {
        // Default config passes validation
        let cfg = Config {
            telegram_token: "test".to_string(),
            debug: false,
            max_concurrent_fetches: 8,
            max_concurrent_messages: 32,
            request_timeout: Duration::from_secs(12),
            retry_attempts: 2,
            retry_min_delay: Duration::from_millis(150),
            retry_max_delay: Duration::from_millis(350),
            cache_ttl: Duration::from_secs(24 * 3600),
            negative_cache_ttl: Duration::from_secs(5 * 60),
            fuzzy_match_threshold: 0.7,
            circuit_breaker_max_fails: 5,
            circuit_breaker_timeout: Duration::from_secs(60),
            text_mirror_url: "https://r.jina.ai/".to_string(),
            health_port: 8080,
        };
        assert!(cfg.validate().is_ok());

        // Zero max_concurrent_fetches
        let bad = Config {
            max_concurrent_fetches: 0,
            ..cfg.clone()
        };
        assert!(bad.validate().is_err());

        // Too-short request_timeout
        let bad = Config {
            request_timeout: Duration::from_millis(500),
            ..cfg.clone()
        };
        assert!(bad.validate().is_err());

        // Zero circuit_breaker_max_fails
        let bad = Config {
            circuit_breaker_max_fails: 0,
            ..cfg.clone()
        };
        assert!(bad.validate().is_err());

        // Out-of-range fuzzy_match_threshold
        let bad = Config {
            fuzzy_match_threshold: 1.5,
            ..cfg.clone()
        };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn test_split_from_og_title_title_dash_artist_no_desc() {
        // Standard "Title - Artist" with empty description
        let (t, a) = split_from_og_title("Blinding Lights - The Weeknd", "");
        assert_eq!(t, "Blinding Lights");
        assert_eq!(a, "The Weeknd");
    }

    #[test]
    fn test_split_from_og_title_desc_hint_reversal() {
        // og:description hint identifies artist is on the left => reversal
        // og:title = "The Weeknd — Blinding Lights" with description "The Weeknd · Song · 2019"
        // The mid-dot split of desc gives "The Weeknd" as hint_artist, matching left => Artist — Title
        let (t, a) =
            split_from_og_title("The Weeknd — Blinding Lights", "The Weeknd · Song · 2019");
        assert_eq!(t, "Blinding Lights");
        assert_eq!(a, "The Weeknd");
    }

    #[test]
    fn test_split_from_og_title_by_format() {
        // "Title by Artist" format
        let (t, a) = split_from_og_title("Blinding Lights by The Weeknd", "");
        assert_eq!(t, "Blinding Lights");
        assert_eq!(a, "The Weeknd");
    }

    #[test]
    fn test_split_from_og_title_spotify_suffix() {
        // Strip " | Spotify" suffix
        let (t, a) = split_from_og_title("Blinding Lights — The Weeknd | Spotify", "");
        assert_eq!(t, "Blinding Lights");
        assert_eq!(a, "The Weeknd");
    }
}
