//! Internal REST API bridge (`CallsRestApi`) and declarative `RestActionTool`
//! execution (`App\Mcp\Tools\RestActionTool`).
//!
//! Sub-requests run through the real `/api/v1/*` router with the caller's bearer
//! token, client address, and an internal [`McpRestBridge`] request extension
//! that external HTTP callers can never attach, so every REST middleware check,
//! policy, validation rule, and audit log runs identically to upstream.

use std::collections::HashMap;
use std::sync::LazyLock;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, header};
use regex::Regex;
use serde_json::{Map, Value, json};
use tower::ServiceExt;

use crate::mcp::McpCtx;
use crate::mcp::response::{
    ToolOutcome, ensure_ability, ensure_confirmed, mcp_error, mcp_success,
    remove_never_returned_keys, respond, scrub_sensitive, token_can,
};

/// Server-side marker attached only to internal REST sub-requests from MCP tools.
/// Mirrors `$subRequest->attributes->set('mcp_rest_bridge', true)` in `CallsRestApi`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct McpRestBridge;

/// `CallsRestApi::$blockedRestPaths`: route prefixes MCP must never reach.
const BLOCKED_REST_PATHS: &[&str] = &[
    "api/v1/enable",
    "api/v1/disable",
    "api/v1/mcp/",
    "api/v1/feedback",
    "api/v1/sentinel/",
    "api/v1/settings/",
    "api/v1/teams",
];

const MAX_BODY_BYTES: usize = 1_048_576;

static PATH_PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{(\w+)\}").unwrap_or_else(|_| unreachable!()));

static SAFE_SEGMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.:\-]{0,254}$").unwrap_or_else(|_| unreachable!())
});

/// `CallsRestApi::isSafePathSegment`.
pub(crate) fn is_safe_path_segment(value: &Value) -> Option<String> {
    match value {
        Value::Number(n) => {
            let i = n.as_i64()?;
            (i >= 0).then(|| i.to_string())
        }
        Value::String(s) => {
            if SAFE_SEGMENT.is_match(s) && !s.contains("..") {
                Some(s.clone())
            } else {
                None
            }
        }
        _ => None,
    }
}

fn rawurlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn append_query_pairs(prefix: &str, value: &Value, pairs: &mut Vec<(String, String)>) {
    match value {
        Value::Null => {}
        Value::Bool(b) => pairs.push((
            prefix.to_owned(),
            if *b { "1".to_owned() } else { "0".to_owned() },
        )),
        Value::Number(n) => pairs.push((prefix.to_owned(), n.to_string())),
        Value::String(s) => pairs.push((prefix.to_owned(), s.clone())),
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                append_query_pairs(&format!("{prefix}[{i}]"), item, pairs);
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                let key = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}[{k}]")
                };
                append_query_pairs(&key, v, pairs);
            }
        }
    }
}

fn encode_query_string(body: &Map<String, Value>) -> String {
    let mut pairs = Vec::new();
    for (k, v) in body {
        append_query_pairs(k, v, &mut pairs);
    }
    pairs
        .into_iter()
        .map(|(k, v)| format!("{}={}", rawurlencode(&k), rawurlencode(&v)))
        .collect::<Vec<_>>()
        .join("&")
}

#[derive(Debug)]
pub(crate) struct RestResult {
    pub status: u16,
    pub body: Value,
}

/// `CallsRestApi::callRestApi`.
pub(crate) async fn call_rest_api(
    ctx: &McpCtx,
    method: &str,
    path: &str,
    path_params: &HashMap<String, Value>,
    body: &Map<String, Value>,
) -> Result<RestResult, String> {
    let mut resolved = String::with_capacity(path.len());
    let mut last = 0;
    for caps in PATH_PLACEHOLDER.captures_iter(path) {
        let Some(whole) = caps.get(0) else { continue };
        let Some(name_match) = caps.get(1) else {
            continue;
        };
        let name = name_match.as_str();
        let Some(val) = path_params.get(name).and_then(is_safe_path_segment) else {
            return Err(format!("{name} is missing or has invalid characters."));
        };
        resolved.push_str(&path[last..whole.start()]);
        resolved.push_str(&rawurlencode(&val));
        last = whole.end();
    }
    resolved.push_str(&path[last..]);

    let mut uri = format!("/api/v1/{}", resolved.trim_start_matches('/'));
    let trimmed = uri.trim_start_matches('/');
    if BLOCKED_REST_PATHS.iter().any(|b| trimmed.starts_with(b)) {
        return Err("This API route is not available through MCP.".to_owned());
    }

    let json_body = serde_json::to_string(body).map_err(|_| "Invalid request body.".to_owned())?;
    if json_body.len() > MAX_BODY_BYTES {
        return Err("Request data is too large.".to_owned());
    }

    let uses_query_string = matches!(method, "GET" | "DELETE");
    if uses_query_string && !body.is_empty() {
        let qs = encode_query_string(body);
        if !qs.is_empty() {
            uri.push('?');
            uri.push_str(&qs);
        }
    }

    let mut builder = Request::builder().method(method).uri(&uri);
    if let Some(bearer) = &ctx.bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
    }
    builder = builder
        .header(header::ACCEPT, "application/json")
        .header(header::CONTENT_TYPE, "application/json");
    if let Some(ua) = ctx.headers.get(header::USER_AGENT) {
        builder = builder.header(header::USER_AGENT, ua.clone());
    }
    for name in [
        "x-forwarded-for",
        "x-real-ip",
        "x-forwarded-proto",
        "x-forwarded-host",
        "host",
    ] {
        if let Some(v) = ctx.headers.get(name) {
            builder = builder.header(name, v.clone());
        }
    }

    let req_body = if uses_query_string {
        Body::empty()
    } else {
        Body::from(json_body)
    };
    let mut sub_req = builder
        .body(req_body)
        .map_err(|_| "Failed to construct internal API request.".to_owned())?;
    sub_req.extensions_mut().insert(McpRestBridge);
    if let Some(peer) = ctx.peer {
        sub_req.extensions_mut().insert(ConnectInfo(peer));
    }

    let router = crate::router(ctx.state.clone());
    let response = router
        .oneshot(sub_req)
        .await
        .map_err(|_| "Something went wrong while processing the request.".to_owned())?;

    let status = response.status().as_u16();
    let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024)
        .await
        .unwrap_or_default();
    let raw_text = String::from_utf8_lossy(&bytes).into_owned();

    let body_value = match serde_json::from_str::<Value>(&raw_text) {
        Ok(v) if v.is_object() || v.is_array() => {
            let cleaned = remove_never_returned_keys(v);
            if ctx.auth.can_read_sensitive {
                cleaned
            } else {
                scrub_sensitive(cleaned, &["id"])
            }
        }
        _ => json!({"message": raw_text}),
    };

    Ok(RestResult {
        status,
        body: body_value,
    })
}

/// One action of a [`RestActionSpec`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct ActionSpec {
    pub name: &'static str,
    pub method: &'static str,
    pub path: Option<&'static str>,
    pub paths: &'static [(&'static str, &'static str)],
    pub ability: &'static str,
    pub confirm: bool,
    pub description: &'static str,
}

/// Tool annotations (`IsReadOnly`, `IsDestructive`, `IsIdempotent`, `IsOpenWorld`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct ToolAnnotations {
    pub read_only: bool,
    pub destructive: bool,
    pub idempotent: bool,
    pub open_world: bool,
}

impl ToolAnnotations {
    pub const READ_ONLY: Self = Self {
        read_only: true,
        destructive: false,
        idempotent: false,
        open_world: false,
    };

    pub const READ_ONLY_OPEN: Self = Self {
        read_only: true,
        destructive: false,
        idempotent: false,
        open_world: true,
    };

    pub const MUTATING: Self = Self {
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: false,
    };

    pub const MUTATING_NON_DESTRUCTIVE: Self = Self {
        read_only: false,
        destructive: false,
        idempotent: false,
        open_world: false,
    };

    pub const MUTATING_IDEMPOTENT: Self = Self {
        read_only: false,
        destructive: true,
        idempotent: true,
        open_world: false,
    };

    pub const MUTATING_OPEN: Self = Self {
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: true,
    };

    pub fn to_json(self, title: &str) -> Value {
        let mut m = Map::new();
        m.insert("title".into(), Value::String(title.to_owned()));
        m.insert("readOnlyHint".into(), Value::Bool(self.read_only));
        if self.destructive {
            m.insert("destructiveHint".into(), Value::Bool(true));
        }
        if self.idempotent {
            m.insert("idempotentHint".into(), Value::Bool(true));
        }
        if self.open_world {
            m.insert("openWorldHint".into(), Value::Bool(true));
        }
        Value::Object(m)
    }
}

/// Declarative specification of a `RestActionTool` subclass.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RestActionSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub annotations: ToolAnnotations,
    pub actions: &'static [ActionSpec],
    pub path_params: &'static [(&'static str, &'static str)],
    pub data_description: &'static str,
}

impl RestActionSpec {
    pub fn available_actions(&self, ctx: &McpCtx) -> Vec<&'static ActionSpec> {
        self.actions
            .iter()
            .filter(|a| token_can(&ctx.auth, a.ability))
            .collect()
    }

    pub fn should_register(&self, ctx: &McpCtx) -> bool {
        self.actions.iter().any(|a| token_can(&ctx.auth, a.ability))
    }

    /// JSON Schema for `tools/list`, mirroring `RestActionTool::schema`.
    pub fn input_schema(&self, ctx: &McpCtx) -> Value {
        let avail = self.available_actions(ctx);
        let action_lines = avail
            .iter()
            .map(|a| {
                let confirm = if a.confirm {
                    " (needs confirm=true)"
                } else {
                    ""
                };
                format!("{}: {}{}", a.name, a.description, confirm)
            })
            .collect::<Vec<_>>()
            .join("; ");
        let action_names: Vec<&str> = avail.iter().map(|a| a.name).collect();

        let mut props = Map::new();
        props.insert(
            "action".into(),
            json!({
                "type": "string",
                "enum": action_names,
                "description": action_lines,
            }),
        );

        let mut resources: Vec<&str> = Vec::new();
        for a in &avail {
            for (r, _) in a.paths {
                if !resources.contains(r) {
                    resources.push(*r);
                }
            }
        }
        if !resources.is_empty() {
            props.insert(
                "resource".into(),
                json!({
                    "type": "string",
                    "enum": resources,
                    "description": format!(
                        "Resource type for actions that support several ({}).",
                        resources.join(" | ")
                    ),
                }),
            );
        }

        for (param, desc) in self.path_params {
            props.insert(
                (*param).to_owned(),
                json!({"type": "string", "description": desc}),
            );
        }

        if !self.data_description.is_empty() {
            props.insert(
                "data".into(),
                json!({"type": "object", "description": self.data_description}),
            );
        }

        if avail.iter().any(|a| a.confirm) {
            props.insert(
                "confirm".into(),
                json!({"type": "boolean", "description": "Must be true for destructive actions."}),
            );
        }

        json!({
            "type": "object",
            "properties": Value::Object(props),
            "required": ["action"],
        })
    }

    /// Executes the tool, mirroring `RestActionTool::handle`.
    pub async fn handle(&self, ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
        let avail = self.available_actions(ctx);
        let action_name = args.get("action").and_then(Value::as_str);
        let Some(action) = action_name.and_then(|n| self.actions.iter().find(|a| a.name == n))
        else {
            let names: Vec<&str> = avail.iter().map(|a| a.name).collect();
            return mcp_error(
                ctx,
                self.name,
                &format!("action must be one of: {}.", names.join(", ")),
                Map::new(),
            )
            .await;
        };

        if let Some(err) = ensure_ability(ctx, action.ability, self.name).await {
            return err;
        }

        if action.confirm {
            let label = format!("{} {}", self.name, action.name);
            if let Some(err) = ensure_confirmed(ctx, self.name, args, &label).await {
                return err;
            }
        }

        let path = if !action.paths.is_empty() {
            let res = args.get("resource").and_then(Value::as_str);
            let Some((_, matched)) = res.and_then(|r| action.paths.iter().find(|(k, _)| *k == r))
            else {
                let allowed: Vec<&str> = action.paths.iter().map(|(k, _)| *k).collect();
                return mcp_error(
                    ctx,
                    self.name,
                    &format!("resource must be one of: {}.", allowed.join(", ")),
                    Map::new(),
                )
                .await;
            };
            *matched
        } else {
            action.path.unwrap_or_default()
        };

        let data: Map<String, Value> = match args.get("data") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(m)) => m.clone(),
            Some(Value::Array(a)) if a.is_empty() => Map::new(),
            Some(_) => {
                return mcp_error(ctx, self.name, "data must be a JSON object.", Map::new()).await;
            }
        };

        let mut path_params: HashMap<String, Value> = HashMap::new();
        for (param, _) in self.path_params {
            if let Some(v) = args.get(*param)
                && !v.is_null()
            {
                if !(v.is_string() || v.is_number() || v.is_boolean()) {
                    return mcp_error(
                        ctx,
                        self.name,
                        &format!("{param} must be a string."),
                        Map::new(),
                    )
                    .await;
                }
                path_params.insert((*param).to_owned(), v.clone());
            }
        }

        let result = match call_rest_api(ctx, action.method, path, &path_params, &data).await {
            Ok(r) => r,
            Err(msg) => return mcp_error(ctx, self.name, &msg, Map::new()).await,
        };

        let mut audit_ctx = Map::new();
        audit_ctx.insert("action".into(), Value::String(action.name.to_owned()));
        if let Some(r) = args.get("resource") {
            audit_ctx.insert("resource".into(), r.clone());
        }
        audit_ctx.insert("status".into(), json!(result.status));
        for (k, v) in &path_params {
            let s = v.as_str().map_or_else(|| v.to_string(), ToOwned::to_owned);
            audit_ctx.insert(k.clone(), Value::String(s));
        }

        if result.status >= 400 {
            let mut message = result
                .body
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Request failed.")
                .to_owned();
            let is_compound = |v: &&Value| v.is_object() || v.is_array();
            if let Some(errors) = result.body.get("errors").filter(is_compound)
                && let Ok(encoded) = serde_json::to_string(errors)
            {
                message.push(' ');
                message.push_str(&encoded);
            }
            if let Some(conflict) = result.body.get("conflict").filter(is_compound)
                && let Ok(encoded) = serde_json::to_string(&json!({"conflict": conflict}))
            {
                message.push(' ');
                message.push_str(&encoded);
            }
            return mcp_error(ctx, self.name, &message, audit_ctx).await;
        }

        let body_data = if result.body.is_object() || result.body.is_array() {
            result.body
        } else {
            json!([])
        };
        let payload = respond(ctx, body_data, Vec::new(), None);
        mcp_success(ctx, self.name, payload, audit_ctx).await
    }
}
