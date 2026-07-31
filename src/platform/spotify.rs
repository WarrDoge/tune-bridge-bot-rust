use crate::infra::{Cache, CircuitBreaker, HttpClient, NegativeCache};
use crate::platform::{
    canonical_spotify_track, extract_artist_name_jsonld, resolve_ddg_link, urlencoding, Extractor,
    Searcher,
};
use crate::util::*;
use async_trait::async_trait;
use scraper::{Html, Selector};
use serde::Deserialize;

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
        let oembed_url = format!("https://open.spotify.com/oembed?url={}", urlencoding(url));
        let resp = self.http.fetch_text(&oembed_url).await?;

        #[derive(Deserialize)]
        struct OEmbed {
            title: Option<String>,
            description: Option<String>,
            author_name: Option<String>,
        }

        let oembed: OEmbed =
            serde_json::from_str(&resp).map_err(|e| format!("OEmbed decode error: {}", e))?;

        let mut title = oembed.title.unwrap_or_default().trim().to_string();
        title = title
            .strip_suffix(" | Spotify")
            .unwrap_or(&title)
            .to_string();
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
        if artist.is_empty()
            || is_albumish(&artist)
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
        let legacy_url = format!("https://embed.spotify.com/oembed/?url={}", urlencoding(url));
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

        let data: NextData =
            serde_json::from_str(json_str).map_err(|e| format!("Embed JSON parse error: {}", e))?;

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
        if !title.is_empty()
            && !artist.is_empty()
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

        let result = self
            .breaker
            .execute(|| async { self.extract_with_fallbacks(url).await })
            .await;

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
        let search_url = format!("https://open.spotify.com/search/{}", urlencoding(&query));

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
        let ddg_url = format!("https://duckduckgo.com/html/?q={}", urlencoding(&q));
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
        let ddg_url2 = format!("https://duckduckgo.com/html/?q={}", urlencoding(q2.trim()));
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
