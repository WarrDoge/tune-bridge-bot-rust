use crate::infra::{Cache, HttpClient};
use crate::platform::{extract_apple_ld, urlencoding, Extractor, Searcher};
use crate::util::*;
use async_trait::async_trait;
use scraper::{Html, Selector};
use serde::Deserialize;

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
            let fancy = [
                '\u{00AB}', '\u{00BB}', '\u{201C}', '\u{201D}', '\u{201E}', '\u{2019}', '\u{2018}',
            ];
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
                    artist = RE_APPLE_MUSIC_SUFFIX
                        .replace_all(parts[1], "")
                        .trim()
                        .to_string();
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
