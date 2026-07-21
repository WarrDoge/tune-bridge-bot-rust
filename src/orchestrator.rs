use crate::platform::{Platform};
use crate::util::{first_url, resolve_spotify_short_link, SongInfo, MusicLinks};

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

    /// Extract song info from text containing a URL
    pub async fn extract_song_info(&self, text: &str) -> Result<Option<SongInfo>, String> {
        let text = text.trim();
        let url_str = match first_url(text) {
            Some(u) => u,
            None => return Ok(None),
        };

        let host = url_str.to_lowercase();

        // Handle Spotify short links
        if host.contains("spotify.link") || host.contains("spotify.app.link") {
            let resolved = resolve_spotify_short_link(&url_str).await
                .map_err(|e| format!("failed to resolve Spotify short link: {}", e))?;
            let info = self.spotify.extract_song_info(&resolved).await?;
            return Ok(Some(info));
        }

        if host.contains("open.spotify.com") {
            let info = self.spotify.extract_song_info(&url_str).await?;
            return Ok(Some(info));
        }
        if host.contains("music.youtube.com") {
            let info = self.youtube.extract_song_info(&url_str).await?;
            return Ok(Some(info));
        }
        if host.contains("youtube.com") || host.contains("youtu.be") {
            let info = self.youtube.extract_song_info(&url_str).await?;
            return Ok(Some(info));
        }
        if host.contains("music.apple.com") || host.contains("itunes.apple.com") {
            let info = self.apple_music.extract_song_info(&url_str).await?;
            return Ok(Some(info));
        }

        Ok(None)
    }

    /// Search for the song on all platforms concurrently
    pub async fn find_on_all_platforms(&self, info: &SongInfo) -> MusicLinks {
        let spotify_url = if info.platform == "Spotify" {
            info.original_url.clone()
        } else {
            self.spotify.search(info).await.unwrap_or_default()
        };

        let youtube_url = if info.platform == "YouTube Music" || info.platform == "YouTube" {
            info.original_url.clone()
        } else {
            self.youtube.search(info).await.unwrap_or_default()
        };

        let apple_url = if info.platform == "Apple Music" {
            info.original_url.clone()
        } else {
            self.apple_music.search(info).await.unwrap_or_default()
        };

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
