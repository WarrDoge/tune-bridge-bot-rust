use std::time::{Duration, Instant};
use std::sync::Arc;

// ============================================================================
// SIMPLE IN-MEMORY CACHE
// ============================================================================

use moka::future::Cache as MokaCache;

/// Thread-safe in-memory cache with TTL support
#[derive(Clone)]
pub struct Cache {
    cache: MokaCache<String, String>,
}

impl Cache {
    pub fn new(ttl: Duration) -> Self {
        let cache = MokaCache::builder()
            .max_capacity(10_000)
            .time_to_live(ttl)
            .build();
        Self { cache }
    }

    pub fn get(&self, key: &str) -> Option<String> {
        self.cache.get(key)
    }

    /// Track momentum using update strategy.
    pub async fn set(&self, key: &str, value: &str) {
        self.cache.insert(key.to_string(), value.to_string()).await;
    }
}

/// Negative cache (shorter TTL)
pub struct NegativeCache {
    cache: MokaCache<String, bool>,
}

impl NegativeCache {
    pub fn new(ttl: Duration) -> Self {
        let cache = MokaCache::builder()
            .max_capacity(10_000)
            .time_to_live(ttl)
            .build();
        Self { cache }
    }

    pub fn is_cached(&self, key: &str) -> bool {
        self.cache.get(key).is_some()
    }

    pub async fn set(&self, key: &str) {
        self.cache.insert(key.to_string(), true).await;
    }
}

// ============================================================================
// CIRCUIT BREAKER
//
// Simplification vs Go original (tune-bridge-bot-golang main.go):
//   Go: trips on requests >= 3 && failRatio >= 0.6 per 1-minute sliding window.
//       Uses a ring-bucket of timestamps + outcome booleans sized on interval.
//   Rust: trips on N consecutive failures, transitions Closed→Open→HalfOpen→Closed.
//       Simpler, no sliding window or ratio computation needed.
//       Drawback: a single burst of N failures trips it even if long-term ratio is low.
//       Acceptable for a bot where consecutive failures signal real service outage.
// State changes are logged at info/warn level.
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CircuitState {
    Closed,
    Open,
    HalfOpen,
}

pub struct CircuitBreaker {
    state: Arc<std::sync::Mutex<BreakerInner>>,
    max_fails: u32,
    timeout: Duration,
    name: String,
}

struct BreakerInner {
    failures: u32,
    state: CircuitState,
    opened_at: Option<Instant>,
}

impl CircuitBreaker {
    pub fn new(name: &str, max_fails: u32, timeout: Duration) -> Self {
        Self {
            state: Arc::new(std::sync::Mutex::new(BreakerInner {
                failures: 0,
                state: CircuitState::Closed,
                opened_at: None,
            })),
            max_fails,
            timeout,
            name: name.to_string(),
        }
    }

    pub async fn execute<T, E, F, Fut>(&self, f: F) -> Result<T, String>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<T, E>>,
        E: std::fmt::Display,
    {
        let should_try = {
            let mut inner = self.state.lock().unwrap();
            match inner.state {
                CircuitState::Open => {
                    if let Some(opened_at) = inner.opened_at {
                        if opened_at.elapsed() >= self.timeout {
                            inner.state = CircuitState::HalfOpen;
                            tracing::info!("circuit breaker {} HALF-OPEN after {:?}", self.name, opened_at.elapsed());
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                }
                CircuitState::Closed | CircuitState::HalfOpen => true,
            }
        };

        if !should_try {
            return Err(format!("circuit breaker {} is open", self.name));
        }

        match f().await {
            Ok(result) => {
                let mut inner = self.state.lock().unwrap();
                inner.failures = 0;
                if inner.state == CircuitState::HalfOpen {
                    tracing::info!("circuit breaker {} CLOSED (recovered)", self.name);
                }
                inner.state = CircuitState::Closed;
                inner.opened_at = None;
                Ok(result)
            }
            Err(e) => {
                let mut inner = self.state.lock().unwrap();
                inner.failures += 1;
                if inner.failures >= self.max_fails {
                    inner.state = CircuitState::Open;
                    inner.opened_at = Some(Instant::now());
                    tracing::warn!("circuit breaker {} OPEN after {} failures", self.name, inner.failures);
                }
                Err(format!("circuit breaker {} error: {}", self.name, e))
            }
        }
    }

    // KEEP: used by tests (test_circuit_breaker_transitions).
    #[allow(dead_code)]
    pub fn state(&self) -> CircuitState {
        self.state.lock().unwrap().state
    }
}

// ============================================================================
// SEMAPHORE
// ============================================================================

pub use tokio::sync::Semaphore as TokioSemaphore;


// ============================================================================
// HTTP CLIENT
// ============================================================================

use reqwest::Client;

#[derive(Clone)]
pub struct HttpClient {
    client: Client,
    retry_attempts: u32,
    retry_min_delay: Duration,
    retry_max_delay: Duration,
}

impl HttpClient {
    pub fn new(
        timeout: Duration,
        retry_attempts: u32,
        retry_min_delay: Duration,
        retry_max_delay: Duration,
    ) -> Result<Self, String> {
        let client = Client::builder()
            .timeout(timeout)
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(10)
            .danger_accept_invalid_certs(false)
            .build()
            .map_err(|e| format!("failed to create HTTP client: {}", e))?;

        Ok(Self {
            client,
            retry_attempts,
            retry_min_delay,
            retry_max_delay,
        })
    }

    pub async fn fetch(&self, url: &str) -> Result<reqwest::Response, String> {
        let mut last_err = String::new();

        for _attempt in 0..self.retry_attempts {
            let result = self
                .client
                .get(url)
                .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36")
                .header("Accept-Language", "en-US,en;q=0.9,uk;q=0.8,ru;q=0.7")
                .header("Accept", "text/html,application/json;q=0.9,*/*;q=0.8")
                .send()
                .await;

            match result {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_success() {
                        return Ok(resp);
                    } else if status.as_u16() == 429 || status.is_server_error() {
                        last_err = format!("status {} for {}", status, url);
                    } else {
                        return Err(format!("status {} for {}", status, url));
                    }
                }
                Err(e) => {
                    last_err = format!("{}", e);
                }
            }

            if _attempt < self.retry_attempts - 1 {
                let delay = self.retry_min_delay
                    + Duration::from_millis(
                        fastrand::u64(0..self.retry_max_delay.as_millis() as u64
                            - self.retry_min_delay.as_millis() as u64),
                    );
                tokio::time::sleep(delay).await;
            }
        }

        Err(format!(
            "failed to fetch {} after {} attempts: {}",
            url, self.retry_attempts, last_err
        ))
    }

    pub async fn fetch_text(&self, url: &str) -> Result<String, String> {
        let resp = self.fetch(url).await?;
        resp.text().await.map_err(|e| format!("failed to read body: {e}"))
    }
}

// ============================================================================
// TESTS
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------------
    // Cache
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn test_cache_set_get_roundtrip() {
        let cache = Cache::new(Duration::from_secs(60));
        cache.set("k1", "v1").await;
        assert_eq!(cache.get("k1").as_deref(), Some("v1"));
    }

    #[tokio::test]
    async fn test_cache_get_nonexistent() {
        let cache = Cache::new(Duration::from_secs(60));
        assert_eq!(cache.get("nonexistent"), None);
    }

    #[tokio::test]
    async fn test_cache_overwrite_replaces_value() {
        let cache = Cache::new(Duration::from_secs(60));
        cache.set("k", "old").await;
        assert_eq!(cache.get("k").as_deref(), Some("old"));
        cache.set("k", "new").await;
        assert_eq!(cache.get("k").as_deref(), Some("new"));
    }

    #[tokio::test]
    async fn test_cache_multiple_keys_independent() {
        let cache = Cache::new(Duration::from_secs(60));
        cache.set("a", "1").await;
        cache.set("b", "2").await;
        assert_eq!(cache.get("a").as_deref(), Some("1"));
        assert_eq!(cache.get("b").as_deref(), Some("2"));
    }

    #[tokio::test]
    async fn test_cache_ttl_expiry() {
        let cache = Cache::new(Duration::from_millis(50));
        cache.set("k", "v").await;
        assert_eq!(cache.get("k").as_deref(), Some("v"));

        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(cache.get("k"), None);
    }

    #[tokio::test]
    async fn test_cache_clone_independence() {
        let cache = Cache::new(Duration::from_secs(60));
        cache.set("shared", "val").await;

        // Clone shares the same underlying moka cache
        let cloned = cache.clone();
        assert_eq!(cloned.get("shared").as_deref(), Some("val"));

        cloned.set("cloned_k", "cloned_v").await;
        assert_eq!(cache.get("cloned_k").as_deref(), Some("cloned_v"));
    }

    // -----------------------------------------------------------------------
    // NegativeCache
    // -----------------------------------------------------------------------

    #[test]
    fn test_negative_cache_before_set_returns_false() {
        let nc = NegativeCache::new(Duration::from_secs(60));
        assert!(!nc.is_cached("https://example.com/track/never-set"));
    }

    #[test]
    fn test_negative_cache_write_then_skip() {
        let nc = NegativeCache::new(Duration::from_secs(60));
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            nc.set("https://example.com/track/abc").await;
        });
        assert!(nc.is_cached("https://example.com/track/abc"));
        assert!(!nc.is_cached("https://example.com/track/nonexistent"));
    }

    #[tokio::test]
    async fn test_negative_cache_ttl_expiry() {
        let nc = NegativeCache::new(Duration::from_millis(50));
        nc.set("https://example.com/track/should-expire").await;
        assert!(nc.is_cached("https://example.com/track/should-expire"));

        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(!nc.is_cached("https://example.com/track/should-expire"));
    }

    #[tokio::test]
    async fn test_negative_cache_overwrite_extends_ttl() {
        let nc = NegativeCache::new(Duration::from_millis(100));
        nc.set("https://example.com/track/refresh-me").await;

        // Wait long enough that a fresh TTL matters
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(nc.is_cached("https://example.com/track/refresh-me"));

        // Re-set to extend TTL
        nc.set("https://example.com/track/refresh-me").await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        // Would have expired at ~100ms from first set; now at ~50ms from re-set
        assert!(nc.is_cached("https://example.com/track/refresh-me"));

        // Now wait past the new TTL
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(!nc.is_cached("https://example.com/track/refresh-me"));
    }

    // -----------------------------------------------------------------------
    // CircuitBreaker
    // -----------------------------------------------------------------------

    #[test]
    fn test_circuit_breaker_initial_state() {
        let cb = CircuitBreaker::new("test-init", 3, Duration::from_secs(10));
        assert_eq!(cb.state(), CircuitState::Closed);
    }

    #[tokio::test]
    async fn test_circuit_breaker_success_resets_failure_count() {
        let cb = CircuitBreaker::new("test-reset", 3, Duration::from_secs(10));

        // One failure
        let r: Result<(), String> = cb.execute(|| async { Err::<(), &str>("fail") }).await;
        assert!(r.is_err());
        assert_eq!(cb.state(), CircuitState::Closed); // still Closed (only 1 < 3)

        // Then a success — resets the counter
        let r: Result<(), String> = cb.execute(|| async { Ok::<(), &str>(()) }).await;
        assert!(r.is_ok());
        assert_eq!(cb.state(), CircuitState::Closed);

        // Now two more failures — still Closed because counter was reset to 0
        let r: Result<(), String> = cb.execute(|| async { Err::<(), &str>("fail2") }).await;
        assert!(r.is_err());
        let r: Result<(), String> = cb.execute(|| async { Err::<(), &str>("fail3") }).await;
        assert!(r.is_err());
        assert_eq!(cb.state(), CircuitState::Closed); // only 2 consecutive < 3
    }

    #[tokio::test]
    async fn test_circuit_breaker_half_open_failure_goes_open_again() {
        let cb = CircuitBreaker::new("test-half-open-fail", 2, Duration::from_millis(50));

        // 2 failures -> Open
        let _ = cb.execute(|| async { Err::<(), &str>("e1") }).await;
        let _ = cb.execute(|| async { Err::<(), &str>("e2") }).await;
        assert_eq!(cb.state(), CircuitState::Open);

        // Wait for HalfOpen
        tokio::time::sleep(Duration::from_millis(60)).await;

        // HalfOpen failure -> straight back to Open (not Closed)
        let r: Result<(), String> = cb.execute(|| async { Err::<(), &str>("half-open-fail") }).await;
        assert!(r.is_err());
        assert_eq!(cb.state(), CircuitState::Open);

        // Verify it still rejects immediately (still Open)
        let r: Result<(), String> = cb.execute(|| async { Ok::<(), &str>(()) }).await;
        assert!(r.is_err());
        assert!(r.unwrap_err().contains("is open"));
    }

    #[tokio::test]
    async fn test_circuit_breaker_multiple_half_open_cycles() {
        // Cycle: Closed -> Open -> HalfOpen -> Open -> HalfOpen -> Closed
        let cb = CircuitBreaker::new("test-multi-cycle", 1, Duration::from_millis(30));

        // 1 failure -> Open (max_fails=1)
        let _ = cb.execute(|| async { Err::<(), &str>("boom") }).await;
        assert_eq!(cb.state(), CircuitState::Open);

        tokio::time::sleep(Duration::from_millis(40)).await;

        // HalfOpen failure -> Open again
        let _ = cb.execute(|| async { Err::<(), &str>("boom-again") }).await;
        assert_eq!(cb.state(), CircuitState::Open);

        tokio::time::sleep(Duration::from_millis(40)).await;

        // HalfOpen success -> Closed
        let r: Result<(), String> = cb.execute(|| async { Ok::<(), &str>(()) }).await;
        assert!(r.is_ok());
        assert_eq!(cb.state(), CircuitState::Closed);
    }

    #[tokio::test]
    async fn test_circuit_breaker_error_message_format() {
        let cb = CircuitBreaker::new("err-fmt-test", 1, Duration::from_secs(10));

        let r: Result<(), String> = cb.execute(|| async { Err::<(), &str>("something broke") }).await;
        let err = r.unwrap_err();
        assert!(err.contains("err-fmt-test"), "error should contain breaker name: {err}");
        assert!(err.contains("something broke"), "error should contain original error: {err}");
    }

    #[tokio::test]
    async fn test_circuit_breaker_execute_returns_ok_value() {
        let cb = CircuitBreaker::new("return-val", 3, Duration::from_secs(10));

        let r: Result<i32, String> = cb.execute(|| async { Ok::<_, &str>(42) }).await;
        assert_eq!(r.unwrap(), 42);

        let r: Result<String, String> = cb.execute(|| async { Ok::<_, &str>("hello".to_string()) }).await;
        assert_eq!(r.unwrap(), "hello");
    }

    // -----------------------------------------------------------------------
    // HttpClient
    // -----------------------------------------------------------------------

    #[test]
    fn test_http_client_new_ok() {
        let client = HttpClient::new(
            Duration::from_secs(10),
            3,
            Duration::from_millis(10),
            Duration::from_millis(100),
        );
        assert!(client.is_ok());
    }

    #[test]
    fn test_http_client_new_zero_retry_attempts() {
        // Zero retry attempts is valid — means 0 attempts total (no retries at all)
        let client = HttpClient::new(
            Duration::from_secs(10),
            0,
            Duration::from_millis(10),
            Duration::from_millis(100),
        );
        assert!(client.is_ok());
    }

    /// Helper: spawn a tiny HTTP server that responds with a given status + body.
    /// Returns the server's local address.
    async fn serve_one(status: u16, body: &str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body_owned = body.to_string();

        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            // Read the request (ignore it)
            let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await;

            let response = format!(
                "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body_owned.len(),
                body_owned,
            );
            let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, response.as_bytes()).await;
        });

        format!("http://{}", addr)
    }

    /// Helper: spawn a server that counts how many requests it received, returning
    /// status for each one in sequence. Accepts exactly `count` connections,
    /// then the server task drops.
    async fn serve_with_status_sequence(statuses: &[u16]) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let s = statuses.to_vec();

        tokio::spawn(async move {
            for status in &s {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await;

                let body = format!("attempt-{status}");
                let response = format!(
                    "HTTP/1.1 {status} {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    if *status == 200 { "OK" } else { "Error" },
                    body.len(),
                    body,
                );
                let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, response.as_bytes()).await;
            }
        });

        format!("http://{}", addr)
    }

    #[tokio::test]
    async fn test_http_client_fetch_success() {
        let client = HttpClient::new(
            Duration::from_secs(5),
            3,
            Duration::from_millis(1),
            Duration::from_millis(10),
        )
        .unwrap();

        let addr = serve_one(200, "hello world").await;
        let resp = client.fetch(&addr).await.unwrap();
        assert!(resp.status().is_success());
        let text = resp.text().await.unwrap();
        assert_eq!(text, "hello world");
    }

    #[tokio::test]
    async fn test_http_client_fetch_text_success() {
        let client = HttpClient::new(
            Duration::from_secs(5),
            3,
            Duration::from_millis(1),
            Duration::from_millis(10),
        )
        .unwrap();

        let addr = serve_one(200, "some text body").await;
        let text = client.fetch_text(&addr).await.unwrap();
        assert_eq!(text, "some text body");
    }

    #[tokio::test]
    async fn test_http_client_retry_on_429() {
        // First 2 requests return 429, 3rd returns 200
        let addr = serve_with_status_sequence(&[429, 429, 200]).await;

        let client = HttpClient::new(
            Duration::from_secs(5),
            3, // 3 attempts
            Duration::from_millis(1),
            Duration::from_millis(10),
        )
        .unwrap();

        let resp = client.fetch(&addr).await.unwrap();
        let text = resp.text().await.unwrap();
        assert_eq!(text, "attempt-200");
    }

    #[tokio::test]
    async fn test_http_client_retry_on_500() {
        let addr = serve_with_status_sequence(&[500, 500, 200]).await;

        let client = HttpClient::new(
            Duration::from_secs(5),
            3,
            Duration::from_millis(1),
            Duration::from_millis(10),
        )
        .unwrap();

        let resp = client.fetch(&addr).await.unwrap();
        let text = resp.text().await.unwrap();
        assert_eq!(text, "attempt-200");
    }

    #[tokio::test]
    async fn test_http_client_all_retries_exhausted_returns_error() {
        // All 3 requests return 500
        let addr = serve_with_status_sequence(&[500, 500, 500]).await;

        let client = HttpClient::new(
            Duration::from_secs(5),
            3,
            Duration::from_millis(1),
            Duration::from_millis(10),
        )
        .unwrap();

        let err = client.fetch(&addr).await.unwrap_err();
        assert!(err.contains("failed to fetch"), "error should mention fetch failure: {err}");
        assert!(err.contains(&addr), "error should mention URL: {err}");
    }

    #[tokio::test]
    async fn test_http_client_404_returns_immediately_no_retry() {
        // Client error (4xx, not 429) should not retry
        let addr = serve_with_status_sequence(&[404]).await;

        let client = HttpClient::new(
            Duration::from_secs(5),
            3,
            Duration::from_millis(10),
            Duration::from_millis(100),
        )
        .unwrap();

        let err = client.fetch(&addr).await.unwrap_err();
        assert!(err.contains("404"), "error should contain status 404: {err}");
    }

    #[tokio::test]
    async fn test_http_client_403_returns_immediately_no_retry() {
        let addr = serve_with_status_sequence(&[403]).await;

        let client = HttpClient::new(
            Duration::from_secs(5),
            3,
            Duration::from_millis(10),
            Duration::from_millis(100),
        )
        .unwrap();

        let err = client.fetch(&addr).await.unwrap_err();
        assert!(err.contains("403"), "error should contain status 403: {err}");
    }
}
