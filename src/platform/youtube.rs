use crate::infra::Cache;
use crate::infra::HttpClient;
use crate::platform::{urlencoding, Extractor, Searcher};
use crate::util::*;
use async_trait::async_trait;
use scraper::{Html, Selector};
use serde::Deserialize;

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
        Self { http, cache }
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
            title = title
                .replace(" - YouTube Music", "")
                .replace(" - YouTube", "");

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
        let yt_music_url = format!("https://music.youtube.com/search?q={}", urlencoding(&query));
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
        "cover",
        "lyrics",
        "lyric",
        "live",
        "karaoke",
        "sped up",
        "speed up",
        "nightcore",
        "8d",
        "slowed",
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
