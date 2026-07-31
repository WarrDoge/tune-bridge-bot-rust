use crate::infra::TokioSemaphore;
use crate::platform::Platform;
use crate::util::{first_url, resolve_spotify_short_link, MusicLinks, SongInfo};
use url::Url;

/// Coordinates search across multiple music platforms
pub struct Orchestrator {
    pub spotify: Box<dyn Platform>,
    pub youtube: Box<dyn Platform>,
    pub apple_music: Box<dyn Platform>,
}

impl Orchestrator {
    pub fn new(
        spotify: impl Platform + 'static,
        youtube: impl Platform + 'static,
        apple_music: impl Platform + 'static,
    ) -> Self {
        Self {
            spotify: Box::new(spotify),
            youtube: Box::new(youtube),
            apple_music: Box::new(apple_music),
        }
    }

    /// Convert youtube.com or youtu.be URL to music.youtube.com equivalent (Go ToYouTubeMusicURL).
    fn to_youtube_music_url(url_str: &str) -> String {
        if url_str.contains("music.youtube.com") {
            return url_str.to_string();
        }
        // youtu.be - extract video ID
        if let Some(id) = url_str
            .strip_prefix("https://youtu.be/")
            .or_else(|| url_str.strip_prefix("http://youtu.be/"))
        {
            let id = id
                .split('?')
                .next()
                .unwrap_or(id)
                .split('&')
                .next()
                .unwrap_or(id);
            return format!("https://music.youtube.com/watch?v={}", id);
        }
        // youtube.com - extract or reuse v parameter
        if let Some(pos) = url_str.find("?v=") {
            let after = &url_str[pos + 3..];
            let vid = after.split('&').next().unwrap_or(after);
            return format!("https://music.youtube.com/watch?v={}", vid);
        }
        url_str.to_string()
    }

    /// Extract song info from text containing a URL
    pub async fn extract_song_info(&self, text: &str) -> Result<Option<SongInfo>, String> {
        let text = text.trim();
        let url_str = match first_url(text) {
            Some(u) => u,
            None => return Ok(None),
        };

        // Parse URL for exact host matching (SSRF protection: no substring routing)
        let parsed = Url::parse(&url_str).map_err(|e| format!("invalid URL: {}", e))?;
        let host = parsed.host_str().unwrap_or("").to_lowercase();

        // Handle Spotify short links
        if host == "spotify.link"
            || host.ends_with(".spotify.link")
            || host == "spotify.app.link"
            || host.ends_with(".spotify.app.link")
        {
            let resolved = resolve_spotify_short_link(&url_str)
                .await
                .map_err(|e| format!("failed to resolve Spotify short link: {}", e))?;
            let info = self.spotify.extract_song_info(&resolved).await?;
            return Ok(Some(info));
        }

        if host == "open.spotify.com" {
            let info = self.spotify.extract_song_info(&url_str).await?;
            return Ok(Some(info));
        }
        if host == "music.youtube.com" {
            let info = self.youtube.extract_song_info(&url_str).await?;
            return Ok(Some(info));
        }
        if host == "youtube.com"
            || host == "m.youtube.com"
            || host == "www.youtube.com"
            || host == "youtu.be"
        {
            let music_url = Self::to_youtube_music_url(&url_str);
            let info = self.youtube.extract_song_info(&music_url).await?;
            return Ok(Some(info));
        }
        if host == "music.apple.com" || host == "itunes.apple.com" {
            let info = self.apple_music.extract_song_info(&url_str).await?;
            return Ok(Some(info));
        }

        Ok(None)
    }

    /// Search for the song on all platforms concurrently (held under fetch sem).
    pub async fn find_on_all_platforms(
        &self,
        info: &SongInfo,
        fetch_sem: &TokioSemaphore,
    ) -> MusicLinks {
        let _fetch_permit = match fetch_sem.acquire().await {
            Ok(p) => p,
            Err(_) => return MusicLinks::default(),
        };
        let (spotify_url, youtube_url, apple_url) = tokio::join!(
            async {
                if info.platform == "Spotify" {
                    info.original_url.clone()
                } else {
                    self.spotify.search(info).await.unwrap_or_default()
                }
            },
            async {
                if info.platform == "YouTube Music" || info.platform == "YouTube" {
                    info.original_url.clone()
                } else {
                    self.youtube.search(info).await.unwrap_or_default()
                }
            },
            async {
                if info.platform == "Apple Music" {
                    info.original_url.clone()
                } else {
                    self.apple_music.search(info).await.unwrap_or_default()
                }
            },
        );
        MusicLinks {
            spotify: spotify_url,
            youtube_music: youtube_url,
            apple_music: apple_url,
        }
    }

    /// Enrich missing artist using other platform results
    pub async fn enrich_artist_info(&self, info: &mut SongInfo, links: &MusicLinks) {
        if !info.artist.trim().is_empty() {
            return;
        }

        // Try Apple Music first
        if !links.apple_music.is_empty() {
            if let Ok(si) = self.apple_music.extract_song_info(&links.apple_music).await {
                if !si.artist.trim().is_empty() {
                    info.artist = si.artist;
                    return;
                }
            }
        }

        // Try YouTube Music
        if info.artist.trim().is_empty() && !links.youtube_music.is_empty() {
            if let Ok(si) = self.youtube.extract_song_info(&links.youtube_music).await {
                if !si.artist.trim().is_empty() {
                    info.artist = si.artist;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Orchestrator;

    #[test]
    fn test_to_youtube_music_url_youtube_dot_com() {
        let url = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
        assert_eq!(
            Orchestrator::to_youtube_music_url(url),
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ".to_string()
        );
    }

    #[test]
    fn test_to_youtube_music_url_youtu_be() {
        let url = "https://youtu.be/dQw4w9WgXcQ";
        assert_eq!(
            Orchestrator::to_youtube_music_url(url),
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ".to_string()
        );
    }

    #[test]
    fn test_to_youtube_music_url_already_music() {
        let url = "https://music.youtube.com/watch?v=dQw4w9WgXcQ";
        assert_eq!(Orchestrator::to_youtube_music_url(url), url.to_string());
    }

    #[test]
    fn test_to_youtube_music_url_with_extra_params() {
        let url = "https://youtu.be/dQw4w9WgXcQ?si=abc123&t=30";
        assert_eq!(
            Orchestrator::to_youtube_music_url(url),
            "https://music.youtube.com/watch?v=dQw4w9WgXcQ".to_string()
        );
    }

    #[test]
    fn test_to_youtube_music_url_not_youtube() {
        let url = "https://example.com/video";
        assert_eq!(Orchestrator::to_youtube_music_url(url), url.to_string());
    }
}
