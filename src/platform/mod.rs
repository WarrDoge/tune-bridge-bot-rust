use crate::util::{SongInfo, RE_SPOTIFY_TRACK};
use async_trait::async_trait;

// ============================================================================
// TRAITS
// ============================================================================

/// Extract song information from a platform URL
#[async_trait]
pub trait Extractor: Send + Sync {
    async fn extract_song_info(&self, url: &str) -> Result<SongInfo, String>;
    /// KEEP: trait-required method; removing would break impl contract.
    #[allow(dead_code)]
    fn platform_name(&self) -> &str;
}

/// Search for a song on a platform
#[async_trait]
pub trait Searcher: Send + Sync {
    async fn search(&self, info: &SongInfo) -> Result<String, String>;
    /// KEEP: trait-required method; removing would break impl contract.
    #[allow(dead_code)]
    fn platform_name(&self) -> &str;
}

/// Combined platform trait
#[async_trait]
pub trait Platform: Extractor + Searcher {}

pub mod apple_music;
pub mod spotify;
pub mod youtube;

pub use apple_music::AppleMusic;
pub use spotify::Spotify;
pub use spotify::SpotifyConfig;
pub use youtube::YouTube;

// ============================================================================
// HELPERS
// ============================================================================

pub(crate) fn extract_artist_name_jsonld(by: &serde_json::Value) -> &str {
    match by {
        serde_json::Value::String(s) => s,
        serde_json::Value::Object(m) => m.get("name").and_then(|n| n.as_str()).unwrap_or(""),
        serde_json::Value::Array(arr) => {
            // ponytail: first-element-only check; full array iteration if multi-artist matters
            if let Some(serde_json::Value::Object(m)) = arr.first() {
                m.get("name").and_then(|n| n.as_str()).unwrap_or("")
            } else {
                ""
            }
        }
        _ => "",
    }
}

pub(crate) fn extract_apple_ld(raw: &str) -> (String, String) {
    let v: serde_json::Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(_) => return (String::new(), String::new()),
    };

    let objects: Vec<&serde_json::Value> = match &v {
        serde_json::Value::Object(_) => vec![&v],
        serde_json::Value::Array(arr) => arr.iter().collect(),
        _ => return (String::new(), String::new()),
    };

    for obj in objects {
        let m = match obj {
            serde_json::Value::Object(m) => m,
            _ => continue,
        };

        let type_str = m.get("@type").and_then(|t| t.as_str()).unwrap_or("");
        match type_str {
            "MusicRecording" | "MusicAlbum" | "CreativeWork" | "MusicComposition" => {}
            _ => continue,
        }

        let mut title = m
            .get("name")
            .and_then(|n| n.as_str())
            .unwrap_or("")
            .to_string();
        let mut artist = String::new();

        if let Some(by) = m.get("byArtist") {
            artist = extract_artist_name_jsonld(by).to_string();
        }

        // Check nested audio object
        if artist.is_empty() {
            if let Some(audio) = m.get("audio").and_then(|a| a.as_object()) {
                if let Some(by) = audio.get("byArtist") {
                    artist = extract_artist_name_jsonld(by).to_string();
                }
                if title.is_empty() {
                    if let Some(n) = audio.get("name").and_then(|n| n.as_str()) {
                        title = n.to_string();
                    }
                }
            }
        }

        if !title.is_empty() && !artist.is_empty() {
            return (title, artist);
        }
    }

    (String::new(), String::new())
}

pub(crate) fn urlencoding(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

pub fn canonical_spotify_track(u: &str) -> Option<String> {
    RE_SPOTIFY_TRACK
        .captures(u)
        .map(|caps| format!("https://open.spotify.com/track/{}", &caps[1]))
}

pub(crate) fn resolve_ddg_link(href: &str) -> String {
    if href.is_empty() {
        return String::new();
    }

    let u = if href.starts_with("//") {
        format!("https:{}", href)
    } else if href.starts_with('/') && !href.starts_with("/track/") {
        format!("https://duckduckgo.com{}", href)
    } else {
        href.to_string()
    };

    if let Ok(parsed) = url::Url::parse(&u) {
        if parsed.host_str() == Some("duckduckgo.com") && parsed.path().starts_with("/l/") {
            if let Some(uddg) = parsed.query_pairs().find(|(k, _)| k == "uddg") {
                return uddg.1.to_string();
            }
        }
    }

    u
}

impl<T: Extractor + Searcher> Platform for T {}

#[cfg(test)]
mod tests {
    use crate::infra::{Cache, CircuitBreaker, CircuitState, NegativeCache, TokioSemaphore};
    use std::time::Duration;

    /// NegativeCache: write then skip — a set() followed by is_cached() returns true.
    #[test]
    fn test_negative_cache_write_then_skip() {
        let nc = NegativeCache::new(Duration::from_secs(60));
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            nc.set("test:https://example.com/track/abc").await;
        });
        assert!(nc.is_cached("test:https://example.com/track/abc"));
        // Non-existent key returns false
        assert!(!nc.is_cached("test:nonexistent"));
    }

    /// Semaphore: acquire limits concurrent permits.
    #[tokio::test]
    async fn test_semaphore_limits_concurrency() {
        let sem = TokioSemaphore::new(2);

        // Acquire two permits (should succeed)
        let p1 = sem.acquire().await.unwrap();
        let p2 = sem.acquire().await.unwrap();

        // Third acquire should block — try with timeout
        let try_third = tokio::time::timeout(Duration::from_millis(50), sem.acquire()).await;
        assert!(
            try_third.is_err(),
            "semaphore with 2 permits should block 3rd"
        );

        drop(p1);
        drop(p2);

        // After release, third acquire succeeds
        let p3 = sem.acquire().await.unwrap();
        drop(p3);
    }

    /// Cache TTL: entries written expire after TTL elapses.
    #[tokio::test]
    async fn test_cache_ttl_expiry() {
        let cache = Cache::new(Duration::from_millis(50));
        cache.set("k", "v").await;
        assert_eq!(cache.get("k").as_deref(), Some("v"));

        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(cache.get("k"), None);
    }

    /// Circuit breaker transitions: Closed -> Open -> HalfOpen -> Closed.
    #[tokio::test]
    async fn test_circuit_breaker_transitions() {
        let cb = CircuitBreaker::new("test", 3, Duration::from_millis(50));
        assert_eq!(cb.state(), CircuitState::Closed);

        // 3 failures -> Open
        for _ in 0..3 {
            let r: Result<(), String> = cb.execute(|| async { Err::<(), &str>("fail") }).await;
            assert!(r.is_err());
        }
        assert_eq!(cb.state(), CircuitState::Open);

        // Open rejects immediately
        let r: Result<(), String> = cb.execute(|| async { Ok::<(), &str>(()) }).await;
        assert!(r.is_err());
        assert!(r.unwrap_err().contains("is open"));

        // After timeout, transitions to HalfOpen
        tokio::time::sleep(Duration::from_millis(60)).await;

        // HalfOpen allows a probe; success -> Closed
        let r: Result<(), String> = cb.execute(|| async { Ok::<(), &str>(()) }).await;
        assert!(r.is_ok());
        assert_eq!(cb.state(), CircuitState::Closed);
    }
}
