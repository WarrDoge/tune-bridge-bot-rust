use std::sync::Arc;
use std::time::{Duration, Instant};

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
                            tracing::info!(
                                "circuit breaker {} HALF-OPEN after {:?}",
                                self.name,
                                opened_at.elapsed()
                            );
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
                    tracing::warn!(
                        "circuit breaker {} OPEN after {} failures",
                        self.name,
                        inner.failures
                    );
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
                    + Duration::from_millis(fastrand::u64(
                        0..self.retry_max_delay.as_millis() as u64
                            - self.retry_min_delay.as_millis() as u64,
                    ));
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
        resp.text()
            .await
            .map_err(|e| format!("failed to read body: {e}"))
    }
}
