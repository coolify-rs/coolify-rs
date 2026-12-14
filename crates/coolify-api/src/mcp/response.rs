//! Response building, sensitive-key scrubbing, log redaction, pagination,
//! HATEOAS action suggestions, and tool audit helpers (`BuildsResponse`,
//! `ResolvesTeam`, `McpStatusFilters`).

use std::sync::LazyLock;

use coolify_domain::Ability;
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::auth::AuthCtx;
use crate::mcp::{McpCtx, tool_visible};

pub(crate) const DEFAULT_PER_PAGE: usize = 50;
pub(crate) const MAX_PER_PAGE: usize = 100;

/// Result of calling one MCP tool.
#[derive(Debug, Clone)]
pub(crate) struct ToolOutcome {
    pub is_error: bool,
    pub text: String,
}

impl ToolOutcome {
    pub fn ok_json(v: &Value) -> Self {
        Self {
            is_error: false,
            text: serde_json::to_string(v).unwrap_or_else(|_| "{}".to_owned()),
        }
    }

    pub fn error(msg: impl Into<String>) -> Self {
        Self {
            is_error: true,
            text: msg.into(),
        }
    }
}

/// `BuildsResponse::$sensitiveKeys`: keys removed at any depth from `get_*` and
/// non-sensitive REST bridge responses.
pub(crate) const SENSITIVE_KEYS: &[&str] = &[
    // raw IDs / morph types (uuid is the public identifier)
    "id",
    "team_id",
    "tokenable_id",
    "tokenable_type",
    "server_id",
    "private_key_id",
    "cloud_provider_token_id",
    "hetzner_server_id",
    "digitalocean_droplet_id",
    "hostinger_virtual_machine_id",
    "environment_id",
    "destination_id",
    "source_id",
    "repository_project_id",
    "application_id",
    "service_id",
    "project_id",
    "parent_id",
    "resourceable",
    "resourceable_id",
    "resourceable_type",
    "destination_type",
    "source_type",
    "tokenable",
    "build_server_id",
    "horizon_job_id",
    "horizon_job_worker",
    "current_process_id",
    "app_id",
    "installation_id",
    // sentinel / observability secrets
    "sentinel_token",
    "sentinel_custom_url",
    "logdrain_newrelic_license_key",
    "logdrain_axiom_api_key",
    "logdrain_custom_config",
    "logdrain_custom_config_parser",
    // database passwords
    "postgres_password",
    "dragonfly_password",
    "keydb_password",
    "redis_password",
    "mongo_initdb_root_password",
    "mariadb_password",
    "mariadb_root_password",
    "mysql_password",
    "mysql_root_password",
    "clickhouse_admin_password",
    // app/env secrets
    "value",
    "real_value",
    "http_basic_auth_password",
    "git_https_password",
    // free-form commands / configurations can embed credentials
    "git_full_url",
    "install_command",
    "build_command",
    "start_command",
    "health_check_command",
    "health_check_response_text",
    "custom_docker_run_options",
    "pre_deployment_command",
    "post_deployment_command",
    "docker_compose_custom_start_command",
    "docker_compose_custom_build_command",
    "custom_nginx_configuration",
    // raw database configuration blobs
    "postgres_conf",
    "mysql_conf",
    "mariadb_conf",
    "mongo_conf",
    "redis_conf",
    "keydb_conf",
    // database connection strings embed credentials
    "internal_db_url",
    "external_db_url",
    "init_scripts",
    // webhook / oauth / key secrets
    "manual_webhook_secret_bitbucket",
    "manual_webhook_secret_gitea",
    "manual_webhook_secret_github",
    "manual_webhook_secret_gitlab",
    "client_secret",
    "webhook_secret",
    "client_id",
    "private_key",
    "public_key",
    // bulky / unsafe blobs
    "dockerfile",
    "docker_compose",
    "docker_compose_raw",
    "last_saved_proxy_configuration",
    "custom_labels",
    "environment_variables",
    "environment_variables_preview",
    "validation_logs",
    "server_metadata",
    "logs",
    "configuration_snapshot",
    "configuration_diff",
    "fs_path",
    "content",
    "file_storage_content",
];

/// `CallsRestApi::$neverReturnKeyPattern`: response keys never returned to MCP clients.
static NEVER_RETURN_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(private_key|secret|api_key|license_key|user_key|webhook_url|password|^(internal|external)_db_url$|(^|_)token$)",
    )
    .unwrap_or_else(|_| unreachable!())
});

/// `BuildsResponse::scrubSensitive`.
pub(crate) fn scrub_sensitive(value: Value, public_keys: &[&str]) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if SENSITIVE_KEYS.contains(&k.as_str()) && !public_keys.contains(&k.as_str()) {
                    continue;
                }
                out.insert(k, scrub_sensitive(v, public_keys));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|v| scrub_sensitive(v, public_keys))
                .collect(),
        ),
        other => other,
    }
}

/// `CallsRestApi::removeNeverReturnedKeys`.
pub(crate) fn remove_never_returned_keys(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                if NEVER_RETURN_KEY.is_match(&k) {
                    continue;
                }
                out.insert(k, remove_never_returned_keys(v));
            }
            Value::Object(out)
        }
        Value::Array(items) => {
            Value::Array(items.into_iter().map(remove_never_returned_keys).collect())
        }
        other => other,
    }
}

/// `BuildsResponse::redactLogText`.
pub(crate) fn redact_log_text(text: &str, known: &[&str], locked: &[&str]) -> String {
    coolify_compat::redact::redact_text(text, known, locked)
}

/// `ChecksTokenAbilities::currentTokenCan`.
pub(crate) fn token_can(auth: &AuthCtx, ability: &str) -> bool {
    if auth.abilities.can(Ability::Root) {
        return true;
    }
    match ability {
        "read" => auth.abilities.can(Ability::Read),
        "write" => auth.abilities.can(Ability::Write),
        "deploy" => auth.abilities.can(Ability::Deploy),
        "delete" => auth.abilities.can(Ability::Delete),
        "read:sensitive" => auth.abilities.can(Ability::ReadSensitive),
        "write:sensitive" => auth.abilities.can(Ability::WriteSensitive),
        _ => false,
    }
}

/// `ResolvesTeam::auditMcpTool`.
pub(crate) async fn audit_mcp_tool(
    ctx: &McpCtx,
    tool: &str,
    outcome: &str,
    extra: Map<String, Value>,
) {
    let mut payload = Map::new();
    payload.insert("tool".into(), Value::String(tool.to_owned()));
    payload.insert("team_id".into(), Value::from(ctx.auth.team_id));
    payload.insert("outcome".into(), Value::String(outcome.to_owned()));
    for (k, v) in extra {
        payload.insert(k, v);
    }
    crate::audit::log(
        &ctx.state,
        &ctx.auth,
        &ctx.meta,
        "mcp.tool.called",
        Value::Object(payload),
        "info",
    )
    .await;
}

/// `ResolvesTeam::ensureAbility`.
pub(crate) async fn ensure_ability(ctx: &McpCtx, ability: &str, tool: &str) -> Option<ToolOutcome> {
    if token_can(&ctx.auth, ability) {
        return None;
    }
    let mut extra = Map::new();
    extra.insert("reason".into(), Value::String("missing_ability".into()));
    extra.insert("required_ability".into(), Value::String(ability.to_owned()));
    audit_mcp_tool(ctx, tool, "denied", extra).await;
    Some(ToolOutcome::error(format!(
        "Missing required permissions: {ability}"
    )))
}

/// `ResolvesTeam::ensureConfirmed`.
pub(crate) async fn ensure_confirmed(
    ctx: &McpCtx,
    tool: &str,
    args: &Map<String, Value>,
    action_label: &str,
) -> Option<ToolOutcome> {
    if parse_bool(args.get("confirm")) {
        return None;
    }
    Some(
        mcp_error(
            ctx,
            tool,
            &format!("{action_label} requires confirm=true."),
            Map::new(),
        )
        .await,
    )
}

/// `ResolvesTeam::mcpSuccess`.
pub(crate) async fn mcp_success(
    ctx: &McpCtx,
    tool: &str,
    payload: Value,
    context: Map<String, Value>,
) -> ToolOutcome {
    audit_mcp_tool(ctx, tool, "success", context).await;
    ToolOutcome::ok_json(&payload)
}

/// `ResolvesTeam::mcpError`.
pub(crate) async fn mcp_error(
    ctx: &McpCtx,
    tool: &str,
    message: &str,
    mut context: Map<String, Value>,
) -> ToolOutcome {
    context.insert("reason".into(), Value::String(message.to_owned()));
    audit_mcp_tool(ctx, tool, "error", context).await;
    ToolOutcome::error(message)
}

pub(crate) fn ctx_resource_uuid(uuid: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("resource_uuid".into(), Value::String(uuid.to_owned()));
    m
}

/// `BuildsResponse::respond`.
pub(crate) fn respond(
    ctx: &McpCtx,
    data: Value,
    actions: Vec<Value>,
    pagination: Option<Value>,
) -> Value {
    let mut payload = Map::new();
    payload.insert("data".into(), data);
    let visible = only_visible_tools(ctx, actions);
    if !visible.is_empty() {
        payload.insert("_actions".into(), Value::Array(visible));
    }
    if let Some(p) = pagination {
        payload.insert("_pagination".into(), p);
    }
    Value::Object(payload)
}

/// `BuildsResponse::onlyVisibleTools`.
pub(crate) fn only_visible_tools(ctx: &McpCtx, suggestions: Vec<Value>) -> Vec<Value> {
    suggestions
        .into_iter()
        .filter(|s| {
            s.get("tool")
                .and_then(Value::as_str)
                .is_some_and(|name| tool_visible(ctx, name))
        })
        .collect()
}

/// Pagination inputs normalized like `BuildsResponse::paginationArgs`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PaginationArgs {
    pub page: usize,
    pub per_page: usize,
    pub offset: usize,
}

pub(crate) fn pagination_args(
    args: &Map<String, Value>,
    default_per_page: usize,
    max_per_page: usize,
) -> PaginationArgs {
    let raw_page = parse_int(args.get("page")).unwrap_or(1);
    let page = usize::try_from(raw_page.max(1)).unwrap_or(1);
    let raw_per_page = parse_int(args.get("per_page")).unwrap_or(default_per_page as i64);
    let per_page =
        usize::try_from(raw_per_page.clamp(1, max_per_page as i64)).unwrap_or(default_per_page);
    let offset = page.saturating_sub(1).saturating_mul(per_page);
    PaginationArgs {
        page,
        per_page,
        offset,
    }
}

/// `BuildsResponse::paginationMeta`.
pub(crate) fn pagination_meta(
    tool: &str,
    args: &PaginationArgs,
    total: usize,
    extra: Map<String, Value>,
) -> Value {
    let per_page = args.per_page.max(1);
    let total_pages = total.div_ceil(per_page);
    let mut meta = Map::new();
    meta.insert("page".into(), json!(args.page));
    meta.insert("per_page".into(), json!(args.per_page));
    meta.insert("total".into(), json!(total));
    meta.insert("total_pages".into(), json!(total_pages));
    if args.page < total_pages {
        let mut next_args = extra;
        next_args.insert("page".into(), json!(args.page + 1));
        next_args.insert("per_page".into(), json!(args.per_page));
        meta.insert(
            "next".into(),
            json!({
                "tool": tool,
                "args": Value::Object(next_args),
            }),
        );
    }
    Value::Object(meta)
}

/// `McpStatusFilters::looksHealthy`.
pub(crate) fn looks_healthy(status: Option<&str>) -> bool {
    let Some(status) = status.filter(|s| !s.trim().is_empty()) else {
        return false;
    };
    let s = status.to_ascii_lowercase();
    if s.contains("unhealthy")
        || s.contains("degraded")
        || s.contains("exited")
        || s.contains("restarting")
    {
        return false;
    }
    s.starts_with("running")
}

/// SQL/in-memory equivalent of `McpStatusFilters::scopeNotHealthyRunning`.
pub(crate) fn is_not_healthy_running(status: Option<&str>) -> bool {
    let Some(status) = status.filter(|s| !s.is_empty()) else {
        return true;
    };
    let s = status.to_ascii_lowercase();
    !s.starts_with("running")
        || s.contains("unhealthy")
        || s.contains("degraded")
        || s.contains("restarting")
}

/// PHP `filter_var($v, FILTER_VALIDATE_BOOLEAN)`.
pub(crate) fn parse_bool(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64() == Some(1) || n.as_f64() == Some(1.0),
        Some(Value::String(s)) => matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes"
        ),
        _ => false,
    }
}

/// Parses an integer argument as PHP `(int)` / `FILTER_VALIDATE_INT`.
pub(crate) fn parse_int(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        Some(Value::Bool(b)) => Some(i64::from(*b)),
        _ => None,
    }
}

/// Strict integer check (`filter_var(..., FILTER_VALIDATE_INT)`).
pub(crate) fn parse_strict_int(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64(),
        Some(Value::String(s)) => {
            let t = s.trim();
            let digits = t.strip_prefix(['-', '+']).unwrap_or(t);
            if digits.is_empty()
                || !digits.chars().all(|c| c.is_ascii_digit())
                || (digits.len() > 1 && digits.starts_with('0'))
            {
                return None;
            }
            t.parse::<i64>().ok()
        }
        _ => None,
    }
}

/// Validates an optional non-empty string filter argument.
pub(crate) fn optional_non_empty_str<'a>(
    args: &'a Map<String, Value>,
    key: &str,
    trim_check: bool,
    err: &'static str,
) -> Result<Option<&'a str>, &'static str> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let empty = if trim_check {
                s.trim().is_empty()
            } else {
                s.is_empty()
            };
            if empty {
                Err(err)
            } else {
                Ok(Some(s.as_str()))
            }
        }
        Some(_) => Err(err),
    }
}

pub(crate) fn required_non_empty_str<'a>(
    args: &'a Map<String, Value>,
    key: &str,
    err: &'static str,
) -> Result<&'a str, &'static str> {
    match args.get(key) {
        Some(Value::String(s)) if !s.is_empty() => Ok(s.as_str()),
        _ => Err(err),
    }
}

/// `BuildsResponse::actionsForApplication`.
pub(crate) fn actions_for_application(uuid: &str, status: Option<&str>) -> Vec<Value> {
    let mut actions = vec![
        json!({"tool": "get_application", "args": {"uuid": uuid}, "hint": "Full details"}),
        json!({"tool": "list_env_keys", "args": {"resource": "application", "uuid": uuid}, "hint": "Env key names (no values)"}),
        json!({"tool": "list_deployments", "args": {"application_uuid": uuid}, "hint": "Deployment history"}),
        json!({"tool": "list_application_previews", "args": {"uuid": uuid}, "hint": "PR preview deployments"}),
        json!({"tool": "list_storages", "args": {"resource": "application", "uuid": uuid}, "hint": "Volumes / file mounts"}),
        json!({"tool": "list_scheduled_tasks", "args": {"resource": "application", "uuid": uuid}, "hint": "Scheduled tasks"}),
    ];
    let s = status.unwrap_or_default().to_ascii_lowercase();
    if s.starts_with("running") {
        actions.push(json!({"tool": "get_logs", "args": {"resource": "application", "uuid": uuid}, "hint": "Live container logs (requires running)"}));
        actions.push(json!({"tool": "control", "args": {"resource": "application", "action": "restart", "uuid": uuid}, "hint": "Restart (needs deploy ability)"}));
        actions.push(json!({"tool": "control", "args": {"resource": "application", "action": "stop", "uuid": uuid, "confirm": true}, "hint": "Stop (needs deploy + confirm)"}));
    } else {
        actions.push(json!({"tool": "deploy", "args": {"uuid": uuid}, "hint": "Deploy/start (needs deploy ability)"}));
        actions.push(json!({"tool": "control", "args": {"resource": "application", "action": "start", "uuid": uuid}, "hint": "Start (needs deploy ability)"}));
    }
    actions
}

/// `BuildsResponse::actionsForDatabase`.
pub(crate) fn actions_for_database(uuid: &str, status: Option<&str>) -> Vec<Value> {
    let mut actions = vec![
        json!({"tool": "get_database", "args": {"uuid": uuid}, "hint": "Full details"}),
        json!({"tool": "list_env_keys", "args": {"resource": "database", "uuid": uuid}, "hint": "Env key names (no values)"}),
        json!({"tool": "list_database_backups", "args": {"uuid": uuid}, "hint": "Backup schedules"}),
        json!({"tool": "list_storages", "args": {"resource": "database", "uuid": uuid}, "hint": "Volumes / file mounts"}),
    ];
    let s = status.unwrap_or_default().to_ascii_lowercase();
    if s.starts_with("running") {
        actions.push(json!({"tool": "get_logs", "args": {"resource": "database", "uuid": uuid}, "hint": "Live logs if running"}));
        actions.push(json!({"tool": "control", "args": {"resource": "database", "action": "restart", "uuid": uuid}, "hint": "Restart (needs deploy ability)"}));
    } else {
        actions.push(json!({"tool": "control", "args": {"resource": "database", "action": "start", "uuid": uuid}, "hint": "Start (needs deploy ability)"}));
    }
    actions
}

/// `BuildsResponse::actionsForService`.
pub(crate) fn actions_for_service(uuid: &str, status: Option<&str>) -> Vec<Value> {
    let mut actions = vec![
        json!({"tool": "get_service", "args": {"uuid": uuid}, "hint": "Full details"}),
        json!({"tool": "list_service_applications", "args": {"uuid": uuid}, "hint": "Service applications"}),
        json!({"tool": "list_service_databases", "args": {"uuid": uuid}, "hint": "Service databases"}),
        json!({"tool": "list_env_keys", "args": {"resource": "service", "uuid": uuid}, "hint": "Env key names (no values)"}),
        json!({"tool": "list_storages", "args": {"resource": "service", "uuid": uuid}, "hint": "Volumes / file mounts"}),
        json!({"tool": "list_scheduled_tasks", "args": {"resource": "service", "uuid": uuid}, "hint": "Scheduled tasks"}),
    ];
    let s = status.unwrap_or_default().to_ascii_lowercase();
    if s.contains("running") {
        actions.push(json!({"tool": "get_logs", "args": {"resource": "service", "uuid": uuid}, "hint": "Live logs if running"}));
        actions.push(json!({"tool": "control", "args": {"resource": "service", "action": "restart", "uuid": uuid}, "hint": "Restart (needs deploy ability)"}));
    } else {
        actions.push(json!({"tool": "control", "args": {"resource": "service", "action": "start", "uuid": uuid}, "hint": "Start (needs deploy ability)"}));
    }
    actions
}

/// `BuildsResponse::actionsForServer`.
pub(crate) fn actions_for_server(uuid: &str) -> Vec<Value> {
    vec![
        json!({"tool": "get_server", "args": {"uuid": uuid}, "hint": "Full details"}),
        json!({"tool": "get_server_domains", "args": {"uuid": uuid}, "hint": "Domains on this server"}),
        json!({"tool": "get_server_resources", "args": {"uuid": uuid}, "hint": "Resources on this server"}),
        json!({"tool": "list_destinations", "args": {"server_uuid": uuid}, "hint": "Docker destinations"}),
    ]
}

/// `BuildsResponse::actionsForProject`.
pub(crate) fn actions_for_project(uuid: &str) -> Vec<Value> {
    vec![
        json!({"tool": "get_project", "args": {"uuid": uuid}, "hint": "Project details"}),
        json!({"tool": "list_applications", "args": {"project_uuid": uuid}, "hint": "Applications in project"}),
        json!({"tool": "list_services", "args": {"project_uuid": uuid}, "hint": "Services in project"}),
        json!({"tool": "list_databases", "args": {"project_uuid": uuid}, "hint": "Databases in project"}),
    ]
}

/// `BuildsResponse::actionsForDeployment`.
pub(crate) fn actions_for_deployment(
    deployment_uuid: &str,
    application_uuid: Option<&str>,
) -> Vec<Value> {
    let mut actions = vec![
        json!({"tool": "get_deployment", "args": {"uuid": deployment_uuid}, "hint": "Deployment details"}),
    ];
    if let Some(app_uuid) = application_uuid.filter(|u| !u.is_empty()) {
        actions.push(json!({"tool": "get_application", "args": {"uuid": app_uuid}, "hint": "Parent application"}));
        actions.push(json!({"tool": "get_logs", "args": {"resource": "application", "uuid": app_uuid}, "hint": "Application logs"}));
    }
    actions
}
