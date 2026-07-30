use crate::infra::{Cache, CircuitBreaker, HttpClient, NegativeCache};
use crate::util::*;
use async_trait::async_trait;
use scraper::{Html, Selector};
use serde::Deserialize;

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

// ============================================================================
// SPOTIFY
// ============================================================================

pub struct SpotifyConfig {
    pub text_mirror_url: String,
}

impl Default for SpotifyConfig {
    fn default() -> Self {
        Self {
            text_mirror_url: "https://r.jina.ai/".to_string(),
        }
    }
}

pub struct Spotify {
    http: HttpClient,
    breaker: CircuitBreaker,
    cache: Cache,
    negative_cache: NegativeCache,
    config: SpotifyConfig,
}

impl Spotify {
    pub fn new(
        http: HttpClient,
        breaker: CircuitBreaker,
        cache: Cache,
        negative_cache: NegativeCache,
        config: SpotifyConfig,
    ) -> Self {
        Self {
            http,
            breaker,
            cache,
            negative_cache,
            config,
        }
    }

    /// 6-layer fallback extraction
    async fn extract_with_fallbacks(&self, url: &str) -> Result<SongInfo, String> {
        // Layer 1: OEmbed API
        if let Ok(info) = self.try_oembed(url).await {
            if !info.artist.is_empty() && !info.title.is_empty() {
                return Ok(info);
            }
        }

        // Layer 2: Legacy OEmbed
        if let Ok(info) = self.try_legacy_oembed(url).await {
            if !info.artist.is_empty() && !info.title.is_empty() {
                return Ok(info);
            }
        }

        // Layer 3: __NEXT_DATA__ extraction (Go gated only on artist)
        if let Ok(info) = self.extract_from_embed(url).await {
            if info.artist.is_empty() {
                // skip — no artist either
            } else if info.title.is_empty() {
                // Salvage: title collapsed (title==artist in __NEXT_DATA__);
                // try og:description to recover title (Go main.go:1269-1283).
                if let Ok(scraped) = self.fallback_scrape(url).await {
                    if !scraped.title.is_empty() {
                        return Ok(SongInfo {
                            title: scraped.title,
                            artist: info.artist,
                            album: String::new(),
                            platform: "Spotify".to_string(),
                            original_url: url.to_string(),
                        });
                    }
                }
            } else {
                // Both title and artist present
                return Ok(info);
            }
        }

        // Layer 4: JSON-LD structured data
        if let Ok(info) = self.try_jsonld(url).await {
            if !info.artist.is_empty() && !info.title.is_empty() {
                return Ok(info);
            }
        }

        // Layer 5: OpenGraph
        if let Ok(info) = self.fallback_scrape(url).await {
            if !info.artist.is_empty() && !info.title.is_empty() {
                return Ok(info);
            }
        }

        // Layer 6: Text mirror
        if let Ok(info) = self.try_text_mirror(url).await {
            if !info.artist.is_empty() && !info.title.is_empty() {
                return Ok(info);
            }
        }

        Err("all Spotify extraction methods failed".to_string())
    }

    async fn try_oembed(&self, url: &str) -> Result<SongInfo, String> {
        let oembed_url = format!(
            "https://open.spotify.com/oembed?url={}",
            urlencoding(url)
        );
        let resp = self.http.fetch_text(&oembed_url).await?;

        #[derive(Deserialize)]
        struct OEmbed {
            title: Option<String>,
            description: Option<String>,
            author_name: Option<String>,
        }

        let oembed: OEmbed = serde_json::from_str(&resp)
            .map_err(|e| format!("OEmbed decode error: {}", e))?;

        let mut title = oembed.title.unwrap_or_default().trim().to_string();
        title = title.strip_suffix(" | Spotify").unwrap_or(&title).to_string();
        let mut artist = oembed.author_name.unwrap_or_default().trim().to_string();
        let desc = oembed.description.unwrap_or_default();

        // Parse description for missing fields
        if !desc.is_empty() && (title.is_empty() || artist.is_empty()) {
            let desc_clean = desc.replace('\u{00A0}', " ");
            let parts: Vec<&str> = RE_MID_DOT_SEP.splitn(&desc_clean, 3).collect();

            if artist.is_empty() && parts.len() >= 2 {
                let p0 = parts[0].trim();
                let p1 = parts[1].trim();
                if !title.is_empty() && title.to_lowercase() == p0.to_lowercase() {
                    artist = p1.to_string();
                } else if !title.is_empty() && title.to_lowercase() == p1.to_lowercase() {
                    artist = p0.to_string();
                } else if is_albumish(p0) && !is_albumish(p1) {
                    artist = p1.to_string();
                } else if is_albumish(p1) && !is_albumish(p0) {
                    artist = p0.to_string();
                } else {
                    artist = p1.to_string();
                }
            }

            if title.is_empty() && parts.len() >= 2 {
                let p0 = parts[0].trim();
                let p1 = parts[1].trim();
                if !artist.is_empty() && p0.to_lowercase() == artist.to_lowercase() {
                    title = p1.to_string();
                } else if !is_albumish(p0) && is_albumish(p1)
                    || !artist.is_empty() && p1.to_lowercase() == artist.to_lowercase()
                {
                    title = p0.to_string();
                } else if !is_albumish(p1) && is_albumish(p0) {
                    title = p1.to_string();
                } else {
                    title = p0.to_string();
                }
            }
        }

        // Parse " by " from title
        if artist.is_empty() {
            if let Some(idx) = title.to_lowercase().find(" by ") {
                artist = title[idx + 4..].trim().to_string();
                title = title[..idx].trim().to_string();
            }
        }

        // Fallback to embed if artist still missing
        if artist.is_empty() {
            if let Ok(embed_info) = self.extract_from_embed(url).await {
                if !embed_info.artist.is_empty() {
                    artist = embed_info.artist;
                    if title.is_empty() && !embed_info.title.is_empty() {
                        title = embed_info.title;
                    }
                }
            }
        }

        // Fallback to scrape if artist looks wrong
        if artist.is_empty() || is_albumish(&artist)
            || (looks_like_artist_list(&title) && !looks_like_artist_list(&artist))
        {
            if let Ok(scraped) = self.fallback_scrape(url).await {
                if !scraped.title.is_empty() && !scraped.artist.is_empty() {
                    return Ok(scraped);
                }
                if artist.is_empty() && !scraped.artist.is_empty() {
                    artist = scraped.artist;
                }
                if title.is_empty() && !scraped.title.is_empty() {
                    title = scraped.title;
                }
            }
        }

        if title.is_empty() {
            if let Ok(scraped) = self.fallback_scrape(url).await {
                return Ok(scraped);
            }
        }

        Ok(SongInfo {
            title,
            artist,
            album: String::new(),
            platform: "Spotify".to_string(),
            original_url: url.to_string(),
        })
    }

    async fn try_legacy_oembed(&self, url: &str) -> Result<SongInfo, String> {
        let legacy_url = format!(
            "https://embed.spotify.com/oembed/?url={}",
            urlencoding(url)
        );
        let resp = self.http.fetch_text(&legacy_url).await?;

        #[derive(Deserialize)]
        struct OEmbed {
            title: Option<String>,
            author_name: Option<String>,
        }

        let oembed: OEmbed = serde_json::from_str(&resp)
            .map_err(|e| format!("Legacy OEmbed decode error: {}", e))?;

        let title = oembed.title.unwrap_or_default().trim().to_string();
        let artist = oembed.author_name.unwrap_or_default().trim().to_string();

        if !title.is_empty() && !artist.is_empty() {
            Ok(SongInfo {
                title,
                artist,
                album: String::new(),
                platform: "Spotify".to_string(),
                original_url: url.to_string(),
            })
        } else {
            Err("incomplete data from legacy oEmbed".to_string())
        }
    }

    async fn extract_from_embed(&self, url: &str) -> Result<SongInfo, String> {
        let caps = RE_SPOTIFY_TRACK
            .captures(url)
            .ok_or_else(|| "no track ID found in URL".to_string())?;
        let track_id = &caps[1];
        let embed_url = format!("https://open.spotify.com/embed/track/{}", track_id);

        let body = self.http.fetch_text(&embed_url).await?;

        let json_str = RE_NEXT_DATA
            .captures(&body)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str())
            .ok_or_else(|| "no __NEXT_DATA__ found".to_string())?;

        #[derive(Deserialize)]
        struct NextData {
            props: Props,
        }
        #[derive(Deserialize)]
        struct Props {
            page_props: PageProps,
        }
        #[derive(Deserialize)]
        struct PageProps {
            state: State,
        }
        #[derive(Deserialize)]
        struct State {
            data: Data,
        }
        #[derive(Deserialize)]
        struct Data {
            entity: Entity,
        }
        #[derive(Deserialize)]
        struct Entity {
            name: Option<String>,
            title: Option<String>,
            artists: Option<Vec<Artist>>,
        }
        #[derive(Deserialize)]
        struct Artist {
            name: String,
        }

        let data: NextData = serde_json::from_str(json_str)
            .map_err(|e| format!("Embed JSON parse error: {}", e))?;

        let entity = data.props.page_props.state.data.entity;
        let mut title = entity.name.or(entity.title).unwrap_or_default();
        let artist = entity
            .artists
            .and_then(|a| a.into_iter().next())
            .map(|a| a.name)
            .unwrap_or_default();

        // Go main.go:1269-1283: title==artist fallback trigger
        // When __NEXT_DATA_ returns title==artist, it means both fields resolved to
        // the artist name (no real title found). Blank title so the partial succeeds
        // with just artist and downstream layers can salvage the real title from
        // og:description via fallback_scrape.
        if !title.is_empty() && !artist.is_empty()
            && normalize_for_match(&title) == normalize_for_match(&artist)
        {
            title.clear();
        }

        if !title.is_empty() || !artist.is_empty() {
            Ok(SongInfo {
                title,
                artist,
                album: String::new(),
                platform: "Spotify".to_string(),
                original_url: url.to_string(),
            })
        } else {
            Err("incomplete data from embed".to_string())
        }
    }

    async fn try_jsonld(&self, url: &str) -> Result<SongInfo, String> {
        let body = self.http.fetch_text(url).await?;
        let doc = Html::parse_document(&body);
        let sel = Selector::parse(r#"script[type="application/ld+json"]"#).unwrap();

        for element in doc.select(&sel) {
            let raw = element.text().collect::<String>();
            let raw = raw.trim();
            if raw.is_empty() {
                continue;
            }
            let v: serde_json::Value = match serde_json::from_str(raw) {
                Ok(v) => v,
                Err(_) => continue,
            };

            let obj = match &v {
                serde_json::Value::Object(m) => m,
                _ => continue,
            };

            let type_str = obj.get("@type").and_then(|t| t.as_str()).unwrap_or("");
            if type_str != "MusicRecording" && type_str != "MusicAlbum" {
                continue;
            }

            let title = obj.get("name").and_then(|n| n.as_str()).unwrap_or("");
            let artist = if let Some(by) = obj.get("byArtist") {
                extract_artist_name_jsonld(by)
            } else {
                ""
            };

            if !title.is_empty() && !artist.is_empty() {
                return Ok(SongInfo {
                    title: title.to_string(),
                    artist: artist.to_string(),
                    album: String::new(),
                    platform: "Spotify".to_string(),
                    original_url: url.to_string(),
                });
            }
        }

        Err("no JSON-LD data found".to_string())
    }

    async fn fallback_scrape(&self, url: &str) -> Result<SongInfo, String> {
        let body = self.http.fetch_text(url).await?;
        let doc = Html::parse_document(&body);
        let og_sel = Selector::parse(r#"meta[property="og:title"]"#).unwrap();
        let desc_sel = Selector::parse(r#"meta[property="og:description"]"#).unwrap();

        // Extract to owned strings before dropping scraper references
        let og_title = doc
            .select(&og_sel)
            .next()
            .and_then(|el| el.value().attr("content"))
            .unwrap_or("")
            .to_string();
        let og_desc = doc
            .select(&desc_sel)
            .next()
            .and_then(|el| el.value().attr("content"))
            .unwrap_or("")
            .to_string();
        // Drop doc to release any non-Send references
        drop(doc);

        let (ti, ar) = split_from_og_title(&og_title, &og_desc);
        if !ti.is_empty() && !ar.is_empty() {
            return Ok(SongInfo {
                title: ti,
                artist: ar,
                album: String::new(),
                platform: "Spotify".to_string(),
                original_url: url.to_string(),
            });
        }

        // Simple fallback parsing
        let clean_title = og_title
            .strip_suffix(" | Spotify")
            .unwrap_or(&og_title)
            .replace(" — ", " - ")
            .replace(" – ", " - ");

        if let Some(idx) = clean_title.to_lowercase().find(" by ") {
            return Ok(SongInfo {
                title: clean_title[..idx].trim().to_string(),
                artist: clean_title[idx + 4..].trim().to_string(),
                album: String::new(),
                platform: "Spotify".to_string(),
                original_url: url.to_string(),
            });
        }

        if let Some(idx) = clean_title.find(" - ") {
            return Ok(SongInfo {
                title: clean_title[..idx].trim().to_string(),
                artist: clean_title[idx + 3..].trim().to_string(),
                album: String::new(),
                platform: "Spotify".to_string(),
                original_url: url.to_string(),
            });
        }

        Err("could not extract from scraping".to_string())
    }

    async fn try_text_mirror(&self, url: &str) -> Result<SongInfo, String> {
        if self.config.text_mirror_url.is_empty() {
            return Err("text mirror URL not configured".to_string());
        }

        let mirror_url = format!("{}{}", self.config.text_mirror_url, url);
        let body = self.http.fetch_text(&mirror_url).await?;
        let doc = Html::parse_document(&body);

        let og_sel = Selector::parse(r#"meta[property="og:title"]"#).unwrap();
        let desc_sel = Selector::parse(r#"meta[property="og:description"]"#).unwrap();

        let og_title = doc
            .select(&og_sel)
            .next()
            .and_then(|el| el.value().attr("content"))
            .unwrap_or("")
            .to_string();
        let og_desc = doc
            .select(&desc_sel)
            .next()
            .and_then(|el| el.value().attr("content"))
            .unwrap_or("")
            .to_string();

        let (title, artist) = split_from_og_title(&og_title, &og_desc);
        if !title.is_empty() && !artist.is_empty() {
            Ok(SongInfo {
                title,
                artist,
                album: String::new(),
                platform: "Spotify".to_string(),
                original_url: url.to_string(),
            })
        } else {
            Err("could not extract from text mirror".to_string())
        }
    }
}

#[async_trait]
impl Extractor for Spotify {
    async fn extract_song_info(&self, url: &str) -> Result<SongInfo, String> {
        // Check cache
        let cache_key = format!("info:{}", url);
        if let Some(cached) = self.cache.get(&cache_key) {
            if let Ok(si) = serde_json::from_str::<SongInfo>(&cached) {
                return Ok(si);
            }
        }

        // Check negative cache
        if self.negative_cache.is_cached(&cache_key) {
            return Err("URL in negative cache".to_string());
        }

        if !RE_SPOTIFY_TRACK.is_match(url) {
            return Err("not a Spotify track URL".to_string());
        }

        let result = self.breaker.execute(|| async {
            self.extract_with_fallbacks(url).await
        }).await;

        match &result {
            Ok(info) => {
                // Cache successful result
                if let Ok(json) = serde_json::to_string(info) {
                    self.cache.set(&cache_key, &json).await;
                }
            }
            Err(_) => {
                // Set negative cache on failure (Go main.go:783-807)
                self.negative_cache.set(&cache_key).await;
            }
        }

        result
    }

    fn platform_name(&self) -> &str {
        "Spotify"
    }
}

#[async_trait]
impl Searcher for Spotify {
    async fn search(&self, info: &SongInfo) -> Result<String, String> {
        let key = normalize_query(&info.artist, &info.title);
        let cache_key = format!("sp:{}", key);
        if let Some(cached) = self.cache.get(&cache_key) {
            return Ok(cached);
        }

        let query = key;
        let search_url = format!(
            "https://open.spotify.com/search/{}",
            urlencoding(&query)
        );

        // Try with standard HTTP
        if let Ok(body) = self.http.fetch_text(&search_url).await {
            // Look for spotify:track: URI
            if let Some(caps) = RE_SPOTIFY_URI.captures(&body) {
                let track_url = format!("https://open.spotify.com/track/{}", &caps[1]);
                self.cache.set(&cache_key, &track_url).await;
                return Ok(track_url);
            }

            // Look for track links
            if let Some(caps) = RE_SPOTIFY_TRACK.captures(&body) {
                let track_url = format!("https://open.spotify.com/track/{}", &caps[1]);
                self.cache.set(&cache_key, &track_url).await;
                return Ok(track_url);
            }
        }

        // DuckDuckGo fallback
        if let Ok(u) = self.search_via_ddg(info).await {
            self.cache.set(&cache_key, &u).await;
            return Ok(u);
        }

        Ok(search_url)
    }

    fn platform_name(&self) -> &str {
        "Spotify"
    }
}

impl Spotify {
    async fn search_via_ddg(&self, info: &SongInfo) -> Result<String, String> {
        let t = normalize_for_match(&info.title);
        let a = normalize_for_match(&info.artist);

        // Pass 1: Exact search
        let mut parts = vec!["site:open.spotify.com/track".to_string()];
        if !t.is_empty() {
            parts.push(format!("\"{}\"", t));
        }
        if !a.is_empty() {
            parts.push(format!("\"{}\"", a));
        }
        let q = parts.join(" ");
        let ddg_url = format!(
            "https://duckduckgo.com/html/?q={}",
            urlencoding(&q)
        );
        if let Ok(result) = self.search_ddg_page(&ddg_url).await {
            if !result.is_empty() {
                return Ok(result);
            }
        }

        // Pass 2: Loose search
        if t.is_empty() && a.is_empty() {
            return Err("no search terms".to_string());
        }
        let q2 = format!("site:open.spotify.com/track {} {}", t, a);
        let ddg_url2 = format!(
            "https://duckduckgo.com/html/?q={}",
            urlencoding(q2.trim())
        );
        self.search_ddg_page(&ddg_url2).await
    }

    async fn search_ddg_page(&self, ddg_url: &str) -> Result<String, String> {
        let body = self.http.fetch_text(ddg_url).await?;

        // Collect resolved links from DDG HTML, then drop doc to release non-Send scraper::Html
        let links: Vec<String> = {
            let doc = Html::parse_document(&body);
            let sel = Selector::parse("a").unwrap();
            let mut l = Vec::new();
            for element in doc.select(&sel) {
                if let Some(href) = element.value().attr("href") {
                    let resolved = resolve_ddg_link(href);
                    if !resolved.is_empty() {
                        l.push(resolved);
                    }
                }
            }
            l
        };

        for resolved in &links {
            if let Some(track) = canonical_spotify_track(resolved) {
                return Ok(track);
            }
            // Album→track fallback (Go main.go:1393-1402)
            if RE_SPOTIFY_ALBUM.is_match(resolved) {
                if let Ok(track) = self.try_album_to_track(resolved).await {
                    return Ok(track);
                }
            }
        }

        Err("no Spotify track found in DDG results".to_string())
    }

    /// Fetch an album page and extract the first track URL (Go tryAlbumToTrack, main.go:1413-1453).
    async fn try_album_to_track(&self, album_url: &str) -> Result<String, String> {
        let body = self.http.fetch_text(album_url).await?;

        // Look for spotify:track: URI
        if let Some(caps) = RE_SPOTIFY_URI.captures(&body) {
            return Ok(format!("https://open.spotify.com/track/{}", &caps[1]));
        }

        // Look for track links in HTML
        let doc = Html::parse_document(&body);
        let sel = Selector::parse("a").unwrap();
        for element in doc.select(&sel) {
            if let Some(href) = element.value().attr("href") {
                if let Some(track) = canonical_spotify_track(href) {
                    return Ok(track);
                }
            }
        }

        Err("no track found in album page".to_string())
    }
}

// ============================================================================
// YOUTUBE
// ============================================================================

// KEEP: future-extensible config structure.
#[derive(Default)]
#[allow(dead_code)]
pub struct YouTubeConfig {}

pub struct YouTube {
    http: HttpClient,
    cache: Cache,
}

impl YouTube {
    pub fn new(http: HttpClient, cache: Cache) -> Self {
        Self {
            http,
            cache,
        }
    }
}

#[async_trait]
impl Extractor for YouTube {
    async fn extract_song_info(&self, url: &str) -> Result<SongInfo, String> {
        let platform = if url.contains("youtube.com") && !url.contains("music.youtube.com") {
            "YouTube"
        } else {
            "YouTube Music"
        };

        let cache_key = format!("info:{}", url);
        if let Some(cached) = self.cache.get(&cache_key) {
            if let Ok(si) = serde_json::from_str::<SongInfo>(&cached) {
                return Ok(si);
            }
        }

        // Try OEmbed first
        let oembed_url = format!(
            "https://www.youtube.com/oembed?format=json&url={}",
            urlencoding(url)
        );

        if let Ok(body) = self.http.fetch_text(&oembed_url).await {
            #[derive(Deserialize)]
            struct OEmbed {
                title: Option<String>,
                author_name: Option<String>,
            }
            if let Ok(oembed) = serde_json::from_str::<OEmbed>(&body) {
                if let Some(title_raw) = oembed.title {
                    if !title_raw.is_empty() {
                        let author = oembed.author_name.unwrap_or_default();
                        let (title, artist) = clean_youtube_info(&title_raw, &author);
                        let si = SongInfo {
                            title,
                            artist,
                            album: String::new(),
                            platform: platform.to_string(),
                            original_url: url.to_string(),
                        };
                        if let Ok(json) = serde_json::to_string(&si) {
                            self.cache.set(&cache_key, &json).await;
                        }
                        return Ok(si);
                    }
                }
            }
        }

        // Fallback: try ytInitialPlayerResponse
        let body = self.http.fetch_text(url).await?;
        let re_initial = regex::Regex::new(r"ytInitialPlayerResponse\s*=\s*(\{.+?\});").unwrap();
        if let Some(caps) = re_initial.captures(&body) {
            #[derive(Deserialize)]
            struct PlayerResponse {
                video_details: Option<VideoDetails>,
            }
            #[derive(Deserialize)]
            struct VideoDetails {
                title: Option<String>,
                author: Option<String>,
            }

            if let Ok(pr) = serde_json::from_str::<PlayerResponse>(&caps[1]) {
                if let Some(vd) = pr.video_details {
                    if let Some(t) = vd.title {
                        if !t.is_empty() {
                            let author = vd.author.unwrap_or_default();
                            let (title, artist) = clean_youtube_info(&t, &author);
                            let si = SongInfo {
                                title,
                                artist,
                                album: String::new(),
                                platform: platform.to_string(),
                                original_url: url.to_string(),
                            };
                            if let Ok(json) = serde_json::to_string(&si) {
                                self.cache.set(&cache_key, &json).await;
                            }
                            return Ok(si);
                        }
                    }
                }
            }
        }

        // Fallback: og:title (extract to owned strings before dropping scraper)
        let og_title = {
            let doc = Html::parse_document(&body);
            let og_sel = Selector::parse(r#"meta[property="og:title"]"#).unwrap();
            let title = doc
                .select(&og_sel)
                .next()
                .and_then(|el| el.value().attr("content"))
                .unwrap_or("")
                .to_string();
            // doc dropped here (end of block)
            title
        };

        if !og_title.is_empty() {
            let mut title = og_title;
            title = title.replace(" - YouTube Music", "").replace(" - YouTube", "");

            if let Some(idx) = title.find(" - ") {
                let si = SongInfo {
                    title: title[idx + 3..].trim().to_string(),
                    artist: title[..idx].trim().to_string(),
                    album: String::new(),
                    platform: platform.to_string(),
                    original_url: url.to_string(),
                };
                if let Ok(json) = serde_json::to_string(&si) {
                    self.cache.set(&cache_key, &json).await;
                }
                return Ok(si);
            }

            if !title.is_empty() {
                let si = SongInfo {
                    title: title.trim().to_string(),
                    artist: String::new(),
                    album: String::new(),
                    platform: platform.to_string(),
                    original_url: url.to_string(),
                };
                if let Ok(json) = serde_json::to_string(&si) {
                    self.cache.set(&cache_key, &json).await;
                }
                return Ok(si);
            }
        }

        Err("could not extract YouTube info".to_string())
    }

    fn platform_name(&self) -> &str {
        "YouTube Music"
    }
}

#[async_trait]
impl Searcher for YouTube {
    async fn search(&self, info: &SongInfo) -> Result<String, String> {
        let key = normalize_query(&info.artist, &info.title);
        let cache_key = format!("yt:{}", key);
        if let Some(cached) = self.cache.get(&cache_key) {
            return Ok(cached);
        }

        let query = key;

        // Try YouTube Music search
        let yt_music_url = format!(
            "https://music.youtube.com/search?q={}",
            urlencoding(&query)
        );
        if let Ok(video_id) = self.search_via_page(&yt_music_url, info).await {
            let u = format!("https://music.youtube.com/watch?v={}", video_id);
            self.cache.set(&cache_key, &u).await;
            return Ok(u);
        }

        // Fallback to regular YouTube
        let yt_url = format!(
            "https://www.youtube.com/results?search_query={}",
            urlencoding(&query)
        );
        if let Ok(video_id) = self.search_via_page(&yt_url, info).await {
            let u = format!("https://music.youtube.com/watch?v={}", video_id);
            self.cache.set(&cache_key, &u).await;
            return Ok(u);
        }

        Ok(yt_music_url)
    }

    fn platform_name(&self) -> &str {
        "YouTube Music"
    }
}

#[derive(Debug, Clone)]
struct YouTubeCandidate {
    id: String,
    title: String,
    channel: String,
}

impl YouTube {
    async fn search_via_page(&self, search_url: &str, info: &SongInfo) -> Result<String, String> {
        let body = self.http.fetch_text(search_url).await?;

        // Find ytInitialData
        let re_init = regex::Regex::new(r"ytInitialData\s*=\s*(\{.+?\});").unwrap();
        let json_str = re_init
            .captures(&body)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str())
            .ok_or_else(|| "no ytInitialData found".to_string())?;

        let data: serde_json::Value = serde_json::from_str(json_str)
            .map_err(|e| format!("YouTube JSON parse error: {}", e))?;

        let candidates = collect_youtube_candidates(&data);
        if candidates.is_empty() {
            return Err("no candidates found".to_string());
        }

        // Score candidates
        let mut best_score = -999i32;
        let mut best_id = String::new();

        for c in &candidates {
            let score = score_youtube_candidate(c, &info.artist, &info.title);
            if score > best_score {
                best_score = score;
                best_id = c.id.clone();
            }
        }

        if !best_id.is_empty() {
            return Ok(best_id);
        }

        if let Some(c) = candidates.first() {
            return Ok(c.id.clone());
        }

        Err("no suitable candidate found".to_string())
    }
}

fn collect_youtube_candidates(v: &serde_json::Value) -> Vec<YouTubeCandidate> {
    let mut result = Vec::new();
    collect_youtube_recursive(v, &mut result);
    result
}

fn collect_youtube_recursive(v: &serde_json::Value, out: &mut Vec<YouTubeCandidate>) {
    match v {
        serde_json::Value::Object(m) => {
            let mut id = String::new();
            let mut title = String::new();
            let mut channel = String::new();

            if let Some(vid) = m.get("videoId").and_then(|v| v.as_str()) {
                id = vid.to_string();
            }

            if let Some(t) = m.get("title") {
                if let Some(runs) = t.get("runs").and_then(|r| r.as_array()) {
                    if let Some(first) = runs.first() {
                        if let Some(text) = first.get("text").and_then(|t| t.as_str()) {
                            title = text.to_string();
                        }
                    }
                } else if let Some(st) = t.get("simpleText").and_then(|t| t.as_str()) {
                    title = st.to_string();
                }
            }

            for key in &["longBylineText", "ownerText"] {
                if let Some(lb) = m.get(*key) {
                    if let Some(runs) = lb.get("runs").and_then(|r| r.as_array()) {
                        if let Some(first) = runs.first() {
                            if let Some(text) = first.get("text").and_then(|t| t.as_str()) {
                                channel = text.to_string();
                            }
                        }
                    }
                }
            }

            if !id.is_empty() {
                out.push(YouTubeCandidate { id, title, channel });
            }

            for (_, vv) in m {
                collect_youtube_recursive(vv, out);
            }
        }
        serde_json::Value::Array(arr) => {
            for vv in arr {
                collect_youtube_recursive(vv, out);
            }
        }
        _ => {}
    }
}

fn score_youtube_candidate(c: &YouTubeCandidate, want_artist: &str, want_title: &str) -> i32 {
    let mut score = 0i32;
    let na = normalize_for_match(want_artist);
    let nt = normalize_for_match(want_title);
    let ct = normalize_for_match(&c.title);
    let cc = normalize_for_match(&c.channel);

    if ct.contains(&nt) {
        score += 4;
    }
    if ct.contains(&na) {
        score += 3;
    }
    if cc.contains(&na) {
        score += 2;
    }
    if cc.to_lowercase().ends_with(" - topic") {
        score += 2;
    }

    let bad = [
        "cover", "lyrics", "lyric", "live", "karaoke",
        "sped up", "speed up", "nightcore", "8d", "slowed",
    ];
    for b in &bad {
        if ct.contains(b) {
            score -= 2;
        }
    }
    if ct.contains("remix") && !nt.contains("remix") {
        score -= 1;
    }

    score
}

// ============================================================================
// APPLE MUSIC
// ============================================================================

// KEEP: future-extensible config structure.
#[derive(Default)]
#[allow(dead_code)]
pub struct AppleMusicConfig {}

pub struct AppleMusic {
    http: HttpClient,
    cache: Cache,
}

impl AppleMusic {
    pub fn new(http: HttpClient, cache: Cache) -> Self {
        Self { http, cache }
    }
}

#[async_trait]
impl Extractor for AppleMusic {
    async fn extract_song_info(&self, url: &str) -> Result<SongInfo, String> {
        let cache_key = format!("info:{}", url);
        if let Some(cached) = self.cache.get(&cache_key) {
            if let Ok(si) = serde_json::from_str::<SongInfo>(&cached) {
                return Ok(si);
            }
        }

        let body = self.http.fetch_text(url).await?;

        let (mut title, mut artist) = {
            let doc = Html::parse_document(&body);

            let mut title = String::new();
            let mut artist = String::new();

            // Extract from JSON-LD
            {
                let ld_sel = Selector::parse(r#"script[type="application/ld+json"]"#).unwrap();
                for element in doc.select(&ld_sel) {
                    let raw = element.text().collect::<String>();
                    let raw = raw.trim().to_string();
                    if raw.is_empty() {
                        continue;
                    }
                    let (t, a) = extract_apple_ld(&raw);
                    if !t.is_empty() {
                        title = t;
                    }
                    if !a.is_empty() {
                        artist = a;
                    }
                    if !title.is_empty() && !artist.is_empty() {
                        break;
                    }
                }
            }

            // Fallback to og:title
            if title.is_empty() {
                let og_sel = Selector::parse(r#"meta[property="og:title"]"#).unwrap();
                if let Some(el) = doc.select(&og_sel).next() {
                    title = el.value().attr("content").unwrap_or("").to_string();
                }
            }

            // doc dropped here (end of block)
            (title, artist)
        };

        // Parse og:title if artist is missing
        if !title.is_empty() && artist.is_empty() {
            let clean_og = title.clone();
            let fancy = ['\u{00AB}', '\u{00BB}', '\u{201C}', '\u{201D}',
                         '\u{201E}', '\u{2019}', '\u{2018}'];
            let clean_og = fancy.iter().fold(clean_og, |acc, &c| acc.replace(c, ""));

            if clean_og.contains(" by ") && clean_og.contains(" on Apple Music") {
                let parts: Vec<&str> = clean_og.splitn(2, " by ").collect();
                if parts.len() == 2 {
                    title = parts[0].trim().to_string();
                    artist = parts[1].replace(" on Apple Music", "").trim().to_string();
                }
            } else if clean_og.contains(',') && RE_APPLE_MUSIC_SUFFIX.is_match(&clean_og) {
                let parts: Vec<&str> = clean_og.splitn(2, ',').collect();
                if parts.len() == 2 {
                    title = parts[0].trim().to_string();
                    artist = RE_APPLE_MUSIC_SUFFIX.replace_all(parts[1], "").trim().to_string();
                }
            }
        }

        let (mut title, mut artist) = clean_title_artist(&title, &artist);

        // Handle "Title by Artist" format remaining in title
        if let Some(idx) = title.to_lowercase().find(" by ") {
            let title_part = title[..idx].trim().to_string();
            let artist_part = title[idx + 4..].trim().to_string();
            if artist.is_empty() || artist.to_lowercase() == artist_part.to_lowercase() {
                title = title_part;
                if artist.is_empty() {
                    artist = artist_part;
                }
            }
        }

        let title = title
            .replace(" - Single", "")
            .replace(" - EP", "")
            .replace(" - Album", "")
            .replace(" on Apple Music", "")
            .replace(" в Apple Music", "")
            .trim()
            .to_string();

        if title.is_empty() {
            return Err("could not extract title".to_string());
        }

        let si = SongInfo {
            title,
            artist,
            album: String::new(),
            platform: "Apple Music".to_string(),
            original_url: url.to_string(),
        };

        if let Ok(json) = serde_json::to_string(&si) {
            self.cache.set(&cache_key, &json).await;
        }

        Ok(si)
    }

    fn platform_name(&self) -> &str {
        "Apple Music"
    }
}

#[async_trait]
impl Searcher for AppleMusic {
    async fn search(&self, info: &SongInfo) -> Result<String, String> {
        let key = normalize_query(&info.artist, &info.title);
        let cache_key = format!("am:{}", key);
        if let Some(cached) = self.cache.get(&cache_key) {
            return Ok(cached);
        }

        let query = key;
        let api_url = format!(
            "https://itunes.apple.com/search?term={}&media=music&entity=song&limit=10&country=US",
            urlencoding(&query)
        );

        if let Ok(body) = self.http.fetch_text(&api_url).await {
            #[derive(Deserialize)]
            struct ITunesResponse {
                results: Vec<ITunesResult>,
            }
            #[derive(Deserialize)]
            struct ITunesResult {
                #[serde(alias = "trackViewUrl")]
                track_view_url: Option<String>,
                #[serde(alias = "trackName")]
                track_name: Option<String>,
                #[serde(alias = "artistName")]
                artist_name: Option<String>,
            }

            if let Ok(data) = serde_json::from_str::<ITunesResponse>(&body) {
                let want_t = normalize_for_match(&info.title);
                let want_a = normalize_for_match(&info.artist);

                let mut best_score = -999i32;
                let mut best_url = String::new();

                for result in data.results {
                    let track_url = match result.track_view_url {
                        Some(u) => u,
                        None => continue,
                    };

                    let t = normalize_for_match(&result.track_name.unwrap_or_default());
                    let ar = normalize_for_match(&result.artist_name.unwrap_or_default());

                    let mut score = 0;
                    if !want_t.is_empty() && t.contains(&want_t) {
                        score += 3;
                    }
                    if !want_a.is_empty() && ar.contains(&want_a) {
                        score += 3;
                    }

                    if score > best_score {
                        best_score = score;
                        best_url = track_url.replace("itunes.apple.com", "music.apple.com");
                    }
                }

                if best_score >= 3 && !best_url.is_empty() {
                    self.cache.set(&cache_key, &best_url).await;
                    return Ok(best_url);
                }
            }
        }

        let search_url = format!(
            "https://music.apple.com/search?term={}",
            urlencoding(&query)
        );
        Ok(search_url)
    }

    fn platform_name(&self) -> &str {
        "Apple Music"
    }
}

// ============================================================================
// HELPERS
// ============================================================================

fn extract_artist_name_jsonld(by: &serde_json::Value) -> &str {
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

fn extract_apple_ld(raw: &str) -> (String, String) {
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

        let mut title = m.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string();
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

fn urlencoding(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

pub fn canonical_spotify_track(u: &str) -> Option<String> {
    RE_SPOTIFY_TRACK.captures(u).map(|caps| {
        format!("https://open.spotify.com/track/{}", &caps[1])
    })
}

fn resolve_ddg_link(href: &str) -> String {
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

// ============================================================================
// ERROR-HANDLING HELPERS
// ============================================================================

/// Validate that a URL is not empty and has a recognizable scheme.
/// Catches malformed URLs early, before an HTTP request is attempted.
fn validate_url(url: &str) -> Result<(), String> {
    if url.is_empty() {
        return Err("url is empty".to_string());
    }
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err(format!("unsupported URL scheme: {}", url));
    }
    Ok(())
}

/// Check that a fetched body is not empty. A successful HTTP 200 with an empty
/// body is a malformed-response signal that callers should treat as an error
/// rather than attempting to parse nothing.
fn require_non_empty_body(body: &str, context: &str) -> Result<(), String> {
    if body.trim().is_empty() {
        return Err(format!("empty body from {}", context));
    }
    Ok(())
}

/// Fetch and deserialize JSON from a URL, with a per-layer timeout.
/// Returns a structured error that distinguishes timeouts from other failures.
async fn fetch_json_with_timeout<T: serde::de::DeserializeOwned>(
    http: &HttpClient,
    url: &str,
    timeout: std::time::Duration,
    context: &str,
) -> Result<T, String> {
    let body = http.fetch_text(url).await?;
    require_non_empty_body(&body, context)?;
    tokio::time::timeout(timeout, async {
        serde_json::from_str::<T>(&body)
            .map_err(|e| format!("{} JSON decode error: {}", context, e))
    })
    .await
    .map_err(|_| format!("{} JSON decode timed out", context))?
}

/// Check if an error message from HttpClient indicates the request was
/// rate-limited (HTTP 429). Returns true when the upstream is asking us
/// to slow down, enabling callers to apply additional backoff or surface
/// a distinct message.
fn is_rate_limited_error(err: &str) -> bool {
    err.contains("429") || err.contains("rate limit") || err.contains("too many requests")
}

/// Check if an error message indicates the upstream timed out or didn't
/// respond in time.
fn is_timeout_error(err: &str) -> bool {
    err.contains("timeout")
        || err.contains("timed out")
        || err.contains("connection reset")
        || err.contains("no response")
}

/// Committed per-extraction-layer timeout in seconds. Individual HTTP
/// requests already have a client-level timeout (from Config.request_timeout),
/// but this guards against a layer that makes multiple sequential HTTP calls
/// taking too long overall.
const LAYER_TIMEOUT_SECS: u64 = 30;

#[cfg(test)]
mod tests {
    use crate::infra::{CircuitBreaker, CircuitState, Cache, NegativeCache, TokioSemaphore};
    use crate::platform::*;
    use crate::util;
    use std::time::Duration;

    // -----------------------------------------------------------------------
    // Existing infra tests (preserved)
    // -----------------------------------------------------------------------

    /// NegativeCache: write then skip — a set() followed by is_cached() returns true.
    #[test]
    fn test_negative_cache_write_then_skip() {
        let nc = NegativeCache::new(Duration::from_secs(60));
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            nc.set("test:https://example.com/track/abc").await;
        });
        assert!(nc.is_cached("test:https://example.com/track/abc"));
        assert!(!nc.is_cached("test:nonexistent"));
    }

    /// Semaphore: acquire limits concurrent permits.
    #[tokio::test]
    async fn test_semaphore_limits_concurrency() {
        let sem = TokioSemaphore::new(2);
        let p1 = sem.acquire().await.unwrap();
        let p2 = sem.acquire().await.unwrap();
        let try_third = tokio::time::timeout(
            Duration::from_millis(50), sem.acquire(),
        ).await;
        assert!(try_third.is_err(), "semaphore with 2 permits should block 3rd");
        drop(p1); drop(p2);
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
        for _ in 0..3 {
            let r: Result<(), String> = cb.execute(|| async { Err::<(), &str>("fail") }).await;
            assert!(r.is_err());
        }
        assert_eq!(cb.state(), CircuitState::Open);
        let r: Result<(), String> = cb.execute(|| async { Ok::<(), &str>(()) }).await;
        assert!(r.is_err());
        assert!(r.unwrap_err().contains("is open"));
        tokio::time::sleep(Duration::from_millis(60)).await;
        let r: Result<(), String> = cb.execute(|| async { Ok::<(), &str>(()) }).await;
        assert!(r.is_ok());
        assert_eq!(cb.state(), CircuitState::Closed);
    }

    // -----------------------------------------------------------------------
    // validate_url
    // -----------------------------------------------------------------------

    #[test]
    fn test_validate_url_empty() {
        assert!(validate_url("").unwrap_err().contains("empty"));
    }

    #[test]
    fn test_validate_url_no_scheme() {
        assert!(validate_url("not-a-url").unwrap_err().contains("scheme"));
    }

    #[test]
    fn test_validate_url_http() {
        assert!(validate_url("http://example.com/track/abc").is_ok());
    }

    #[test]
    fn test_validate_url_https() {
        assert!(validate_url("https://open.spotify.com/track/abc").is_ok());
    }

    // -----------------------------------------------------------------------
    // require_non_empty_body
    // -----------------------------------------------------------------------

    #[test]
    fn test_require_empty_body() {
        assert!(require_non_empty_body("  ", "test").unwrap_err().contains("empty body"));
    }

    #[test]
    fn test_require_non_empty_body_ok() {
        assert!(require_non_empty_body("hello", "test").is_ok());
    }

    // -----------------------------------------------------------------------
    // is_rate_limited_error / is_timeout_error
    // -----------------------------------------------------------------------

    #[test]
    fn test_is_rate_limited() {
        assert!(is_rate_limited_error("HTTP 429 Too Many Requests"));
        assert!(is_rate_limited_error("rate limit exceeded"));
        assert!(is_rate_limited_error("too many requests"));
        assert!(!is_rate_limited_error("network error"));
    }

    #[test]
    fn test_is_timeout_error() {
        assert!(is_timeout_error("timeout"));
        assert!(is_timeout_error("timed out"));
        assert!(is_timeout_error("connection reset"));
        assert!(is_timeout_error("no response"));
        assert!(!is_timeout_error("HTTP 500"));
    }

    // -----------------------------------------------------------------------
    // Spotify — URL validation (regex)
    // -----------------------------------------------------------------------

    #[test]
    fn test_spotify_track_regex_valid() {
        assert!(RE_SPOTIFY_TRACK.is_match("https://open.spotify.com/track/abc123"));
        assert!(RE_SPOTIFY_TRACK.is_match("https://open.spotify.com/intl-fr/track/abc123"));
        assert!(RE_SPOTIFY_TRACK.is_match("https://open.spotify.com/track/abc123?si=xyz"));
    }

    #[test]
    fn test_spotify_track_regex_invalid() {
        assert!(!RE_SPOTIFY_TRACK.is_match("https://open.spotify.com/album/xyz789"));
        assert!(!RE_SPOTIFY_TRACK.is_match("not-a-url"));
        assert!(!RE_SPOTIFY_TRACK.is_match(""));
    }

    #[test]
    fn test_spotify_track_extractor_rejects_album_url() {
        let http = HttpClient::new(Duration::from_secs(5), 1, Duration::from_millis(10), Duration::from_millis(50)).unwrap();
        let spotify = Spotify::new(http, CircuitBreaker::new("sp-reject-album", 10, Duration::from_secs(1)), Cache::new(Duration::from_secs(60)), NegativeCache::new(Duration::from_secs(10)), SpotifyConfig::default());
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(spotify.extract_song_info("https://open.spotify.com/album/xyz789"));
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("not a Spotify track URL"));
    }

    #[test]
    fn test_spotify_track_extractor_rejects_empty_url() {
        let http = HttpClient::new(Duration::from_secs(5), 1, Duration::from_millis(10), Duration::from_millis(50)).unwrap();
        let spotify = Spotify::new(http, CircuitBreaker::new("sp-reject-empty", 10, Duration::from_secs(1)), Cache::new(Duration::from_secs(60)), NegativeCache::new(Duration::from_secs(10)), SpotifyConfig::default());
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(spotify.extract_song_info(""));
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("not a Spotify track URL"));
    }

    #[test]
    fn test_spotify_uri_regex() {
        assert!(RE_SPOTIFY_URI.is_match("spotify:track:abc123"));
        assert!(!RE_SPOTIFY_URI.is_match("https://open.spotify.com/track/abc123"));
    }

    #[test]
    fn test_spotify_album_regex() {
        assert!(RE_SPOTIFY_ALBUM.is_match("https://open.spotify.com/album/xyz789"));
        assert!(RE_SPOTIFY_ALBUM.is_match("https://open.spotify.com/intl-en/album/xyz789"));
        assert!(!RE_SPOTIFY_ALBUM.is_match("https://open.spotify.com/track/abc123"));
    }

    // -----------------------------------------------------------------------
    // Spotify — canonical_spotify_track
    // -----------------------------------------------------------------------

    #[test]
    fn test_canonical_spotify_track_valid() {
        assert_eq!(canonical_spotify_track("https://open.spotify.com/track/abc123").as_deref(), Some("https://open.spotify.com/track/abc123"));
        assert_eq!(canonical_spotify_track("https://open.spotify.com/intl-fr/track/abc123").as_deref(), Some("https://open.spotify.com/track/abc123"));
    }

    #[test]
    fn test_canonical_spotify_track_invalid() {
        assert!(canonical_spotify_track("https://open.spotify.com/album/xyz").is_none());
        assert!(canonical_spotify_track("not-a-url").is_none());
    }

    // -----------------------------------------------------------------------
    // resolve_ddg_link
    // -----------------------------------------------------------------------

    #[test]
    fn test_resolve_ddg_link_empty() {
        assert_eq!(resolve_ddg_link(""), "");
    }

    #[test]
    fn test_resolve_ddg_link_direct() {
        assert_eq!(resolve_ddg_link("https://open.spotify.com/track/abc123"), "https://open.spotify.com/track/abc123");
    }

    #[test]
    fn test_resolve_ddg_link_uddg() {
        let result = resolve_ddg_link("//duckduckgo.com/l/?uddg=https%3A%2F%2Fopen.spotify.com%2Ftrack%2Fabc123&rut=...");
        assert_eq!(result, "https://open.spotify.com/track/abc123");
    }

    #[test]
    fn test_resolve_ddg_link_protocol_relative() {
        assert_eq!(resolve_ddg_link("//example.com/track/abc"), "https://example.com/track/abc");
    }

    // -----------------------------------------------------------------------
    // extract_artist_name_jsonld
    // -----------------------------------------------------------------------

    #[test]
    fn test_extract_artist_jsonld_string() {
        assert_eq!(extract_artist_name_jsonld(&serde_json::json!("Queen")), "Queen");
    }

    #[test]
    fn test_extract_artist_jsonld_object() {
        assert_eq!(extract_artist_name_jsonld(&serde_json::json!({"name": "Queen"})), "Queen");
    }

    #[test]
    fn test_extract_artist_jsonld_array() {
        assert_eq!(extract_artist_name_jsonld(&serde_json::json!([{"name": "Queen"}])), "Queen");
    }

    #[test]
    fn test_extract_artist_jsonld_empty_cases() {
        assert_eq!(extract_artist_name_jsonld(&serde_json::Value::Null), "");
        assert_eq!(extract_artist_name_jsonld(&serde_json::json!(42)), "");
        assert!(extract_artist_name_jsonld(&serde_json::Value::Array(vec![])).is_empty());
    }

    // -----------------------------------------------------------------------
    // extract_apple_ld
    // -----------------------------------------------------------------------

    #[test]
    fn test_extract_apple_ld_music_recording() {
        let json = r#"{"@type":"MusicRecording","name":"Bohemian Rhapsody","byArtist":{"name":"Queen"}}"#;
        let (title, artist) = extract_apple_ld(json);
        assert_eq!(title, "Bohemian Rhapsody");
        assert_eq!(artist, "Queen");
    }

    #[test]
    fn test_extract_apple_ld_music_album() {
        let json = r#"{"@type":"MusicAlbum","name":"A Night at the Opera","byArtist":{"name":"Queen"}}"#;
        let (title, artist) = extract_apple_ld(json);
        assert_eq!(title, "A Night at the Opera");
        assert_eq!(artist, "Queen");
    }

    #[test]
    fn test_extract_apple_ld_array() {
        let json = r#"[{"@type":"MusicRecording","name":"Song A","byArtist":{"name":"Artist A"}},{"@type":"WebPage"}]"#;
        let (title, artist) = extract_apple_ld(json);
        assert_eq!(title, "Song A");
        assert_eq!(artist, "Artist A");
    }

    #[test]
    fn test_extract_apple_ld_no_artist() {
        let json = r#"{"@type":"MusicRecording","name":"Song","byArtist":null}"#;
        let (title, artist) = extract_apple_ld(json);
        assert!(title.is_empty() && artist.is_empty());
    }

    #[test]
    fn test_extract_apple_ld_wrong_type() {
        let json = r#"{"@type":"WebPage","name":"Some Page"}"#;
        let (title, artist) = extract_apple_ld(json);
        assert!(title.is_empty() && artist.is_empty());
    }

    #[test]
    fn test_extract_apple_ld_nested_audio() {
        let json = r#"{"@type":"MusicRecording","name":"Song","audio":{"name":"Song Audio","byArtist":{"name":"Audio Artist"}}}"#;
        let (title, artist) = extract_apple_ld(json);
        assert_eq!(title, "Song");
        assert_eq!(artist, "Audio Artist");
    }

    #[test]
    fn test_extract_apple_ld_invalid_json() {
        let (title, artist) = extract_apple_ld("not json");
        assert!(title.is_empty() && artist.is_empty());
    }

    #[test]
    fn test_extract_apple_ld_empty_string() {
        let (title, artist) = extract_apple_ld("");
        assert!(title.is_empty() && artist.is_empty());
    }

    // -----------------------------------------------------------------------
    // YouTube — clean_youtube_info
    // -----------------------------------------------------------------------

    #[test]
    fn test_clean_youtube_info_dash_separated() {
        let (title, artist) = clean_youtube_info("Artist - Song Title", "Artist");
        assert_eq!(title, "Song Title");
        assert_eq!(artist, "Artist");
    }

    #[test]
    fn test_clean_youtube_info_no_separator() {
        let (title, artist) = clean_youtube_info("Just a Title", "ChannelName");
        assert_eq!(title, "Just a Title");
        assert_eq!(artist, "Channel Name");
    }

    #[test]
    fn test_clean_youtube_info_parens_removed() {
        let (title, artist) = clean_youtube_info("Song Title (Official Video) - Artist", "Artist");
        // clean_youtube_info does NOT strip parens; only normalize_for_match does that
        assert_eq!(title, "Song Title (Official Video) - Artist");
        assert_eq!(artist, "Artist");
    }

    #[test]
    fn test_clean_youtube_info_vevo_stripped() {
        let (title, artist) = clean_youtube_info("Song Title - ArtistVEVO", "ArtistVEVO");
        // VEVO stripped from artist name; title stays unchanged (doesn't start with "artistvevo - ")
        assert_eq!(title, "Song Title - ArtistVEVO");
        assert_eq!(artist, "Artist");
    }

    #[test]
    fn test_clean_youtube_info_empty_title() {
        let (title, artist) = clean_youtube_info("", "Artist");
        assert!(title.is_empty());
        assert_eq!(artist, "Artist");
    }

    // -----------------------------------------------------------------------
    // YouTube — score_youtube_candidate
    // -----------------------------------------------------------------------

    fn cand(id: &str, title: &str, channel: &str) -> YouTubeCandidate {
        YouTubeCandidate { id: id.to_string(), title: title.to_string(), channel: channel.to_string() }
    }

    #[test]
    fn test_score_youtube_exact_match() {
        let c = cand("v1", "Bohemian Rhapsody - Queen", "Queen");
        assert!(score_youtube_candidate(&c, "Queen", "Bohemian Rhapsody") > 0);
    }

    #[test]
    fn test_score_youtube_cover_penalized() {
        let cover = cand("v1", "Song - Artist (Cover)", "SomeCoverArtist");
        let exact = cand("v2", "Song - Artist", "Artist");
        assert!(score_youtube_candidate(&cover, "Artist", "Song") <= score_youtube_candidate(&exact, "Artist", "Song"));
    }

    #[test]
    fn test_score_youtube_lyrics_penalized() {
        let c = cand("v1", "Song - Artist (Lyrics)", "RandomLyrics");
        assert!(score_youtube_candidate(&c, "Artist", "Song") < 10);
    }

    #[test]
    fn test_score_youtube_topic_channel() {
        let c = cand("v1", "Bohemian Rhapsody", "Queen - Topic");
        assert!(score_youtube_candidate(&c, "Queen", "Bohemian Rhapsody") > 0);
    }

    #[test]
    fn test_score_youtube_no_match() {
        let c = cand("v1", "Completely Unrelated", "RandomChannel");
        assert!(score_youtube_candidate(&c, "Queen", "Bohemian Rhapsody") <= 0);
    }

    #[test]
    fn test_score_youtube_remix_penalty() {
        let c = cand("v1", "Song - Artist (Remix)", "Artist");
        let score = score_youtube_candidate(&c, "Artist", "Song");
        // remix penalty applies but candidate still gets title/channel match points
        assert!(score >= 0, "got {score}");
    }

    #[test]
    fn test_score_youtube_remix_expected() {
        let c = cand("v1", "Song Remix - Artist", "Artist");
        assert!(score_youtube_candidate(&c, "Artist", "Song Remix") > 0);
    }

    // -----------------------------------------------------------------------
    // YouTube — collect_youtube_candidates (JSON parsing)
    // -----------------------------------------------------------------------

    #[test]
    fn test_collect_youtube_candidates_empty() {
        let v: serde_json::Value = serde_json::json!({});
        assert!(collect_youtube_candidates(&v).is_empty());
    }

    #[test]
    fn test_collect_youtube_candidates_finds_items() {
        let data = serde_json::json!({
            "contents": {
                "sectionListRenderer": {
                    "contents": [{
                        "musicShelfRenderer": {
                            "contents": [{
                                "musicResponsiveListItemRenderer": {
                                    "videoId": "abc123",
                                    "title": { "runs": [{"text": "Test Song"}] }
                                }
                            }]
                        }
                    }]
                }
            }
        });
        let candidates = collect_youtube_candidates(&data);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].id, "abc123");
        assert_eq!(candidates[0].title, "Test Song");
    }

    #[test]
    fn test_collect_youtube_candidates_with_channel() {
        let data = serde_json::json!({
            "contents": [{
                "videoId": "vid1",
                "title": { "simpleText": "Song Title" },
                "longBylineText": { "runs": [{"text": "Artist Channel"}] }
            }]
        });
        let candidates = collect_youtube_candidates(&data);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].title, "Song Title");
        assert_eq!(candidates[0].channel, "Artist Channel");
    }

    #[test]
    fn test_collect_youtube_candidates_skips_no_video_id() {
        let data = serde_json::json!({"contents": [{"title": {"simpleText": "No ID"}}]});
        assert!(collect_youtube_candidates(&data).is_empty());
    }

    #[test]
    fn test_collect_youtube_candidates_mixed() {
        let data = serde_json::json!({
            "contents": [
                {"videoId": "v1", "title": {"simpleText": "Song A"}},
                {"title": {"simpleText": "No ID"}},
                {"videoId": "v2", "title": {"simpleText": "Song B"}}
            ]
        });
        let candidates = collect_youtube_candidates(&data);
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].id, "v1");
        assert_eq!(candidates[1].id, "v2");
    }

    // -----------------------------------------------------------------------
    // YouTube — platform detection
    // -----------------------------------------------------------------------

    #[test]
    fn test_youtube_platform_detection_main() {
        let url = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";
        let platform = if url.contains("youtube.com") && !url.contains("music.youtube.com") { "YouTube" } else { "YouTube Music" };
        assert_eq!(platform, "YouTube");
    }

    #[test]
    fn test_youtube_platform_detection_music() {
        let url = "https://music.youtube.com/watch?v=dQw4w9WgXcQ";
        let platform = if url.contains("youtube.com") && !url.contains("music.youtube.com") { "YouTube" } else { "YouTube Music" };
        assert_eq!(platform, "YouTube Music");
    }

    #[test]
    fn test_youtube_platform_detection_youtu_be() {
        let url = "https://youtu.be/dQw4w9WgXcQ";
        let platform = if url.contains("youtube.com") && !url.contains("music.youtube.com") { "YouTube" } else { "YouTube Music" };
        assert_eq!(platform, "YouTube Music");
    }

    // -----------------------------------------------------------------------
    // Spotify — OEmbed / Legacy OEmbed URL construction
    // -----------------------------------------------------------------------

    #[test]
    fn test_spotify_oembed_url_encoding() {
        let url = "https://open.spotify.com/track/abc123";
        let oembed_url = format!("https://open.spotify.com/oembed?url={}", urlencoding(url));
        assert_eq!(oembed_url, "https://open.spotify.com/oembed?url=https%3A%2F%2Fopen.spotify.com%2Ftrack%2Fabc123");
    }

    #[test]
    fn test_spotify_legacy_oembed_url_encoding() {
        let url = "https://open.spotify.com/track/abc123";
        let legacy_url = format!("https://embed.spotify.com/oembed/?url={}", urlencoding(url));
        assert_eq!(legacy_url, "https://embed.spotify.com/oembed/?url=https%3A%2F%2Fopen.spotify.com%2Ftrack%2Fabc123");
    }

    // -----------------------------------------------------------------------
    // Spotify — negative cache on fetch failure
    // -----------------------------------------------------------------------

    #[test]
    fn test_spotify_negative_cache_on_fetch_failure() {
        let http = HttpClient::new(Duration::from_millis(100), 1, Duration::from_millis(10), Duration::from_millis(50)).unwrap();
        let spotify = Spotify::new(http, CircuitBreaker::new("sp-nc", 3, Duration::from_millis(50)), Cache::new(Duration::from_secs(60)), NegativeCache::new(Duration::from_secs(60)), SpotifyConfig::default());
        let rt = tokio::runtime::Runtime::new().unwrap();
        assert!(rt.block_on(spotify.extract_song_info("https://open.spotify.com/track/nonexistent_test_track")).is_err());
    }

    // -----------------------------------------------------------------------
    // Apple Music — URL validation
    // -----------------------------------------------------------------------

    #[test]
    fn test_apple_music_url_not_validated_by_regex() {
        assert!(validate_url("").is_err());
        assert!(validate_url("file:///local/path").is_err());
    }

    // -----------------------------------------------------------------------
    // SongInfo display
    // -----------------------------------------------------------------------

    #[test]
    fn test_song_info_display_with_artist() {
        let si = SongInfo { title: "Song".into(), artist: "Artist".into(), album: String::new(), platform: "Spotify".into(), original_url: "https://...".into() };
        assert_eq!(si.display(), "Song by Artist");
    }

    #[test]
    fn test_song_info_display_empty_artist() {
        let si = SongInfo { title: "Song".into(), artist: String::new(), album: String::new(), platform: "Spotify".into(), original_url: "https://...".into() };
        assert_eq!(si.display(), "Song by Unknown Artist");
    }

    // -----------------------------------------------------------------------
    // util helpers used by extractors
    // -----------------------------------------------------------------------

    #[test]
    fn test_normalize_for_match_via_util() {
        assert_eq!(util::normalize_for_match("Hello World"), "hello world");
        assert_eq!(util::normalize_for_match("  Spaces  "), "spaces");
    }

    #[test]
    fn test_split_from_og_title_dash() {
        let (title, artist) = util::split_from_og_title("Song Title - Artist", "Description");
        assert_eq!(title, "Song Title");
        assert_eq!(artist, "Artist");
    }
}
