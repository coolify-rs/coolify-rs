//! `Illuminate\Routing\Middleware\ThrottleRequests:api` (`RouteServiceProvider::configureRateLimiting`):
//! limits API requests per minute and adds `X-RateLimit-*` headers.
//!
//! - `GET /api/health`: 1000 requests per minute per client IP.
//! - Every other `/api` and `/api/*` request: `API_RATE_LIMIT` (default 200) requests per minute
//!   keyed by the authenticated user ID (after `auth:sanctum`) or the client IP (for public and
//!   fallback routes).
//! - `API_RATE_LIMIT=0` (or negative) turns the limiter off; invalid values fall back to the
//!   default (200) so a typo cannot silently disable rate limiting.
//!
//! Upstream keeps the counters in the cache (Redis); here they live in the application state.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{Request, State};
use axum::http::{HeaderName, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::response::PhpJson;
use crate::state::AppState;

/// Fixed window length in seconds (`Limit::perMinute`).
const WINDOW_SECONDS: u64 = 60;
/// Default of `config('api.rate_limit')` (`API_RATE_LIMIT`).
const DEFAULT_LIMIT: i64 = 200;
/// `RouteServiceProvider`: `api/health` gets 1000 requests per minute.
const HEALTH_LIMIT: u32 = 1000;
/// More clients than this are not remembered at once; expired entries go first.
const MAX_CLIENTS: usize = 50_000;
/// Expired entries are swept at least this often, whatever the map size.
const PRUNE_INTERVAL_SECONDS: u64 = 60;

const X_RATELIMIT_LIMIT: &str = "x-ratelimit-limit";
const X_RATELIMIT_REMAINING: &str = "x-ratelimit-remaining";
const X_RATELIMIT_RESET: &str = "x-ratelimit-reset";

/// Parses `API_RATE_LIMIT`: blank/unset or unparseable values keep the safe default (200);
/// explicit `<= 0` disables rate limiting.
fn parse_limit(raw: Option<&str>) -> i64 {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => DEFAULT_LIMIT,
        Some(v) => match v.parse::<i64>() {
            Ok(n) => n,
            Err(_) => {
                tracing::warn!(
                    value = %v,
                    default = DEFAULT_LIMIT,
                    "invalid API_RATE_LIMIT value; using default"
                );
                DEFAULT_LIMIT
            }
        },
    }
}

fn configured_limit() -> i64 {
    parse_limit(std::env::var("API_RATE_LIMIT").ok().as_deref())
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// True for `/api` and `/api/*` (everything in `routes/api.php`), false for `/ui/*`, `/canvas/*`,
/// `/webhooks/*`, and non-API paths.
pub fn is_api_path(path: &str) -> bool {
    path == "/api" || path.starts_with("/api/")
}

/// True only for `/api/health` (upstream gives `/api/v1/health` the normal API limit).
fn is_health_path(path: &str) -> bool {
    path == "/api/health"
}

fn user_key(user_id: i64) -> String {
    format!("api:user:{user_id}")
}

fn ip_key(ip: IpAddr) -> String {
    format!("api:ip:{ip}")
}

fn health_ip_key(ip: IpAddr) -> String {
    format!("api:health:ip:{ip}")
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Bucket {
    hits: u32,
    reset_at: u64,
}

impl Bucket {
    fn expired(&self, now: u64) -> bool {
        self.reset_at <= now
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Limited {
    limit: u32,
    retry_after: u64,
    reset_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decision {
    Allowed(RateLimitHeaders),
    Limited(Limited),
}

#[derive(Debug, Default)]
struct Buckets {
    entries: HashMap<String, Bucket>,
    last_pruned: u64,
}

impl Buckets {
    fn prune(&mut self, now: u64) {
        self.entries.retain(|_, b| !b.expired(now));
        self.last_pruned = now;
    }

    fn check(&mut self, key: &str, limit: u32, now: u64) -> Decision {
        if now.saturating_sub(self.last_pruned) >= PRUNE_INTERVAL_SECONDS {
            self.prune(now);
        }
        if self.entries.len() >= MAX_CLIENTS && !self.entries.contains_key(key) {
            self.prune(now);
            if self.entries.len() >= MAX_CLIENTS {
                return Decision::Allowed(RateLimitHeaders {
                    limit,
                    remaining: limit.saturating_sub(1),
                });
            }
        }
        let bucket = self.entries.entry(key.to_owned()).or_default();
        if bucket.expired(now) {
            bucket.hits = 0;
            bucket.reset_at = now.saturating_add(WINDOW_SECONDS);
        }
        if bucket.hits >= limit {
            let retry_after = bucket.reset_at.saturating_sub(now).max(1);
            return Decision::Limited(Limited {
                limit,
                retry_after,
                reset_at: bucket.reset_at,
            });
        }
        bucket.hits += 1;
        Decision::Allowed(RateLimitHeaders {
            limit,
            remaining: limit.saturating_sub(bucket.hits),
        })
    }
}

/// Headers to attach to an allowed API response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitHeaders {
    pub limit: u32,
    pub remaining: u32,
}

/// Result of checking a request against the API rate limiter.
#[derive(Debug)]
pub enum Outcome {
    /// Request may proceed; attach the headers to the response (`None` when disabled).
    Allowed(Option<RateLimitHeaders>),
    /// Request exceeded its rate limit; return this `429 Too Many Requests` response immediately.
    Limited(Response),
}

/// Per-application API rate limiter (`throttle:api`).
#[derive(Debug)]
pub struct ApiRateLimiter {
    limit: i64,
    buckets: Mutex<Buckets>,
}

impl ApiRateLimiter {
    /// `limit` is `config('api.rate_limit')`; `None` reads `API_RATE_LIMIT` (default 200).
    /// Values `<= 0` disable API rate limiting.
    pub fn new(limit: Option<i64>) -> Self {
        Self {
            limit: limit.unwrap_or_else(configured_limit),
            buckets: Mutex::new(Buckets::default()),
        }
    }

    /// Checks an authenticated API request, keyed by the token's user ID.
    pub fn check_user(&self, user_id: i64) -> Outcome {
        if self.limit <= 0 {
            return Outcome::Allowed(None);
        }
        let limit = u32::try_from(self.limit).unwrap_or(u32::MAX);
        self.check_key(&user_key(user_id), limit)
    }

    /// Checks an unauthenticated/public API request, keyed by client IP.
    /// `/api/health` gets 1000 requests/min; all other API paths get the configured limit.
    pub fn check_ip(&self, path: &str, ip: IpAddr) -> Outcome {
        if self.limit <= 0 {
            return Outcome::Allowed(None);
        }
        let (key, limit) = if is_health_path(path) {
            (health_ip_key(ip), HEALTH_LIMIT)
        } else {
            (ip_key(ip), u32::try_from(self.limit).unwrap_or(u32::MAX))
        };
        self.check_key(&key, limit)
    }

    fn check_key(&self, key: &str, limit: u32) -> Outcome {
        let decision = self
            .buckets
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .check(key, limit, unix_now());
        match decision {
            Decision::Allowed(headers) => Outcome::Allowed(Some(headers)),
            Decision::Limited(l) => Outcome::Limited(limited_response(l)),
        }
    }
}

/// Laravel's `ThrottleRequests` 429 response (`ThrottleRequestsException`).
fn limited_response(l: Limited) -> Response {
    let mut response = PhpJson(
        StatusCode::TOO_MANY_REQUESTS,
        json!({"message": "Too Many Attempts."}),
    )
    .into_response();
    let headers = response.headers_mut();
    headers.insert(
        HeaderName::from_static(X_RATELIMIT_LIMIT),
        HeaderValue::from(l.limit),
    );
    headers.insert(
        HeaderName::from_static(X_RATELIMIT_REMAINING),
        HeaderValue::from(0u32),
    );
    headers.insert(header::RETRY_AFTER, HeaderValue::from(l.retry_after));
    headers.insert(
        HeaderName::from_static(X_RATELIMIT_RESET),
        HeaderValue::from(l.reset_at),
    );
    response
}

/// Attaches `X-RateLimit-Limit` and `X-RateLimit-Remaining` to an allowed response.
pub fn apply_headers(response: &mut Response, headers: Option<RateLimitHeaders>) {
    let Some(h) = headers else {
        return;
    };
    // Do not overwrite an inner throttle's 429 response (e.g. `POST /api/feedback`).
    if response.status() == StatusCode::TOO_MANY_REQUESTS
        || response.headers().contains_key(X_RATELIMIT_LIMIT)
    {
        return;
    }
    let map = response.headers_mut();
    map.insert(
        HeaderName::from_static(X_RATELIMIT_LIMIT),
        HeaderValue::from(h.limit),
    );
    map.insert(
        HeaderName::from_static(X_RATELIMIT_REMAINING),
        HeaderValue::from(h.remaining),
    );
}

/// Middleware for public API routes (`Group::Public`, no `auth:sanctum`).
pub async fn public_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    let path = req.uri().path();
    let ip = crate::auth::client_ip(&state, &req);
    let headers = match state.api_rate_limiter.check_ip(path, ip) {
        Outcome::Allowed(h) => h,
        Outcome::Limited(res) => return res,
    };
    let mut response = next.run(req).await;
    apply_headers(&mut response, headers);
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_and_health_path_matching() {
        assert!(is_api_path("/api"));
        assert!(is_api_path("/api/health"));
        assert!(is_api_path("/api/v1/servers"));
        assert!(!is_api_path("/apiary"));
        assert!(!is_api_path("/ui/api/v1/servers"));
        assert!(!is_api_path("/canvas/api/projects"));
        assert!(!is_api_path("/webhooks/source/github/events"));

        assert!(is_health_path("/api/health"));
        assert!(!is_health_path("/api/v1/health"));
        assert!(!is_health_path("/api/health/"));
    }

    #[test]
    fn env_parsing_preserves_safe_default_on_invalid_input() {
        assert_eq!(parse_limit(None), 200);
        assert_eq!(parse_limit(Some("")), 200);
        assert_eq!(parse_limit(Some("   ")), 200);
        assert_eq!(parse_limit(Some("abc")), 200);
        assert_eq!(parse_limit(Some("200x")), 200);
        assert_eq!(parse_limit(Some("50")), 50);
        assert_eq!(parse_limit(Some(" 120 ")), 120);
        assert_eq!(parse_limit(Some("0")), 0);
        assert_eq!(parse_limit(Some("-1")), -1);
    }

    #[test]
    fn fixed_window_counts_down_limits_and_resets_after_one_minute() {
        let mut buckets = Buckets::default();
        let now = 1_000_000;

        assert_eq!(
            buckets.check("k", 3, now),
            Decision::Allowed(RateLimitHeaders {
                limit: 3,
                remaining: 2,
            })
        );
        assert_eq!(
            buckets.check("k", 3, now + 5),
            Decision::Allowed(RateLimitHeaders {
                limit: 3,
                remaining: 1,
            })
        );
        assert_eq!(
            buckets.check("k", 3, now + 10),
            Decision::Allowed(RateLimitHeaders {
                limit: 3,
                remaining: 0,
            })
        );
        assert_eq!(
            buckets.check("k", 3, now + 10),
            Decision::Limited(Limited {
                limit: 3,
                retry_after: 50,
                reset_at: now + 60,
            })
        );
        assert_eq!(
            buckets.check("k", 3, now + 59),
            Decision::Limited(Limited {
                limit: 3,
                retry_after: 1,
                reset_at: now + 60,
            })
        );
        // Other clients are unaffected.
        assert_eq!(
            buckets.check("other", 3, now + 10),
            Decision::Allowed(RateLimitHeaders {
                limit: 3,
                remaining: 2,
            })
        );
        // Once 60 seconds have elapsed from the first hit, the window resets cleanly.
        assert_eq!(
            buckets.check("k", 3, now + 60),
            Decision::Allowed(RateLimitHeaders {
                limit: 3,
                remaining: 2,
            })
        );
    }

    #[test]
    fn expired_entries_are_pruned_periodically() {
        let mut buckets = Buckets::default();
        let start = 1_000_000;
        for i in 0..50 {
            buckets.check(&format!("k{i}"), 10, start);
        }
        assert_eq!(buckets.entries.len(), 50);

        // After the prune interval and window expiry, old entries are dropped on the next check.
        buckets.check("fresh", 10, start + WINDOW_SECONDS);
        assert_eq!(buckets.entries.len(), 1);
        assert!(buckets.entries.contains_key("fresh"));
    }

    #[test]
    fn limited_response_carries_laravel_headers_and_body() {
        let response = limited_response(Limited {
            limit: 200,
            retry_after: 42,
            reset_at: 1_700_000_042,
        });
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()[X_RATELIMIT_LIMIT], "200");
        assert_eq!(response.headers()[X_RATELIMIT_REMAINING], "0");
        assert_eq!(response.headers()[header::RETRY_AFTER], "42");
        assert_eq!(response.headers()[X_RATELIMIT_RESET], "1700000042");
    }

    #[test]
    fn apply_headers_skips_inner_429_and_disabled() {
        let mut ok_res = (StatusCode::OK, "ok").into_response();
        apply_headers(
            &mut ok_res,
            Some(RateLimitHeaders {
                limit: 200,
                remaining: 199,
            }),
        );
        assert_eq!(ok_res.headers()[X_RATELIMIT_LIMIT], "200");
        assert_eq!(ok_res.headers()[X_RATELIMIT_REMAINING], "199");

        let mut inner_429 = (StatusCode::TOO_MANY_REQUESTS, "too many").into_response();
        apply_headers(
            &mut inner_429,
            Some(RateLimitHeaders {
                limit: 200,
                remaining: 196,
            }),
        );
        assert!(inner_429.headers().get(X_RATELIMIT_LIMIT).is_none());

        let mut disabled_res = (StatusCode::OK, "ok").into_response();
        apply_headers(&mut disabled_res, None);
        assert!(disabled_res.headers().get(X_RATELIMIT_LIMIT).is_none());
    }

    #[test]
    fn each_application_has_its_own_rate_limiter() {
        let one = ApiRateLimiter::new(Some(1));
        let other = ApiRateLimiter::new(Some(1));
        assert!(matches!(one.check_user(1), Outcome::Allowed(Some(_))));
        assert!(matches!(one.check_user(1), Outcome::Limited(_)));
        assert!(matches!(other.check_user(1), Outcome::Allowed(Some(_))));
    }

    #[test]
    fn user_zero_and_ip_keys_are_distinct() {
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        assert_eq!(user_key(0), "api:user:0");
        assert_eq!(ip_key(ip), "api:ip:127.0.0.1");
        assert_eq!(health_ip_key(ip), "api:health:ip:127.0.0.1");
        assert_ne!(user_key(0), ip_key(ip));
        assert_ne!(ip_key(ip), health_ip_key(ip));
    }
}
