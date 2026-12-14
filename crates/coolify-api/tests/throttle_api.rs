//! `throttle:api` (`RouteServiceProvider::configureRateLimiting`): limits API requests per minute
//! and adds `X-RateLimit-*` headers.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request};
use common::{Harness, VERSION};
use coolify_api::ip::TrustedProxies;
use coolify_api::state::{AppState, Options};
use http_body_util::BodyExt as _;
use tower::ServiceExt as _;

/// A router over the harness database with the given API rate limit and trusted proxies.
fn app_with(
    h: &Harness,
    api_rate_limit: Option<i64>,
    failed_api_request_limit: i64,
    trusted_proxies: TrustedProxies,
) -> axum::Router {
    let state = AppState::with_options(
        h.tdb.db.clone(),
        VERSION.into(),
        trusted_proxies,
        Options {
            encrypter: h.state.encrypter.clone(),
            failed_api_request_limit: Some(failed_api_request_limit),
            api_rate_limit,
            ..Options::default()
        },
    );
    coolify_api::router(state)
}

fn app(h: &Harness, limit: Option<i64>) -> axum::Router {
    app_with(h, limit, 0, TrustedProxies::default())
}

struct Reply {
    status: u16,
    headers: HeaderMap,
    body: String,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }
}

async fn send(
    app: &axum::Router,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    extra_headers: &[(&str, &str)],
    peer: Option<SocketAddr>,
) -> Reply {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(token) = bearer {
        builder = builder.header("Authorization", format!("Bearer {token}"));
    }
    for (k, v) in extra_headers {
        builder = builder.header(*k, *v);
    }
    let mut req = builder.body(Body::empty()).unwrap();
    if let Some(addr) = peer {
        req.extensions_mut().insert(ConnectInfo(addr));
    }
    let res = app.clone().oneshot(req).await.unwrap();
    let status = res.status().as_u16();
    let headers = res.headers().clone();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        headers,
        body: String::from_utf8(bytes.to_vec()).unwrap(),
    }
}

async fn get(app: &axum::Router, path: &str, bearer: Option<&str>) -> Reply {
    send(app, "GET", path, bearer, &[], None).await
}

#[tokio::test]
async fn authenticated_requests_get_rate_limit_headers_and_429_when_exceeded() {
    let h = Harness::new().await;
    let app = app(&h, Some(3));
    let alice_root = h.token("acme_owner_root").to_owned();
    let alice_read = h.token("acme_owner_read").to_owned();
    let carol = h.token("carol_root").to_owned();

    // First request of Alice (user 1): 2 remaining.
    let r1 = get(&app, "/api/v1/version", Some(&alice_root)).await;
    assert_eq!(r1.status, 200);
    assert_eq!(r1.header("x-ratelimit-limit"), Some("3"));
    assert_eq!(r1.header("x-ratelimit-remaining"), Some("2"));
    assert_eq!(r1.header("retry-after"), None);
    assert_eq!(r1.header("x-ratelimit-reset"), None);

    // A second token of the same user shares the user's quota.
    let r2 = get(&app, "/api/v1/servers", Some(&alice_read)).await;
    assert_eq!(r2.status, 200);
    assert_eq!(r2.header("x-ratelimit-limit"), Some("3"));
    assert_eq!(r2.header("x-ratelimit-remaining"), Some("1"));

    // Third request succeeds with 0 remaining.
    let r3 = get(&app, "/api/v1/version", Some(&alice_root)).await;
    assert_eq!(r3.status, 200);
    assert_eq!(r3.header("x-ratelimit-limit"), Some("3"));
    assert_eq!(r3.header("x-ratelimit-remaining"), Some("0"));

    // Fourth request is throttled with 429 and Retry-After / X-RateLimit-Reset.
    let r4 = get(&app, "/api/v1/version", Some(&alice_root)).await;
    assert_eq!(r4.status, 429);
    assert_eq!(r4.body, r#"{"message":"Too Many Attempts."}"#);
    assert_eq!(r4.header("content-type"), Some("application/json"));
    assert_eq!(r4.header("x-ratelimit-limit"), Some("3"));
    assert_eq!(r4.header("x-ratelimit-remaining"), Some("0"));
    let retry_after: u64 = r4.header("retry-after").unwrap().parse().unwrap();
    assert!((1..=60).contains(&retry_after), "{retry_after}");
    let reset: u64 = r4.header("x-ratelimit-reset").unwrap().parse().unwrap();
    assert!(reset > 1_700_000_000, "{reset}");

    // Another user from the same IP has an independent bucket.
    let r_carol = get(&app, "/api/v1/version", Some(&carol)).await;
    assert_eq!(r_carol.status, 200);
    assert_eq!(r_carol.header("x-ratelimit-limit"), Some("3"));
    assert_eq!(r_carol.header("x-ratelimit-remaining"), Some("2"));

    h.finish().await;
}

#[tokio::test]
async fn root_user_zero_has_its_own_user_bucket_separate_from_ip() {
    let h = Harness::new().await;
    let app = app(&h, Some(2));
    let root = h.token("root_root").to_owned();

    // Exhaust the IP bucket via /api/v1/health (no auth, keyed by IP).
    for _ in 0..2 {
        assert_eq!(get(&app, "/api/v1/health", None).await.status, 200);
    }
    assert_eq!(get(&app, "/api/v1/health", None).await.status, 429);

    // Root user (user_id = 0) must not collide with the unauthenticated IP bucket (avoiding PHP's
    // `0 ?: client_ip()` bug).
    let r = get(&app, "/api/v1/version", Some(&root)).await;
    assert_eq!(r.status, 200);
    assert_eq!(r.header("x-ratelimit-limit"), Some("2"));
    assert_eq!(r.header("x-ratelimit-remaining"), Some("1"));

    h.finish().await;
}

#[tokio::test]
async fn api_health_gets_1000_per_minute_while_v1_health_uses_api_rate_limit() {
    let h = Harness::new().await;
    let app = app(&h, Some(2));

    let health = get(&app, "/api/health", None).await;
    assert_eq!(health.status, 200);
    assert_eq!(health.body, "OK");
    assert_eq!(health.header("x-ratelimit-limit"), Some("1000"));
    assert_eq!(health.header("x-ratelimit-remaining"), Some("999"));

    // /api/health has its own bucket so it does not consume /api/v1/health's quota.
    let v1_1 = get(&app, "/api/v1/health", None).await;
    assert_eq!(v1_1.status, 200);
    assert_eq!(v1_1.header("x-ratelimit-limit"), Some("2"));
    assert_eq!(v1_1.header("x-ratelimit-remaining"), Some("1"));

    let v1_2 = get(&app, "/api/v1/health", None).await;
    assert_eq!(v1_2.status, 200);
    assert_eq!(v1_2.header("x-ratelimit-remaining"), Some("0"));

    let v1_3 = get(&app, "/api/v1/health", None).await;
    assert_eq!(v1_3.status, 429);
    assert_eq!(v1_3.body, r#"{"message":"Too Many Attempts."}"#);
    assert_eq!(v1_3.header("x-ratelimit-limit"), Some("2"));
    assert_eq!(v1_3.header("x-ratelimit-remaining"), Some("0"));

    // /api/health still succeeds even after /api/v1/health is limited.
    let health_2 = get(&app, "/api/health", None).await;
    assert_eq!(health_2.status, 200);
    assert_eq!(health_2.header("x-ratelimit-limit"), Some("1000"));
    assert_eq!(health_2.header("x-ratelimit-remaining"), Some("998"));

    h.finish().await;
}

#[tokio::test]
async fn disable_group_and_api_fallback_are_rate_limited_but_ui_and_webhooks_are_not() {
    let h = Harness::new().await;
    let app = app(&h, Some(2));
    let root = h.token("root_root").to_owned();

    // Disable group route shares the authenticated user's rate limit.
    let d1 = get(&app, "/api/v1/disable", Some(&root)).await;
    assert_eq!(d1.status, 405);
    assert_eq!(d1.header("x-ratelimit-limit"), Some("2"));
    assert_eq!(d1.header("x-ratelimit-remaining"), Some("1"));

    let d2 = get(&app, "/api/v1/disable", Some(&root)).await;
    assert_eq!(d2.status, 405);
    assert_eq!(d2.header("x-ratelimit-remaining"), Some("0"));

    let d3 = get(&app, "/api/v1/disable", Some(&root)).await;
    assert_eq!(d3.status, 429);

    // Unknown /api/* routes (fallback 404) are throttled by client IP.
    let f1 = get(&app, "/api/v1/no-such-route", None).await;
    assert_eq!(f1.status, 404);
    assert_eq!(f1.header("x-ratelimit-limit"), Some("2"));
    assert_eq!(f1.header("x-ratelimit-remaining"), Some("1"));

    let f2 = get(&app, "/api/v1/no-such-route", None).await;
    assert_eq!(f2.status, 404);
    assert_eq!(f2.header("x-ratelimit-remaining"), Some("0"));

    let f3 = get(&app, "/api/v1/no-such-route", None).await;
    assert_eq!(f3.status, 429);

    // /ui/* and /webhooks/* are outside the `api` middleware group and never get API rate limits.
    for _ in 0..4 {
        let ui = get(&app, "/ui/session", None).await;
        assert_ne!(ui.status, 429);
        assert_eq!(ui.header("x-ratelimit-limit"), None);

        let ui_api = get(&app, "/ui/api/v1/servers", None).await;
        assert_ne!(ui_api.status, 429);
        assert_eq!(ui_api.header("x-ratelimit-limit"), None);

        let hook = send(
            &app,
            "POST",
            "/webhooks/source/github/events",
            None,
            &[],
            None,
        )
        .await;
        assert_ne!(hook.status, 429);
        assert_eq!(hook.header("x-ratelimit-limit"), None);
    }

    h.finish().await;
}

#[tokio::test]
async fn spoofed_forwarded_for_cannot_bypass_ip_rate_limit_without_trusted_proxies() {
    let h = Harness::new().await;
    let untrusted = app_with(&h, Some(1), 0, TrustedProxies::default());
    let peer: SocketAddr = "10.0.0.2:5000".parse().unwrap();

    let r1 = send(
        &untrusted,
        "GET",
        "/api/v1/health",
        None,
        &[("x-forwarded-for", "198.51.100.1")],
        Some(peer),
    )
    .await;
    assert_eq!(r1.status, 200);

    // Changing X-Forwarded-For must not evade the limit when the peer is not a trusted proxy.
    let r2 = send(
        &untrusted,
        "GET",
        "/api/v1/health",
        None,
        &[("x-forwarded-for", "198.51.100.2")],
        Some(peer),
    )
    .await;
    assert_eq!(r2.status, 429);

    // With the proxy trusted, distinct client IPs get separate buckets.
    let proxies = TrustedProxies::parse("10.0.0.0/8").unwrap();
    let trusted = app_with(&h, Some(1), 0, proxies);
    let t1 = send(
        &trusted,
        "GET",
        "/api/v1/health",
        None,
        &[("x-forwarded-for", "198.51.100.1")],
        Some(peer),
    )
    .await;
    assert_eq!(t1.status, 200);

    let t2 = send(
        &trusted,
        "GET",
        "/api/v1/health",
        None,
        &[("x-forwarded-for", "198.51.100.2")],
        Some(peer),
    )
    .await;
    assert_eq!(t2.status, 200);

    h.finish().await;
}

#[tokio::test]
async fn api_rate_limit_429_does_not_trigger_failed_request_block() {
    let h = Harness::new().await;
    // Allow 1 normal API request/min and 2 failed requests/min.
    let app = app_with(&h, Some(1), 2, TrustedProxies::default());
    let alice = h.token("acme_owner_root").to_owned();

    assert_eq!(get(&app, "/api/v1/version", Some(&alice)).await.status, 200);
    // Repeated 429s from throttle:api must NOT trip ThrottleFailedApiRequests.
    for _ in 0..5 {
        let r = get(&app, "/api/v1/version", Some(&alice)).await;
        assert_eq!(r.status, 429);
        assert_eq!(r.body, r#"{"message":"Too Many Attempts."}"#);
    }

    h.finish().await;
}

#[tokio::test]
async fn zero_disables_api_rate_limit_and_default_is_200() {
    let h = Harness::new().await;
    let alice = h.token("acme_owner_root").to_owned();

    let disabled = app(&h, Some(0));
    for _ in 0..5 {
        let r = get(&disabled, "/api/v1/version", Some(&alice)).await;
        assert_eq!(r.status, 200);
        assert_eq!(r.header("x-ratelimit-limit"), None);
        assert_eq!(r.header("x-ratelimit-remaining"), None);
    }

    if std::env::var("API_RATE_LIMIT").is_err() {
        let default_app = app(&h, None);
        let r = get(&default_app, "/api/v1/version", Some(&alice)).await;
        assert_eq!(r.status, 200);
        assert_eq!(r.header("x-ratelimit-limit"), Some("200"));
        assert_eq!(r.header("x-ratelimit-remaining"), Some("199"));
    }

    h.finish().await;
}
