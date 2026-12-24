//! Requests that match no ported route.
//!
//! * `/api/*` and `/ui/api/*`: upstream's catch-all (`routes/api.php:462`,
//!   404 JSON), or 501 when upstream *does* have the route but coolify-rs has
//!   not ported it, so clients can tell "not ported" from "does not exist".
//! * Anything else: the web UI (static files from `ui_dir`, with
//!   `index.html` as the single-page-app fallback).

use std::sync::LazyLock;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use tower::ServiceExt;
use tower_http::services::{ServeDir, ServeFile};

use crate::response::ApiError;
use crate::state::AppState;

const INVENTORY: &str = include_str!("../../../compat/api/upstream-routes.json");

#[derive(Deserialize)]
struct Inventory {
    routes: Vec<InvRoute>,
}

#[derive(Deserialize)]
struct InvRoute {
    methods: Vec<String>,
    uri: String,
    action: String,
}

struct Pattern {
    methods: Vec<String>,
    segments: Vec<String>,
}

static UPSTREAM: LazyLock<Vec<Pattern>> = LazyLock::new(|| {
    let inv: Inventory = serde_json::from_str(INVENTORY).unwrap_or(Inventory { routes: vec![] });
    inv.routes
        .into_iter()
        // The catch-all itself is the 404 handler, not a route to port.
        .filter(|r| !(r.action == "Closure" && r.uri.ends_with("{any}")))
        .map(|r| Pattern {
            methods: r.methods,
            segments: r.uri.split('/').map(str::to_string).collect(),
        })
        .collect()
});

pub fn upstream_has_route(method: &str, path: &str) -> bool {
    let path = path.trim_matches('/');
    let path = path.strip_prefix("ui/").unwrap_or(path);
    let segs: Vec<&str> = path.split('/').collect();
    let method = if method == "HEAD" { "GET" } else { method };
    UPSTREAM.iter().any(|p| {
        p.methods.iter().any(|m| m == method)
            && p.segments.len() == segs.len()
            && p.segments
                .iter()
                .zip(&segs)
                .all(|(pat, seg)| (pat.starts_with('{') && !seg.is_empty()) || pat == seg)
    })
}

fn is_api_path(path: &str) -> bool {
    path == "/api" || path.starts_with("/api/") || path.starts_with("/ui/")
}

/// Content Security Policy for the UI: same-origin only, no inline scripts. Monaco
/// (components/forms/monaco-editor.blade.php) starts its web worker from a blob URL. Forms may
/// post elsewhere for the GitHub App manifest flow, which posts to the provider's site (any
/// GitHub Enterprise host); the page gets there by client-side navigation, so this holds for all.
/// The new server page (livewire/server/create.blade.php) shows Vultr's logo from vultr.com. The
/// analytics views show `countryFlagUrl()` from flagcdn.com and `refererFaviconUrl()` from DuckDuckGo.
const CSP: &str = "default-src 'self'; script-src 'self'; worker-src 'self' blob:; style-src 'self' 'unsafe-inline'; \
                   img-src 'self' data: https://www.vultr.com https://flagcdn.com https://icons.duckduckgo.com; connect-src 'self'; font-src 'self' data:; \
                   frame-ancestors 'none'; base-uri 'self'; form-action 'self' https: http:";

/// What upstream answers for the document of a page that is refused before it renders. The page is
/// still the app shell, which shows the same error page from its own request.
enum PageAnswer {
    Status(StatusCode),
    Login,
}

/// `routes/web.php`: `/admin`, `/invitations/{uuid}`, and the admin-only security pages
/// (`/security/cloud-tokens`, `/security/cloud-init-scripts`, `/security/integration-tokens`)
/// are behind `auth` and policy checks (`Admin\\Index::mount`, `Controller::showInvitation`,
/// `CloudProviderTokenPolicy`, `CloudInitScriptPolicy`, `IntegrationTokenPolicy`).
async fn page_answer(state: &AppState, headers: &HeaderMap, path: &str) -> Option<PageAnswer> {
    let trimmed = path.trim_end_matches('/');
    let invitation = path
        .strip_prefix("/invitations/")
        .filter(|u| !u.is_empty() && !u.contains('/'));
    let admin_security = matches!(
        trimmed,
        "/security/cloud-tokens" | "/security/cloud-init-scripts" | "/security/integration-tokens"
    ) || trimmed
        .strip_prefix("/security/cloud-tokens/")
        .is_some_and(|u| !u.is_empty() && !u.contains('/'))
        || trimmed
            .strip_prefix("/security/cloud-init-scripts/")
            .is_some_and(|u| !u.is_empty() && !u.contains('/'));
    if trimmed != "/admin" && invitation.is_none() && !admin_security {
        return None;
    }
    let Ok(live) = crate::session::live_session(state, headers).await else {
        return Some(PageAnswer::Login);
    };
    let status = match invitation {
        Some(uuid) => crate::ui_teams::invitation_page_status(state, live.user.id, uuid)
            .await
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        None if admin_security => {
            if live.is_team_admin() {
                StatusCode::OK
            } else {
                StatusCode::FORBIDDEN
            }
        }
        None if crate::ui_subscription::admin_allowed(state, live.user.id, headers) => {
            StatusCode::OK
        }
        None => StatusCode::FORBIDDEN,
    };
    Some(PageAnswer::Status(status))
}

/// Maps a list page path to `(remembered_page_key, canvas_url, requires_team_wide)`,
/// mirroring `RemembersCanvasView` and `frontend/src/lib/canvasView.ts`.
fn canvas_page_for_path(path: &str) -> Option<(&'static str, String, bool)> {
    let trimmed = path.trim_end_matches('/');
    let segs: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    match segs.as_slice() {
        [] => Some(("dashboard", "/dashboard/canvas".into(), true)),
        ["servers"] => Some(("servers", "/servers/canvas".into(), true)),
        ["server", uuid, "resources"] => {
            Some(("server_resources", format!("/server/{uuid}/canvas"), true))
        }
        ["tags"] => Some(("tags", "/canvas/tags".into(), true)),
        ["projects"] => Some(("projects", "/projects/canvas".into(), false)),
        ["project", uuid] => Some(("project", format!("/project/{uuid}/canvas"), false)),
        ["project", uuid, "environment", env] => Some((
            "environment",
            format!("/project/{uuid}/environment/{env}/canvas"),
            false,
        )),
        ["shared-variables", "team"] => Some((
            "team_variables",
            "/shared-variables/team/canvas".into(),
            true,
        )),
        ["shared-variables", "project", uuid] => Some((
            "project_variables",
            format!("/shared-variables/project/{uuid}/canvas"),
            false,
        )),
        [
            "shared-variables",
            "environments",
            "project",
            uuid,
            "environment",
            env,
        ] => Some((
            "environment_variables",
            format!("/shared-variables/environments/project/{uuid}/environment/{env}/canvas"),
            false,
        )),
        ["shared-variables", "server", uuid] => Some((
            "server_variables",
            format!("/shared-variables/server/{uuid}/canvas"),
            true,
        )),
        _ => None,
    }
}

fn query_list_view(query: Option<&str>) -> Option<&'static str> {
    query.and_then(|q| {
        q.split('&').find_map(|pair| match pair.split_once('=') {
            Some(("view", "table")) => Some("table"),
            Some(("view", "grid")) => Some("grid"),
            Some(("view", "list")) => Some("list"),
            _ => None,
        })
    })
}

fn query_switches_to_list(query: Option<&str>) -> bool {
    query_list_view(query).is_some()
}

/// `RemembersCanvasView::prefersCanvasView`: returns the canvas URL to redirect to when the
/// user's cookie says `canvas` and `?view=table|grid|list` is not forcing list view.
fn canvas_redirect_target(
    path: &str,
    query: Option<&str>,
    user_id: i64,
    covers_whole_team: bool,
    cookie_header: Option<&str>,
) -> Option<String> {
    if query_switches_to_list(query) {
        return None;
    }
    let (page, target, team_wide) = canvas_page_for_path(path)?;
    if team_wide && !covers_whole_team {
        return None;
    }
    let wanted = format!("coolify_{user_id}_{page}_view=canvas");
    let has_cookie =
        cookie_header.is_some_and(|raw| raw.split(';').map(str::trim).any(|part| part == wanted));
    has_cookie.then_some(target)
}

pub async fn fallback(State(state): State<AppState>, mut req: Request) -> Response {
    let path = req.uri().path().to_string();
    let query = req.uri().query().map(str::to_owned);
    if is_api_path(&path) {
        let rate_headers = if crate::throttle_api::is_api_path(&path) {
            let ip = crate::auth::client_ip(&state, &req);
            match state.api_rate_limiter.check_ip(&path, ip) {
                crate::throttle_api::Outcome::Allowed(h) => h,
                crate::throttle_api::Outcome::Limited(res) => return res,
            }
        } else {
            None
        };
        let mut res = if upstream_has_route(req.method().as_str(), &path) {
            ApiError::NotPorted.into_response()
        } else {
            ApiError::RouteNotFound.into_response()
        };
        crate::throttle_api::apply_headers(&mut res, rate_headers);
        return res;
    }
    let Some(dir) = state.ui_dir.clone() else {
        return ApiError::RouteNotFound.into_response();
    };
    if !matches!(*req.method(), Method::GET | Method::HEAD) {
        return (StatusCode::METHOD_NOT_ALLOWED, "").into_response();
    }
    // 4.7.7 `SwitchToResourceTeam`: a direct link to a record of another team of the user.
    if *req.method() == Method::GET {
        crate::resource_team::switch_for_page(&state, req.headers(), &path).await;
    }
    let answer = page_answer(&state, &req.headers().clone(), &path).await;
    if matches!(answer, Some(PageAnswer::Login)) {
        return (StatusCode::FOUND, [(header::LOCATION, "/login")]).into_response();
    }
    let mut remembered_view_cookie: Option<String> = None;
    if answer.is_none()
        && *req.method() == Method::GET
        && let Some((page_key, _, _)) = canvas_page_for_path(&path)
        && let Ok(live) = crate::session::live_session(&state, req.headers()).await
    {
        let cookie_hdr = req
            .headers()
            .get(header::COOKIE)
            .and_then(|v| v.to_str().ok());
        if let Some(target) = canvas_redirect_target(
            &path,
            query.as_deref(),
            live.user.id,
            live.covers_whole_team(),
            cookie_hdr,
        ) {
            return (StatusCode::FOUND, [(header::LOCATION, target)]).into_response();
        }
        if let Some(mode) = query_list_view(query.as_deref()) {
            remembered_view_cookie = Some(format!(
                "coolify_{}_{page_key}_view={mode}; Path=/; Max-Age=31536000; SameSite=Lax",
                live.user.id
            ));
        }
    }
    if answer.is_some() {
        // A 304 would hide the status.
        req.headers_mut().remove(header::IF_MODIFIED_SINCE);
        req.headers_mut().remove(header::IF_NONE_MATCH);
    }
    let index = dir.join("index.html");
    let svc = ServeDir::new(&dir)
        .append_index_html_on_directories(true)
        .fallback(ServeFile::new(&index));
    let mut res = match svc.oneshot(req).await {
        Ok(r) => r.into_response(),
        Err(_) => return ApiError::Internal.into_response(),
    };
    if let Some(PageAnswer::Status(status)) = answer {
        *res.status_mut() = status;
    }
    if let Some(cookie) = remembered_view_cookie
        && let Ok(value) = HeaderValue::from_str(&cookie)
    {
        res.headers_mut().append(header::SET_COOKIE, value);
    }
    let h = res.headers_mut();
    let html = h
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|t| t.starts_with("text/html"));
    apply_security_headers(h, &path, html);
    res
}

fn apply_security_headers(h: &mut HeaderMap, path: &str, html: bool) {
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control(path, html)),
    );
}

/// Renders a styled HTML error page (the SPA shell tagged with the status code when `ui_dir`
/// is configured, or a standalone styled HTML fallback otherwise) with the given HTTP status.
pub(crate) fn html_error_page(state: &AppState, status: StatusCode, code: u16) -> Response {
    let body = state
        .ui_dir
        .as_ref()
        .and_then(|dir| std::fs::read_to_string(dir.join("index.html")).ok())
        .map(|html| {
            let tag = format!(r#"<meta name="coolify-error-code" content="{code}">"#);
            if let Some(pos) = html.find("</head>") {
                format!("{}{tag}{}", &html[..pos], &html[pos..])
            } else {
                format!("{tag}{html}")
            }
        })
        .unwrap_or_else(|| {
            let (title, description) = match code {
                403 => (
                    "You shall not pass!",
                    "You don't have permission to access this page.",
                ),
                404 => (
                    "How did you get here?",
                    "Sorry, we couldn't find the page you're looking for.",
                ),
                _ => (
                    "Wait, this is not cool...",
                    "There has been an error with the following error message:",
                ),
            };
            format!(
                r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>{code} | coolify-rs</title><style>body{{margin:0;min-height:100vh;display:grid;place-items:center;font-family:system-ui,-apple-system,sans-serif;background:#101010;color:#fff}}main{{max-width:32rem;padding:2rem;text-align:center}}.code{{font-size:3rem;font-weight:700;color:#ef4444;margin:0}}h1{{font-size:1.5rem;margin:.5rem 0}}p{{color:#a3a3a3}}a{{display:inline-block;margin:.75rem .35rem 0;padding:.5rem 1rem;border-radius:.5rem;border:1px solid #333;color:#fff;text-decoration:none}}</style></head><body><main><p class="code">{code}</p><h1>{title}</h1><p>{description}</p><div><a href="/">Dashboard</a><a href="/login">Login</a></div></main></body></html>"#
            )
        });
    let mut res = (
        status,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        body,
    )
        .into_response();
    apply_security_headers(res.headers_mut(), "/", true);
    res
}

/// Hashed assets can be cached forever; the HTML shell must not be. `PreventHtmlTransform`
/// (4.7.7): HTML also gets `no-transform` (RFC 9111), so a proxy that rewrites script tags, such
/// as Cloudflare Rocket Loader, leaves the page alone.
fn cache_control(path: &str, html: bool) -> &'static str {
    if path.starts_with("/assets/") {
        "public, max-age=31536000, immutable"
    } else if html {
        "no-cache, no-transform"
    } else {
        "no-cache"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_upstream_routes() {
        assert!(upstream_has_route("GET", "/api/v1/servers"));
        assert!(upstream_has_route("GET", "/ui/api/v1/servers"));
        assert!(upstream_has_route("POST", "/api/v1/servers/abc/validate"));
        assert!(!upstream_has_route("DELETE", "/api/v1/nope"));
        assert!(!upstream_has_route("GET", "/api/v1/nope"));
        assert!(!upstream_has_route("PUT", "/api/v1/servers"));
    }

    #[test]
    fn html_is_not_transformed_by_proxies() {
        assert_eq!(cache_control("/", true), "no-cache, no-transform");
        assert_eq!(cache_control("/project/x", true), "no-cache, no-transform");
        assert_eq!(cache_control("/favicon.png", false), "no-cache");
        assert_eq!(
            cache_control("/assets/index-abc.js", false),
            "public, max-age=31536000, immutable"
        );
    }

    #[test]
    fn api_paths() {
        assert!(is_api_path("/api/v1/x"));
        assert!(is_api_path("/ui/session"));
        assert!(!is_api_path("/projects"));
        assert!(!is_api_path("/apis"));
    }

    #[test]
    fn remembered_canvas_view_mapping_and_cookies() {
        assert_eq!(
            canvas_redirect_target(
                "/projects",
                None,
                1,
                true,
                Some("other=1; coolify_1_projects_view=canvas")
            )
            .as_deref(),
            Some("/projects/canvas")
        );
        // Switching back via ?view=table suppresses the redirect.
        assert_eq!(
            canvas_redirect_target(
                "/projects",
                Some("view=table"),
                1,
                true,
                Some("coolify_1_projects_view=canvas")
            ),
            None
        );
        // Cookie of another user does not redirect.
        assert_eq!(
            canvas_redirect_target(
                "/projects",
                None,
                1,
                true,
                Some("coolify_2_projects_view=canvas")
            ),
            None
        );
        // Project, environment and shared-variable canvases.
        assert_eq!(
            canvas_redirect_target(
                "/project/p1",
                None,
                1,
                false,
                Some("coolify_1_project_view=canvas")
            )
            .as_deref(),
            Some("/project/p1/canvas")
        );
        assert_eq!(
            canvas_redirect_target(
                "/project/p1/environment/e1",
                None,
                1,
                false,
                Some("coolify_1_environment_view=canvas")
            )
            .as_deref(),
            Some("/project/p1/environment/e1/canvas")
        );
        // Team-wide canvases only redirect when covers_whole_team is true.
        assert_eq!(
            canvas_redirect_target("/", None, 1, true, Some("coolify_1_dashboard_view=canvas"))
                .as_deref(),
            Some("/dashboard/canvas")
        );
        assert_eq!(
            canvas_redirect_target("/", None, 1, false, Some("coolify_1_dashboard_view=canvas")),
            None
        );
        assert_eq!(
            canvas_redirect_target(
                "/servers",
                None,
                1,
                true,
                Some("coolify_1_servers_view=canvas")
            )
            .as_deref(),
            Some("/servers/canvas")
        );
        assert_eq!(
            canvas_redirect_target(
                "/server/s1/resources",
                None,
                1,
                true,
                Some("coolify_1_server_resources_view=canvas")
            )
            .as_deref(),
            Some("/server/s1/canvas")
        );
        assert_eq!(
            canvas_redirect_target("/tags", None, 1, true, Some("coolify_1_tags_view=canvas"))
                .as_deref(),
            Some("/canvas/tags")
        );
        assert_eq!(
            canvas_redirect_target(
                "/tags/prod",
                None,
                1,
                true,
                Some("coolify_1_tags_view=canvas")
            ),
            None
        );
    }
}
