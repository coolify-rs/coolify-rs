//! Responses encoded exactly like Laravel's `JsonResponse` (PHP default
//! `json_encode` flags) plus the upstream error vocabulary.

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use coolify_compat::php_json;
use serde_json::{Value, json};

/// JSON body encoded with PHP's `json_encode` defaults.
#[derive(Debug)]
pub struct PhpJson(pub StatusCode, pub Value);

impl IntoResponse for PhpJson {
    fn into_response(self) -> Response {
        let body = php_json::encode(&self.1);
        let mut res = (self.0, body).into_response();
        res.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        res
    }
}

pub fn ok(v: Value) -> PhpJson {
    PhpJson(StatusCode::OK, v)
}

pub fn created(v: Value) -> PhpJson {
    PhpJson(StatusCode::CREATED, v)
}

/// `response($string)`: Laravel defaults to `text/html; charset=UTF-8`.
pub fn text(body: String) -> Response {
    let mut res = (StatusCode::OK, body).into_response();
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    res
}

/// Matches Laravel's `$request->expectsJson()` / `wantsJson()`: true when the highest-priority
/// `Accept` media type is JSON (`/json` or `+json`), or when an `XMLHttpRequest` accepts any
/// content type (`*/*` or missing `Accept`).
pub(crate) fn wants_json(headers: &axum::http::HeaderMap) -> bool {
    let mut best: Option<(f32, String)> = None;
    if let Some(accept) = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()) {
        for part in accept.split(',') {
            let mut pieces = part.split(';');
            let media = pieces
                .next()
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            if media.is_empty() {
                continue;
            }
            let mut q = 1.0_f32;
            for param in pieces {
                let p = param.trim();
                if let Some(val) = p.strip_prefix("q=").or_else(|| p.strip_prefix("Q="))
                    && let Ok(parsed) = val.trim().parse::<f32>()
                    && parsed.is_finite()
                {
                    q = parsed.clamp(0.0, 1.0);
                }
            }
            if q <= 0.0 {
                continue;
            }
            if best.as_ref().is_none_or(|(best_q, _)| q > *best_q) {
                best = Some((q, media));
            }
        }
    }
    let top = best.map(|(_, m)| m);
    if top
        .as_deref()
        .is_some_and(|m| m.contains("/json") || m.contains("+json"))
    {
        return true;
    }
    let is_xhr = headers
        .get("x-requested-with")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("XMLHttpRequest"));
    is_xhr && top.as_deref().is_none_or(|m| m == "*/*")
}

/// Static HTML error page for browser and webhook routes when the client did not request JSON.
/// Never interpolates internal error details.
pub(crate) fn html_error_page(status: StatusCode) -> Response {
    let code = status.as_u16();
    let (title, description) = match status {
        StatusCode::NOT_FOUND => (
            "How did you get here?",
            "Sorry, we couldn't find the page you're looking for.",
        ),
        StatusCode::INTERNAL_SERVER_ERROR => ("Wait, this is not cool...", "Server Error"),
        _ => (
            status.canonical_reason().unwrap_or("Error"),
            "An error occurred while processing your request.",
        ),
    };
    let html = format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{code} | {title}</title>\
         <style>body{{font-family:system-ui,sans-serif;margin:0;min-height:100vh;display:grid;place-items:center;background:#101010;color:#f5f5f5}}main{{text-align:center;padding:2rem}}h1{{font-size:3rem;margin:0 0 .5rem}}h2{{font-size:1.25rem;font-weight:600;margin:0 0 .5rem}}p{{color:#a3a3a3;margin:0}}</style>\
         </head><body><main><h1>{code}</h1><h2>{title}</h2><p>{description}</p></main></body></html>"
    );
    let mut res = (status, html).into_response();
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-transform"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(
            "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'",
        ),
    );
    res
}

/// Errors with upstream's exact status codes and bodies.
#[derive(Debug)]
pub enum ApiError {
    /// 401 `{"message":"Unauthenticated."}`
    Unauthenticated,
    /// 401 `{"message":"Invalid token."}` (`api.token.team`)
    InvalidToken,
    /// 403 `{"message":"Missing required team role."}`
    MissingTeamRole,
    /// 403 `{"message":"Missing required permissions: a, b"}`
    MissingAbilities(Vec<&'static str>),
    /// 403 `EnsureTokenBelongsToCurrentTeamMember::EXCEEDS_ACCESS_MESSAGE`, with the request
    /// context for the audit row.
    TokenExceedsAccess(Box<crate::auth::AuthCtx>),
    /// 403 `{"success":false,"message":"API is disabled."}`
    ApiDisabled,
    /// 403 `{"success":false,"message":"You are not allowed to access the API."}`
    IpNotAllowed,
    /// 403 policy denial.
    Unauthorized,
    /// `{"message": ...}` with an arbitrary status.
    Message(StatusCode, &'static str),
    /// `response()->json($body, $status)` with a body of its own.
    Status(StatusCode, Value),
    /// `abort($status, $message)`: Laravel's exception handler, pretty-printed JSON.
    Abort(StatusCode, &'static str),
    /// 422 `{"message":"Validation failed.","errors":{...}}`
    Validation(serde_json::Map<String, Value>),
    /// 422 Laravel `ValidationException` (message = first error).
    ValidationWithMessage(&'static str, serde_json::Map<String, Value>),
    /// 429 login throttle, with `Retry-After`.
    Throttled(u64),
    /// 400 `{"message":"Invalid request.","error": ...}`
    InvalidRequest(&'static str),
    /// 405 for GET on POST-only routes, with `Allow: POST`.
    PostRequired,
    /// 404 for unknown `/api/*` paths.
    RouteNotFound,
    /// 501: the route exists upstream but is not ported yet.
    NotPorted,
    /// 503: writes refused by the schema guard.
    ReadOnly(String),
    /// 500 without leaking details.
    Internal,
}

impl From<coolify_db::DbError> for ApiError {
    fn from(e: coolify_db::DbError) -> Self {
        match e {
            coolify_db::DbError::ReadOnly(reason) => Self::ReadOnly(reason),
            other => {
                tracing::error!(error = %other, "database error");
                Self::Internal
            }
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if let Self::Abort(status, m) = self {
            let body = php_json::encode_pretty(&json!({"message": m}));
            let mut res = (status, body).into_response();
            res.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            return res;
        }
        let (status, body) = match self {
            Self::Abort(..) => unreachable!("handled above"),
            Self::Unauthenticated => (
                StatusCode::UNAUTHORIZED,
                json!({"message": "Unauthenticated."}),
            ),
            Self::InvalidToken => (
                StatusCode::UNAUTHORIZED,
                json!({"message": "Invalid token."}),
            ),
            Self::MissingTeamRole => (
                StatusCode::FORBIDDEN,
                json!({"message": "Missing required team role."}),
            ),
            Self::MissingAbilities(a) => (
                StatusCode::FORBIDDEN,
                json!({"message": format!("Missing required permissions: {}", a.join(", "))}),
            ),
            Self::TokenExceedsAccess(_) => (
                StatusCode::FORBIDDEN,
                json!({"message": crate::auth::EXCEEDS_ACCESS_MESSAGE}),
            ),
            Self::ApiDisabled => (
                StatusCode::FORBIDDEN,
                json!({"success": false, "message": "API is disabled."}),
            ),
            Self::IpNotAllowed => (
                StatusCode::FORBIDDEN,
                json!({"success": false, "message": "You are not allowed to access the API."}),
            ),
            Self::Unauthorized => (
                StatusCode::FORBIDDEN,
                json!({"message": "You are not authorized to perform this action.", "error": "Unauthorized"}),
            ),
            Self::Message(status, m) => (status, json!({"message": m})),
            Self::Status(status, body) => (status, body),
            Self::Validation(errors) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"message": "Validation failed.", "errors": errors}),
            ),
            Self::ValidationWithMessage(m, errors) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({"message": m, "errors": errors}),
            ),
            Self::Throttled(secs) => {
                let mut res = PhpJson(
                    StatusCode::TOO_MANY_REQUESTS,
                    json!({"message": format!("Too many login attempts. Please try again in {secs} seconds.")}),
                )
                .into_response();
                if let Ok(v) = HeaderValue::from_str(&secs.to_string()) {
                    res.headers_mut().insert(header::RETRY_AFTER, v);
                }
                return res;
            }
            Self::InvalidRequest(e) => (
                StatusCode::BAD_REQUEST,
                json!({"message": "Invalid request.", "error": e}),
            ),
            Self::PostRequired => {
                let mut res = PhpJson(
                    StatusCode::METHOD_NOT_ALLOWED,
                    json!({"message": "This endpoint has changed to a POST request."}),
                )
                .into_response();
                res.headers_mut()
                    .insert(header::ALLOW, HeaderValue::from_static("POST"));
                return res;
            }
            Self::RouteNotFound => (
                StatusCode::NOT_FOUND,
                json!({"message": "Not found.", "docs": "https://coolify.io/docs"}),
            ),
            Self::NotPorted => (
                StatusCode::NOT_IMPLEMENTED,
                json!({"message": "This endpoint is not implemented in coolify-rs yet."}),
            ),
            Self::ReadOnly(reason) => (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"message": "coolify-rs is in read-only mode.", "reason": reason}),
            ),
            Self::Internal => (
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({"message": "Server Error"}),
            ),
        };
        let denied = policy_denied_reason(status, &body);
        let mut res = PhpJson(status, body).into_response();
        if let Some(reason) = denied {
            res.extensions_mut().insert(PolicyDenied(reason));
        }
        res
    }
}

/// An `AuthorizationException` that the API exception handler answered (403 with
/// `"error": "Unauthorized"`): the exception message, which `Handler::render()` writes to the
/// `api.auth.policy_denied` audit row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyDenied(pub String);

/// `$e->getMessage()` of a policy denial: a policy that answers false throws "This action is
/// unauthorized.", which the handler shows as its default message.
fn policy_denied_reason(status: StatusCode, body: &Value) -> Option<String> {
    if status != StatusCode::FORBIDDEN
        || body.get("error").and_then(Value::as_str) != Some("Unauthorized")
    {
        return None;
    }
    Some(match body.get("message").and_then(Value::as_str) {
        None | Some("You are not authorized to perform this action.") => {
            "This action is unauthorized.".to_owned()
        }
        Some(message) => message.to_owned(),
    })
}

pub type ApiResult<T = Response> = Result<T, ApiError>;

#[cfg(test)]
mod policy_denied_tests {
    use super::*;

    /// `Handler::render()` audits `AuthorizationException`s only, with their own message.
    #[test]
    fn policy_denials_carry_their_reason() {
        let reason = |e: ApiError| {
            e.into_response()
                .extensions()
                .get::<PolicyDenied>()
                .cloned()
        };
        assert_eq!(
            reason(ApiError::Unauthorized),
            Some(PolicyDenied("This action is unauthorized.".into()))
        );
        assert_eq!(
            reason(crate::auth::policy_denied("Only an admin can do this.")),
            Some(PolicyDenied("Only an admin can do this.".into()))
        );
        assert_eq!(reason(ApiError::MissingTeamRole), None);
        assert_eq!(
            reason(ApiError::Message(StatusCode::FORBIDDEN, "Forbidden.")),
            None
        );
    }

    #[test]
    fn content_negotiation_and_html_error_pages() {
        let mut h = axum::http::HeaderMap::new();
        assert!(!wants_json(&h));
        h.insert(
            header::ACCEPT,
            HeaderValue::from_static("text/html,*/*;q=0.8"),
        );
        assert!(!wants_json(&h));
        h.insert(header::ACCEPT, HeaderValue::from_static("*/*"));
        assert!(!wants_json(&h));
        h.insert(
            header::ACCEPT,
            HeaderValue::from_static("application/json, text/plain, */*"),
        );
        assert!(wants_json(&h));
        h.insert(
            header::ACCEPT,
            HeaderValue::from_static("text/html;q=0.5, application/vnd.api+json;q=0.9"),
        );
        assert!(wants_json(&h));

        let mut xhr = axum::http::HeaderMap::new();
        xhr.insert(
            "x-requested-with",
            HeaderValue::from_static("XMLHttpRequest"),
        );
        assert!(wants_json(&xhr));
        xhr.insert(header::ACCEPT, HeaderValue::from_static("text/html"));
        assert!(!wants_json(&xhr));

        let res404 = html_error_page(StatusCode::NOT_FOUND);
        assert_eq!(res404.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            res404
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(
            res404
                .headers()
                .get(header::X_CONTENT_TYPE_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        assert_eq!(
            res404
                .headers()
                .get(header::X_FRAME_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("DENY")
        );

        let res500 = html_error_page(StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(res500.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            res500
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/html; charset=utf-8")
        );
    }
}
