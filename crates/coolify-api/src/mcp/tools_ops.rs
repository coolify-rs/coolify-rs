//! Operational, metadata, and lifecycle MCP tools:
//! `get_logs`, `list_env_keys`, `list_shared_env_keys`, `list_storages`,
//! `list_resource_tags`, `list_scheduled_tasks`,
//! `list_scheduled_task_executions`, `control`, `deploy`, `cancel_deployment`.

use std::collections::{HashMap, HashSet};

use coolify_db::applications::{self, ApplicationRow};
use coolify_db::databases::{self, DatabaseRow};
use coolify_db::records::{Record, parse_row};
use coolify_db::servers::{self, ColumnValue};
use coolify_db::services::{self, ServiceRow, SubKind, SubRow};
use coolify_db::storages::{self, StorageKind};
use coolify_db::{projects, scheduled_tasks};
use coolify_domain::grants::{AccessLevel, Target};
use coolify_domain::new_public_id;
use coolify_jobs::applications::ops::LogsResult;
use coolify_jobs::applications::queue::{CancelPreviousDeployments, QueueOptions, Queued};
use coolify_jobs::server::ServerInfo;
use serde_json::{Map, Value, json};

use crate::mcp::McpCtx;
use crate::mcp::response::{
    DEFAULT_PER_PAGE, MAX_PER_PAGE, ToolOutcome, ctx_resource_uuid, ensure_ability,
    ensure_confirmed, mcp_error, mcp_success, only_visible_tools, pagination_args, pagination_meta,
    parse_bool, parse_int, redact_log_text, required_non_empty_str, respond, scrub_sensitive,
};
use crate::mcp::rest_bridge::call_rest_api;
use crate::mcp::tools_apps::load_deployment_with_app;
use crate::routes::services::status_of as service_status_of;
use crate::serialize::serialize_record;

enum PrimaryResource {
    Application(ApplicationRow),
    Database(DatabaseRow),
    Service(ServiceRow),
}

impl PrimaryResource {
    fn morph(&self) -> &'static str {
        match self {
            Self::Application(_) => applications::MORPH,
            Self::Database(d) => d.kind.morph(),
            Self::Service(_) => services::MORPH,
        }
    }

    fn id(&self) -> i64 {
        match self {
            Self::Application(a) => a.id,
            Self::Database(d) => d.id,
            Self::Service(s) => s.id,
        }
    }
}

async fn resolve_primary(ctx: &McpCtx, resource_type: &str, uuid: &str) -> Option<PrimaryResource> {
    match resource_type {
        "application" => applications::find_in_team(&ctx.state.db, ctx.auth.team_id, uuid)
            .await
            .ok()?
            .map(PrimaryResource::Application),
        "database" => databases::find_in_team(&ctx.state.db, ctx.auth.team_id, uuid)
            .await
            .ok()?
            .map(PrimaryResource::Database),
        "service" => services::find_in_team(&ctx.state.db, ctx.auth.team_id, uuid)
            .await
            .ok()?
            .map(PrimaryResource::Service),
        _ => None,
    }
}

enum LogResource {
    Application(ApplicationRow),
    Database(DatabaseRow),
    Service(ServiceRow),
    ServiceApp(ServiceRow, SubRow),
    ServiceDb(ServiceRow, SubRow),
}

async fn find_service_child(
    ctx: &McpCtx,
    kind: SubKind,
    uuid: &str,
    parent_uuid: Option<&str>,
) -> Option<(ServiceRow, SubRow)> {
    let services = if let Some(pu) = parent_uuid.filter(|s| !s.is_empty()) {
        services::find_in_team(&ctx.state.db, ctx.auth.team_id, pu)
            .await
            .ok()?
            .into_iter()
            .collect()
    } else {
        services::list_for_team(&ctx.state.db, ctx.auth.team_id)
            .await
            .ok()?
    };
    for svc in services {
        let subs = services::subs(&ctx.state.db, kind, svc.id)
            .await
            .unwrap_or_default();
        if let Some(sub) = subs.into_iter().find(|s| s.uuid == uuid) {
            return Some((svc, sub));
        }
    }
    None
}

async fn resolve_log_resource(
    ctx: &McpCtx,
    resource_type: &str,
    uuid: &str,
    parent_uuid: Option<&str>,
) -> Option<LogResource> {
    match resource_type {
        "application" => applications::find_in_team(&ctx.state.db, ctx.auth.team_id, uuid)
            .await
            .ok()?
            .map(LogResource::Application),
        "database" => databases::find_in_team(&ctx.state.db, ctx.auth.team_id, uuid)
            .await
            .ok()?
            .map(LogResource::Database),
        "service" => services::find_in_team(&ctx.state.db, ctx.auth.team_id, uuid)
            .await
            .ok()?
            .map(LogResource::Service),
        "service_application" => find_service_child(ctx, SubKind::Application, uuid, parent_uuid)
            .await
            .map(|(s, sub)| LogResource::ServiceApp(s, sub)),
        "service_database" => find_service_child(ctx, SubKind::Database, uuid, parent_uuid)
            .await
            .map(|(s, sub)| LogResource::ServiceDb(s, sub)),
        _ => None,
    }
}

fn title_resource_type(resource_type: &str) -> String {
    let spaced = resource_type.replace('_', " ");
    let mut chars = spaced.chars();
    match chars.next() {
        Some(c) => format!("{}{}", c.to_ascii_uppercase(), chars.as_str()),
        None => spaced,
    }
}

/// Decrypted env values of a resource for best-effort log redaction: `(known, locked)`.
async fn load_redaction_secrets(
    ctx: &McpCtx,
    morph: &str,
    resource_id: i64,
) -> (Vec<String>, Vec<String>) {
    let Some(enc) = ctx.state.encrypter.as_ref() else {
        return (Vec::new(), Vec::new());
    };
    let rows: Vec<(Option<String>, bool)> = sqlx::query_as(
        "SELECT value, COALESCE(is_shown_once, false) FROM environment_variables \
         WHERE resourceable_type = $1 AND resourceable_id = $2",
    )
    .bind(morph)
    .bind(resource_id)
    .fetch_all(ctx.state.db.pool())
    .await
    .unwrap_or_default();

    let mut known = Vec::new();
    let mut locked = Vec::new();
    for (val, shown_once) in rows {
        let Some(cipher) = val.filter(|s| !s.is_empty()) else {
            continue;
        };
        let plain = enc.decrypt_maybe_serialized(&cipher).unwrap_or(cipher);
        if plain.is_empty() {
            continue;
        }
        if shown_once {
            locked.push(plain);
        } else {
            known.push(plain);
        }
    }
    (known, locked)
}

pub(crate) fn get_logs_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "resource": {
                "type": "string",
                "description": "application | database | service | service_application | service_database",
            },
            "uuid": {"type": "string", "description": "Resource UUID."},
            "parent_uuid": {
                "type": "string",
                "description": "Optional parent service UUID for service_application / service_database.",
            },
            "lines": {"type": "integer", "description": "Number of log lines (default 100, max 500)."},
            "show_timestamps": {"type": "boolean", "description": "Include timestamps in log output."},
        },
        "required": ["resource", "uuid"],
    })
}

struct LogFailureCtx<'a> {
    resource_type: &'a str,
    uuid: &'a str,
    status: Option<&'a str>,
    server: Option<&'a Value>,
}

fn logs_failure_payload(
    ctx: &McpCtx,
    reason: &str,
    message: &str,
    target: &LogFailureCtx<'_>,
) -> Map<String, Value> {
    let resource_type = target.resource_type;
    let uuid = target.uuid;
    let mut next = vec![
        json!({"tool": "list_unhealthy_resources", "args": {}, "hint": "See all unhealthy resources"}),
        json!({
            "tool": "list_deployments",
            "args": if resource_type == "application" { json!({"application_uuid": uuid}) } else { json!({}) },
            "hint": "Check deploy history",
        }),
    ];
    match resource_type {
        "application" => {
            next.push(json!({"tool": "get_application", "args": {"uuid": uuid}, "hint": "Refresh application status"}));
            next.push(json!({"tool": "get_deployment", "args": {"uuid": "{deployment_uuid}", "include_log_summary": true}, "hint": "If a failed deploy exists, use its UUID"}));
            next.push(json!({"tool": "control", "args": {"resource": "application", "action": "start", "uuid": uuid}, "hint": "Start/deploy if token has deploy ability"}));
        }
        "database" => {
            next.push(json!({"tool": "get_database", "args": {"uuid": uuid}, "hint": "Refresh database status"}));
            next.push(json!({"tool": "control", "args": {"resource": "database", "action": "start", "uuid": uuid}, "hint": "Start if token has deploy ability"}));
        }
        "service" => {
            next.push(json!({"tool": "get_service", "args": {"uuid": uuid}, "hint": "Refresh service status"}));
            next.push(json!({"tool": "control", "args": {"resource": "service", "action": "start", "uuid": uuid}, "hint": "Start if token has deploy ability"}));
        }
        _ => {}
    }

    let visible_next = only_visible_tools(ctx, next);
    let mut payload = Map::new();
    payload.insert("ok".into(), Value::Bool(false));
    payload.insert("reason".into(), Value::String(reason.to_owned()));
    payload.insert("message".into(), Value::String(message.to_owned()));
    payload.insert("resource".into(), Value::String(resource_type.to_owned()));
    payload.insert("uuid".into(), Value::String(uuid.to_owned()));
    payload.insert(
        "status".into(),
        target
            .status
            .map_or(Value::Null, |s| Value::String(s.to_owned())),
    );
    payload.insert(
        "server".into(),
        target.server.cloned().unwrap_or(Value::Null),
    );
    payload.insert("next_tools".into(), Value::Array(visible_next));
    payload
}

pub(crate) async fn get_logs(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read:sensitive", "get_logs").await {
        return err;
    }

    let resource_type = match args.get("resource").and_then(Value::as_str) {
        Some(
            r @ ("application"
            | "database"
            | "service"
            | "service_application"
            | "service_database"),
        ) => r,
        _ => {
            return mcp_error(
                ctx,
                "get_logs",
                "resource must be one of: application, database, service, service_application, service_database.",
                Map::new(),
            )
            .await;
        }
    };
    let uuid = match required_non_empty_str(args, "uuid", "uuid argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "get_logs", msg, Map::new()).await,
    };
    let parent_uuid = args.get("parent_uuid").and_then(Value::as_str);

    let Some(res) = resolve_log_resource(ctx, resource_type, uuid, parent_uuid).await else {
        return mcp_error(
            ctx,
            "get_logs",
            &format!("{} [{uuid}] not found.", title_resource_type(resource_type)),
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    let lines = parse_int(args.get("lines")).unwrap_or(100).clamp(1, 500);
    let show_timestamps = parse_bool(args.get("show_timestamps"));

    let status: Option<String> = match &res {
        LogResource::Application(a) => a.str("status").map(ToOwned::to_owned),
        LogResource::Database(d) => d.str("status").map(ToOwned::to_owned),
        LogResource::Service(s) => service_status_of(&ctx.state, s).await.ok().flatten(),
        LogResource::ServiceApp(_, sub) | LogResource::ServiceDb(_, sub) => {
            sub.str("status").map(ToOwned::to_owned)
        }
    };

    let server_id: Option<i64> = match &res {
        LogResource::Application(a) => a.server_id(),
        LogResource::Database(d) => d.server_id(),
        LogResource::Service(s) | LogResource::ServiceApp(s, _) | LogResource::ServiceDb(s, _) => {
            s.server_id()
        }
    };
    let server_row = match server_id {
        Some(id) => servers::find_by_id(&ctx.state.db, id).await.ok().flatten(),
        None => None,
    };
    let server_meta = server_row.as_ref().map(|s| {
        let is_reachable = s
            .settings
            .as_ref()
            .and_then(|st| st.get("is_reachable"))
            .cloned()
            .unwrap_or(Value::Null);
        json!({
            "uuid": s.uuid,
            "name": s.record.get("name").cloned().unwrap_or(Value::Null),
            "is_reachable": is_reachable,
        })
    });

    let fail_ctx = LogFailureCtx {
        resource_type,
        uuid,
        status: status.as_deref(),
        server: server_meta.as_ref(),
    };

    // Preflight checks (DB-only before touching live host)
    if let Some(st) = status.as_deref()
        && !st.is_empty()
        && !st.to_ascii_lowercase().starts_with("running")
    {
        let payload = logs_failure_payload(
            ctx,
            "not_running",
            "Resource is not running; live container logs are unavailable.",
            &fail_ctx,
        );
        let mut actx = ctx_resource_uuid(uuid);
        actx.insert("outcome".into(), Value::String("unavailable".into()));
        let body = respond(ctx, Value::Object(payload), Vec::new(), None);
        return mcp_success(ctx, "get_logs", body, actx).await;
    }

    let Some(ref server) = server_row else {
        let payload = logs_failure_payload(
            ctx,
            "no_server",
            "Resource has no server destination; cannot fetch logs.",
            &fail_ctx,
        );
        let mut actx = ctx_resource_uuid(uuid);
        actx.insert("outcome".into(), Value::String("unavailable".into()));
        let body = respond(ctx, Value::Object(payload), Vec::new(), None);
        return mcp_success(ctx, "get_logs", body, actx).await;
    };

    let reachable = server
        .settings
        .as_ref()
        .and_then(|st| st.get("is_reachable"))
        .and_then(Value::as_bool);
    if reachable == Some(false) {
        let payload = logs_failure_payload(
            ctx,
            "server_unreachable",
            "Destination server is not reachable from Coolify; cannot fetch live logs.",
            &fail_ctx,
        );
        let mut actx = ctx_resource_uuid(uuid);
        actx.insert("outcome".into(), Value::String("unavailable".into()));
        let body = respond(ctx, Value::Object(payload), Vec::new(), None);
        return mcp_success(ctx, "get_logs", body, actx).await;
    }

    let (owner_morph, owner_id) = match &res {
        LogResource::Application(a) => (applications::MORPH, a.id),
        LogResource::Database(d) => (d.kind.morph(), d.id),
        LogResource::Service(s) | LogResource::ServiceApp(s, _) | LogResource::ServiceDb(s, _) => {
            (services::MORPH, s.id)
        }
    };
    let (known_secrets, locked_secrets) = load_redaction_secrets(ctx, owner_morph, owner_id).await;
    let known_refs: Vec<&str> = known_secrets.iter().map(String::as_str).collect();
    let locked_refs: Vec<&str> = locked_secrets.iter().map(String::as_str).collect();

    // Multi-container check for service before live fetch
    let service_single_container: Option<String> = if let LogResource::Service(ref svc) = res {
        let apps = services::subs(&ctx.state.db, SubKind::Application, svc.id)
            .await
            .unwrap_or_default();
        let dbs = services::subs(&ctx.state.db, SubKind::Database, svc.id)
            .await
            .unwrap_or_default();
        let total = apps.len() + dbs.len();
        if total == 0 {
            let payload = logs_failure_payload(
                ctx,
                "log_fetch_failed",
                "Service has no containers.",
                &fail_ctx,
            );
            let mut actx = ctx_resource_uuid(uuid);
            actx.insert("outcome".into(), Value::String("error".into()));
            let body = respond(ctx, Value::Object(payload), Vec::new(), None);
            return mcp_success(ctx, "get_logs", body, actx).await;
        }
        if total > 1 {
            let mut choices = Vec::with_capacity(total);
            for a in apps {
                choices.push(json!({
                    "resource": "service_application",
                    "uuid": a.uuid,
                    "name": a.name,
                }));
            }
            for d in dbs {
                choices.push(json!({
                    "resource": "service_database",
                    "uuid": d.uuid,
                    "name": d.name,
                }));
            }
            let mut payload = logs_failure_payload(
                ctx,
                "multiple_containers",
                "Service has multiple containers. Call get_logs with resource=service_application or service_database and the child uuid.",
                &fail_ctx,
            );
            payload.insert("choices".into(), Value::Array(choices));
            let mut actx = ctx_resource_uuid(uuid);
            actx.insert(
                "outcome".into(),
                Value::String("multiple_containers".into()),
            );
            let body = respond(ctx, Value::Object(payload), Vec::new(), None);
            return mcp_success(ctx, "get_logs", body, actx).await;
        }
        let child_name = apps
            .first()
            .or_else(|| dbs.first())
            .map(|c| c.name.as_str())
            .unwrap_or_default();
        Some(format!("{child_name}-{}", svc.uuid))
    } else {
        None
    };

    let Some(jobs) = ctx.state.jobs.as_ref() else {
        let payload = logs_failure_payload(
            ctx,
            "log_fetch_failed",
            "Remote execution is not configured in this process.",
            &fail_ctx,
        );
        let mut actx = ctx_resource_uuid(uuid);
        actx.insert("outcome".into(), Value::String("error".into()));
        let body = respond(ctx, Value::Object(payload), Vec::new(), None);
        return mcp_success(ctx, "get_logs", body, actx).await;
    };

    let raw_logs: Result<String, String> = match &res {
        LogResource::Application(app) => {
            let lines_s = lines.to_string();
            match jobs
                .application_logs(app, None, None, Some(&lines_s), show_timestamps)
                .await
            {
                Ok(LogsResult::Logs(text)) => Ok(text),
                Ok(LogsResult::NotRunning) => {
                    Err("Application container is not running.".to_owned())
                }
                Ok(LogsResult::NoService) => {
                    Err("Application has no running containers.".to_owned())
                }
                Err(e) => Err(e),
            }
        }
        LogResource::Database(db) => {
            let info = ServerInfo::from_row(server);
            jobs.container_logs(&info, &db.uuid, lines, show_timestamps)
                .await
        }
        LogResource::Service(_) => {
            let info = ServerInfo::from_row(server);
            let cname = service_single_container.as_deref().unwrap_or_default();
            jobs.container_logs(&info, cname, lines, show_timestamps)
                .await
        }
        LogResource::ServiceApp(svc, sub) | LogResource::ServiceDb(svc, sub) => {
            let info = ServerInfo::from_row(server);
            let cname = format!("{}-{}", sub.name, svc.uuid);
            jobs.container_logs(&info, &cname, lines, show_timestamps)
                .await
        }
    };

    match raw_logs {
        Ok(logs) => {
            let redacted = redact_log_text(&logs, &known_refs, &locked_refs);
            mcp_success(
                ctx,
                "get_logs",
                respond(
                    ctx,
                    json!({
                        "ok": true,
                        "resource": resource_type,
                        "uuid": uuid,
                        "lines": lines,
                        "logs": redacted,
                        "redacted": true,
                    }),
                    Vec::new(),
                    None,
                ),
                ctx_resource_uuid(uuid),
            )
            .await
        }
        Err(err_msg) => {
            let redacted_msg = redact_log_text(&err_msg, &known_refs, &locked_refs);
            let payload = logs_failure_payload(ctx, "log_fetch_failed", &redacted_msg, &fail_ctx);
            let mut actx = ctx_resource_uuid(uuid);
            actx.insert("outcome".into(), Value::String("error".into()));
            let body = respond(ctx, Value::Object(payload), Vec::new(), None);
            mcp_success(ctx, "get_logs", body, actx).await
        }
    }
}

pub(crate) fn resource_uuid_schema(resource_desc: &str) -> Value {
    json!({
        "type": "object",
        "properties": {
            "resource": {"type": "string", "description": resource_desc},
            "uuid": {"type": "string", "description": "Resource UUID."},
        },
        "required": ["resource", "uuid"],
    })
}

pub(crate) async fn list_env_keys(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_env_keys").await {
        return err;
    }

    let resource_type = match args.get("resource").and_then(Value::as_str) {
        Some(r @ ("application" | "database" | "service")) => r,
        _ => {
            return mcp_error(
                ctx,
                "list_env_keys",
                "resource must be one of: application, database, service.",
                Map::new(),
            )
            .await;
        }
    };
    let uuid = match required_non_empty_str(args, "uuid", "uuid argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "list_env_keys", msg, Map::new()).await,
    };

    let Some(res) = resolve_primary(ctx, resource_type, uuid).await else {
        return mcp_error(
            ctx,
            "list_env_keys",
            &format!("{} [{uuid}] not found.", title_resource_type(resource_type)),
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    #[derive(sqlx::FromRow)]
    struct EnvMetaRow {
        uuid: Option<String>,
        key: String,
        is_preview: bool,
        is_literal: bool,
        is_multiline: bool,
        is_runtime: bool,
        is_buildtime: bool,
        is_shown_once: bool,
        comment: Option<String>,
    }
    let rows: Vec<EnvMetaRow> = sqlx::query_as(
        "SELECT uuid, key, COALESCE(is_preview, false) AS is_preview, \
                COALESCE(is_literal, false) AS is_literal, \
                COALESCE(is_multiline, false) AS is_multiline, \
                COALESCE(is_runtime, true) AS is_runtime, \
                COALESCE(is_buildtime, true) AS is_buildtime, \
                COALESCE(is_shown_once, false) AS is_shown_once, comment \
         FROM environment_variables \
         WHERE resourceable_type = $1 AND resourceable_id = $2 \
         ORDER BY is_preview ASC, id ASC",
    )
    .bind(res.morph())
    .bind(res.id())
    .fetch_all(ctx.state.db.pool())
    .await
    .unwrap_or_default();

    let mut seen: HashSet<String> = HashSet::new();
    let mut keys: Vec<Value> = Vec::new();
    for row in rows {
        let dedup = row
            .uuid
            .clone()
            .unwrap_or_else(|| format!("{}|{}", row.key, i32::from(row.is_preview)));
        if !seen.insert(dedup) {
            continue;
        }
        keys.push(json!({
            "uuid": row.uuid,
            "key": row.key,
            "is_preview": row.is_preview,
            "is_literal": row.is_literal,
            "is_multiline": row.is_multiline,
            "is_runtime": row.is_runtime,
            "is_buildtime": row.is_buildtime,
            "is_shown_once": row.is_shown_once,
            "comment": row.comment,
        }));
    }

    mcp_success(
        ctx,
        "list_env_keys",
        respond(
            ctx,
            json!({
                "resource": resource_type,
                "uuid": uuid,
                "keys": keys,
            }),
            Vec::new(),
            None,
        ),
        ctx_resource_uuid(uuid),
    )
    .await
}

pub(crate) fn list_shared_env_keys_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "scope": {"type": "string", "description": "project | environment"},
            "uuid": {
                "type": "string",
                "description": "Project UUID, or environment UUID (or name with project_uuid).",
            },
            "project_uuid": {
                "type": "string",
                "description": "Optional project UUID when resolving environment by name.",
            },
        },
        "required": ["scope", "uuid"],
    })
}

pub(crate) async fn list_shared_env_keys(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_shared_env_keys").await {
        return err;
    }

    let scope = match args.get("scope").and_then(Value::as_str) {
        Some(s @ ("project" | "environment")) => s,
        _ => {
            return mcp_error(
                ctx,
                "list_shared_env_keys",
                "scope must be project or environment.",
                Map::new(),
            )
            .await;
        }
    };
    let uuid = match required_non_empty_str(args, "uuid", "uuid argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "list_shared_env_keys", msg, Map::new()).await,
    };

    #[derive(sqlx::FromRow)]
    struct SharedRow {
        key: String,
        is_literal: bool,
        is_multiline: bool,
        is_shown_once: bool,
        comment: Option<String>,
        kind: String,
    }
    let (resolved_uuid, rows): (String, Vec<SharedRow>) = if scope == "project" {
        let Ok(Some(project)) = projects::find(&ctx.state.db, ctx.auth.team_id, uuid).await else {
            return mcp_error(
                ctx,
                "list_shared_env_keys",
                &format!("Project [{uuid}] not found."),
                ctx_resource_uuid(uuid),
            )
            .await;
        };
        if !ctx
            .auth
            .can(AccessLevel::Read, &Target::project(project.id))
        {
            return mcp_error(
                ctx,
                "list_shared_env_keys",
                &format!("Project [{uuid}] not found."),
                ctx_resource_uuid(uuid),
            )
            .await;
        }
        let rows = sqlx::query_as(
            "SELECT key, COALESCE(is_literal, false) AS is_literal, \
                    COALESCE(is_multiline, false) AS is_multiline, \
                    COALESCE(is_shown_once, false) AS is_shown_once, comment, type AS kind \
             FROM shared_environment_variables \
             WHERE team_id = $1 AND project_id = $2 AND type = 'project' \
             ORDER BY key",
        )
        .bind(ctx.auth.team_id)
        .bind(project.id)
        .fetch_all(ctx.state.db.pool())
        .await
        .unwrap_or_default();
        (project.uuid, rows)
    } else {
        let env_lookup = projects::team_environment_by_uuid(&ctx.state.db, ctx.auth.team_id, uuid)
            .await
            .ok()
            .flatten();
        let env_found = match env_lookup {
            Some((id, _, env_uuid)) => Some((id, env_uuid)),
            None => {
                if let Some(pu) = args
                    .get("project_uuid")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    && let Ok(Some(project)) =
                        projects::find(&ctx.state.db, ctx.auth.team_id, pu).await
                    && let Ok(Some(env)) =
                        projects::find_environment(&ctx.state.db, project.id, uuid).await
                {
                    Some((env.id, env.uuid))
                } else {
                    None
                }
            }
        };
        let Some((env_id, env_uuid)) = env_found else {
            return mcp_error(
                ctx,
                "list_shared_env_keys",
                &format!("Environment [{uuid}] not found."),
                ctx_resource_uuid(uuid),
            )
            .await;
        };
        if !ctx
            .auth
            .can(AccessLevel::Read, &Target::environment(env_id))
        {
            return mcp_error(
                ctx,
                "list_shared_env_keys",
                &format!("Environment [{uuid}] not found."),
                ctx_resource_uuid(uuid),
            )
            .await;
        }
        let rows = sqlx::query_as(
            "SELECT key, COALESCE(is_literal, false) AS is_literal, \
                    COALESCE(is_multiline, false) AS is_multiline, \
                    COALESCE(is_shown_once, false) AS is_shown_once, comment, type AS kind \
             FROM shared_environment_variables \
             WHERE team_id = $1 AND environment_id = $2 AND type = 'environment' \
             ORDER BY key",
        )
        .bind(ctx.auth.team_id)
        .bind(env_id)
        .fetch_all(ctx.state.db.pool())
        .await
        .unwrap_or_default();
        (env_uuid, rows)
    };

    let keys: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            json!({
                "key": row.key,
                "is_literal": row.is_literal,
                "is_multiline": row.is_multiline,
                "is_shown_once": row.is_shown_once,
                "comment": row.comment,
                "type": row.kind,
            })
        })
        .collect();

    mcp_success(
        ctx,
        "list_shared_env_keys",
        respond(
            ctx,
            json!({
                "scope": scope,
                "uuid": resolved_uuid,
                "keys": keys,
            }),
            Vec::new(),
            None,
        ),
        ctx_resource_uuid(&resolved_uuid),
    )
    .await
}

pub(crate) async fn list_storages(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_storages").await {
        return err;
    }

    let resource_type = match args.get("resource").and_then(Value::as_str) {
        Some(r @ ("application" | "database" | "service")) => r,
        _ => {
            return mcp_error(
                ctx,
                "list_storages",
                "resource must be one of: application, database, service.",
                Map::new(),
            )
            .await;
        }
    };
    let uuid = match required_non_empty_str(args, "uuid", "uuid argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "list_storages", msg, Map::new()).await,
    };

    let Some(res) = resolve_primary(ctx, resource_type, uuid).await else {
        return mcp_error(
            ctx,
            "list_storages",
            &format!("{} [{uuid}] not found.", title_resource_type(resource_type)),
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    let mut persistent: Vec<Value> = storages::list(
        &ctx.state.db,
        StorageKind::Persistent,
        res.morph(),
        res.id(),
    )
    .await
    .unwrap_or_default()
    .into_iter()
    .map(|r| {
        let get = |k: &str| r.get(k).cloned().unwrap_or(Value::Null);
        scrub_sensitive(
            json!({
                "uuid": get("uuid"),
                "name": get("name"),
                "mount_path": get("mount_path"),
                "host_path": get("host_path"),
                "is_directory": get("is_directory"),
            }),
            &[],
        )
    })
    .collect();

    let files: Vec<Value> = storages::list(&ctx.state.db, StorageKind::File, res.morph(), res.id())
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|r| {
            let get = |k: &str| r.get(k).cloned().unwrap_or(Value::Null);
            scrub_sensitive(
                json!({
                    "uuid": get("uuid"),
                    "name": get("name"),
                    "mount_path": get("mount_path"),
                    "is_directory": get("is_directory"),
                }),
                &[],
            )
        })
        .collect();

    if let PrimaryResource::Service(ref svc) = res {
        for (kind, prefix) in [
            (SubKind::Application, "service_application"),
            (SubKind::Database, "service_database"),
        ] {
            let subs = services::subs(&ctx.state.db, kind, svc.id)
                .await
                .unwrap_or_default();
            for sub in subs {
                let child_vols =
                    storages::list(&ctx.state.db, StorageKind::Persistent, kind.morph(), sub.id)
                        .await
                        .unwrap_or_default();
                for r in child_vols {
                    let get = |k: &str| r.get(k).cloned().unwrap_or(Value::Null);
                    persistent.push(scrub_sensitive(
                        json!({
                            "uuid": get("uuid"),
                            "name": get("name"),
                            "mount_path": get("mount_path"),
                            "host_path": get("host_path"),
                            "owner": format!("{prefix}:{}", sub.uuid),
                        }),
                        &[],
                    ));
                }
            }
        }
    }

    mcp_success(
        ctx,
        "list_storages",
        respond(
            ctx,
            json!({
                "resource": resource_type,
                "uuid": uuid,
                "persistent_storages": persistent,
                "file_storages": files,
            }),
            Vec::new(),
            None,
        ),
        ctx_resource_uuid(uuid),
    )
    .await
}

pub(crate) async fn list_resource_tags(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_resource_tags").await {
        return err;
    }

    let resource_type = match args.get("resource").and_then(Value::as_str) {
        Some(r @ ("application" | "database" | "service")) => r,
        _ => {
            return mcp_error(
                ctx,
                "list_resource_tags",
                "resource must be one of: application, database, service.",
                Map::new(),
            )
            .await;
        }
    };
    let uuid = match required_non_empty_str(args, "uuid", "uuid argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "list_resource_tags", msg, Map::new()).await,
    };

    let Some(res) = resolve_primary(ctx, resource_type, uuid).await else {
        return mcp_error(
            ctx,
            "list_resource_tags",
            &format!("{} [{uuid}] not found.", title_resource_type(resource_type)),
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT t.uuid, t.name FROM tags t \
         JOIN taggables tg ON tg.tag_id = t.id \
         WHERE tg.taggable_type = $1 AND tg.taggable_id = $2 \
           AND (t.team_id = $3 OR t.team_id IS NULL) \
         ORDER BY t.id",
    )
    .bind(res.morph())
    .bind(res.id())
    .bind(ctx.auth.team_id)
    .fetch_all(ctx.state.db.pool())
    .await
    .unwrap_or_default();

    let tags: Vec<Value> = rows
        .into_iter()
        .map(|(u, n)| json!({"uuid": u, "name": n}))
        .collect();

    mcp_success(
        ctx,
        "list_resource_tags",
        respond(
            ctx,
            json!({
                "resource": resource_type,
                "uuid": uuid,
                "tags": tags,
            }),
            Vec::new(),
            None,
        ),
        ctx_resource_uuid(uuid),
    )
    .await
}

pub(crate) async fn list_scheduled_tasks(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_scheduled_tasks").await {
        return err;
    }

    let resource_type = match args.get("resource").and_then(Value::as_str) {
        Some(r @ ("application" | "service")) => r,
        _ => {
            return mcp_error(
                ctx,
                "list_scheduled_tasks",
                "resource must be one of: application, service.",
                Map::new(),
            )
            .await;
        }
    };
    let uuid = match required_non_empty_str(args, "uuid", "uuid argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "list_scheduled_tasks", msg, Map::new()).await,
    };

    let owner = match resolve_primary(ctx, resource_type, uuid).await {
        Some(PrimaryResource::Application(a)) => scheduled_tasks::Owner::Application(a.id),
        Some(PrimaryResource::Service(s)) => scheduled_tasks::Owner::Service(s.id),
        _ => {
            return mcp_error(
                ctx,
                "list_scheduled_tasks",
                &format!("{} [{uuid}] not found.", title_resource_type(resource_type)),
                ctx_resource_uuid(uuid),
            )
            .await;
        }
    };

    let include_command = ctx.auth.has_read_sensitive_ability();
    let rows = scheduled_tasks::list(&ctx.state.db, owner)
        .await
        .unwrap_or_default();

    let tasks: Vec<Value> = rows
        .into_iter()
        .filter(|t| {
            t.get("team_id")
                .and_then(Value::as_i64)
                .is_none_or(|tid| tid == ctx.auth.team_id)
        })
        .map(|t| {
            let get = |k: &str| t.get(k).cloned().unwrap_or(Value::Null);
            let mut row = Map::new();
            row.insert("uuid".into(), get("uuid"));
            row.insert("name".into(), get("name"));
            row.insert("enabled".into(), get("enabled"));
            row.insert("frequency".into(), get("frequency"));
            row.insert("container".into(), get("container"));
            row.insert("timeout".into(), get("timeout"));
            row.insert("use_shell".into(), get("use_shell"));
            row.insert("command_included".into(), Value::Bool(include_command));
            if include_command {
                row.insert("command".into(), get("command"));
            }
            scrub_sensitive(Value::Object(row), &[])
        })
        .collect();

    mcp_success(
        ctx,
        "list_scheduled_tasks",
        respond(
            ctx,
            json!({
                "resource": resource_type,
                "uuid": uuid,
                "tasks": tasks,
                "command_included": include_command,
            }),
            Vec::new(),
            None,
        ),
        ctx_resource_uuid(uuid),
    )
    .await
}

pub(crate) fn list_scheduled_task_executions_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "resource": {"type": "string", "description": "application | service"},
            "uuid": {"type": "string", "description": "Parent resource UUID."},
            "task_uuid": {"type": "string", "description": "Scheduled task UUID."},
            "page": {"type": "integer", "description": "Page number (default 1)."},
            "per_page": {"type": "integer", "description": "Items per page (default 50, max 100)."},
        },
        "required": ["resource", "uuid", "task_uuid"],
    })
}

pub(crate) async fn list_scheduled_task_executions(
    ctx: &McpCtx,
    args: &Map<String, Value>,
) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_scheduled_task_executions").await {
        return err;
    }

    let resource_type = match args.get("resource").and_then(Value::as_str) {
        Some(r @ ("application" | "service")) => r,
        _ => {
            return mcp_error(
                ctx,
                "list_scheduled_task_executions",
                "resource must be one of: application, service.",
                Map::new(),
            )
            .await;
        }
    };
    let uuid = match required_non_empty_str(args, "uuid", "uuid argument is required.") {
        Ok(u) => u,
        Err(msg) => {
            return mcp_error(ctx, "list_scheduled_task_executions", msg, Map::new()).await;
        }
    };
    let task_uuid =
        match required_non_empty_str(args, "task_uuid", "task_uuid argument is required.") {
            Ok(u) => u,
            Err(msg) => {
                return mcp_error(ctx, "list_scheduled_task_executions", msg, Map::new()).await;
            }
        };

    let owner = match resolve_primary(ctx, resource_type, uuid).await {
        Some(PrimaryResource::Application(a)) => scheduled_tasks::Owner::Application(a.id),
        Some(PrimaryResource::Service(s)) => scheduled_tasks::Owner::Service(s.id),
        _ => {
            return mcp_error(
                ctx,
                "list_scheduled_task_executions",
                &format!("{} [{uuid}] not found.", title_resource_type(resource_type)),
                ctx_resource_uuid(uuid),
            )
            .await;
        }
    };

    let Ok(Some(task)) = scheduled_tasks::find(&ctx.state.db, owner, task_uuid).await else {
        return mcp_error(
            ctx,
            "list_scheduled_task_executions",
            &format!("Scheduled task [{task_uuid}] not found."),
            ctx_resource_uuid(task_uuid),
        )
        .await;
    };
    if task
        .get("team_id")
        .and_then(Value::as_i64)
        .is_some_and(|tid| tid != ctx.auth.team_id)
    {
        return mcp_error(
            ctx,
            "list_scheduled_task_executions",
            &format!("Scheduled task [{task_uuid}] not found."),
            ctx_resource_uuid(task_uuid),
        )
        .await;
    }

    let task_id = task.get("id").and_then(Value::as_i64).unwrap_or(-1);
    let include_message = ctx.auth.has_read_sensitive_ability();
    let p_args = pagination_args(args, DEFAULT_PER_PAGE, MAX_PER_PAGE);

    let total: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM scheduled_task_executions WHERE scheduled_task_id = $1",
    )
    .bind(task_id)
    .fetch_one(ctx.state.db.pool())
    .await
    .unwrap_or(0);

    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT row_to_json(e)::text FROM scheduled_task_executions e \
         WHERE e.scheduled_task_id = $1 \
         ORDER BY e.created_at DESC, e.id DESC LIMIT $2 OFFSET $3",
    )
    .bind(task_id)
    .bind(p_args.per_page as i64)
    .bind(p_args.offset as i64)
    .fetch_all(ctx.state.db.pool())
    .await
    .unwrap_or_default();

    let executions: Vec<Value> = rows
        .iter()
        .filter_map(|r| parse_row(r).ok())
        .map(|rec: Record| {
            let obj = serialize_record(rec);
            let get = |k: &str| obj.get(k).cloned().unwrap_or(Value::Null);
            let mut row = Map::new();
            row.insert("uuid".into(), get("uuid"));
            row.insert("status".into(), get("status"));
            row.insert("message_included".into(), Value::Bool(include_message));
            row.insert("created_at".into(), get("created_at"));
            row.insert("updated_at".into(), get("updated_at"));
            if include_message {
                let msg = match get("message") {
                    Value::String(s) => Value::String(redact_log_text(&s, &[], &[])),
                    other => other,
                };
                row.insert("message".into(), msg);
            }
            scrub_sensitive(Value::Object(row), &[])
        })
        .collect();

    let mut extra = Map::new();
    extra.insert("resource".into(), Value::String(resource_type.to_owned()));
    extra.insert("uuid".into(), Value::String(uuid.to_owned()));
    extra.insert("task_uuid".into(), Value::String(task_uuid.to_owned()));
    let meta = pagination_meta(
        "list_scheduled_task_executions",
        &p_args,
        usize::try_from(total).unwrap_or(0),
        extra,
    );

    mcp_success(
        ctx,
        "list_scheduled_task_executions",
        respond(
            ctx,
            json!({
                "resource": resource_type,
                "uuid": uuid,
                "task_uuid": task_uuid,
                "message_included": include_message,
                "executions": executions,
            }),
            Vec::new(),
            Some(meta),
        ),
        ctx_resource_uuid(task_uuid),
    )
    .await
}

pub(crate) fn control_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "resource": {
                "type": "string",
                "description": "application | database | service | service_application | service_database",
            },
            "action": {"type": "string", "description": "start | stop | restart"},
            "uuid": {
                "type": "string",
                "description": "Resource UUID. For service_application / service_database: the UUID of the service application or service database.",
            },
            "service_uuid": {
                "type": "string",
                "description": "Parent service UUID. Required when resource is service_application or service_database.",
            },
            "confirm": {"type": "boolean", "description": "Required true when action=stop."},
        },
        "required": ["resource", "action", "uuid"],
    })
}

pub(crate) async fn control(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "deploy", "control").await {
        return err;
    }

    let resource_type = match args.get("resource").and_then(Value::as_str) {
        Some(
            r @ ("application"
            | "database"
            | "service"
            | "service_application"
            | "service_database"),
        ) => r,
        _ => {
            return mcp_error(
                ctx,
                "control",
                "resource must be application, database, service, service_application, or service_database.",
                Map::new(),
            )
            .await;
        }
    };
    let action = match args.get("action").and_then(Value::as_str) {
        Some(a @ ("start" | "stop" | "restart")) => a,
        _ => {
            return mcp_error(
                ctx,
                "control",
                "action must be start, stop, or restart.",
                Map::new(),
            )
            .await;
        }
    };
    let uuid = match required_non_empty_str(args, "uuid", "uuid argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "control", msg, Map::new()).await,
    };
    if action == "stop"
        && let Some(err) = ensure_confirmed(ctx, "control", args, "stop").await
    {
        return err;
    }

    if matches!(resource_type, "service_application" | "service_database") {
        let Some(service_uuid) = args
            .get("service_uuid")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return mcp_error(
                ctx,
                "control",
                &format!("service_uuid argument is required for {resource_type}."),
                Map::new(),
            )
            .await;
        };
        let path = if resource_type == "service_application" {
            format!("services/{{service_uuid}}/applications/{{uuid}}/{action}")
        } else {
            format!("services/{{service_uuid}}/databases/{{uuid}}/{action}")
        };
        let mut params = HashMap::new();
        params.insert(
            "service_uuid".to_owned(),
            Value::String(service_uuid.to_owned()),
        );
        params.insert("uuid".to_owned(), Value::String(uuid.to_owned()));
        let result = match call_rest_api(ctx, "POST", &path, &params, &Map::new()).await {
            Ok(r) => r,
            Err(msg) => return mcp_error(ctx, "control", &msg, ctx_resource_uuid(uuid)).await,
        };
        let mut actx = ctx_resource_uuid(uuid);
        actx.insert(
            "service_uuid".into(),
            Value::String(service_uuid.to_owned()),
        );
        actx.insert("action".into(), Value::String(action.to_owned()));
        actx.insert("status".into(), json!(result.status));
        if result.status >= 400 {
            let msg = result
                .body
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Request failed.");
            return mcp_error(ctx, "control", msg, actx).await;
        }
        crate::audit::log(
            &ctx.state,
            &ctx.auth,
            &ctx.meta,
            "mcp.control",
            json!({
                "team_id": ctx.auth.team_id,
                "resource": resource_type,
                "action": action,
                "resource_uuid": uuid,
                "service_uuid": service_uuid,
            }),
            "info",
        )
        .await;
        let msg = result.body.get("message").cloned().unwrap_or(Value::Null);
        return mcp_success(
            ctx,
            "control",
            respond(
                ctx,
                json!({
                    "ok": true,
                    "resource": resource_type,
                    "uuid": uuid,
                    "service_uuid": service_uuid,
                    "action": action,
                    "message": msg,
                }),
                Vec::new(),
                None,
            ),
            actx,
        )
        .await;
    }

    let Some(res) = resolve_primary(ctx, resource_type, uuid).await else {
        return mcp_error(
            ctx,
            "control",
            &format!("{} [{uuid}] not found.", title_resource_type(resource_type)),
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    let Some(jobs) = ctx.state.jobs.as_ref() else {
        return mcp_error(
            ctx,
            "control",
            "Remote execution is not configured in this process.",
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    let extra_fields: Map<String, Value> = match res {
        PrimaryResource::Application(app) => {
            if !ctx.auth.can_app(AccessLevel::Deploy, &app) {
                return mcp_error(
                    ctx,
                    "control",
                    "This action is unauthorized.",
                    ctx_resource_uuid(uuid),
                )
                .await;
            }
            if action == "stop" {
                jobs.spawn_application_stop(app);
                let mut m = Map::new();
                m.insert(
                    "message".into(),
                    Value::String("Application stopping request queued.".into()),
                );
                m
            } else {
                let deployment_uuid = new_public_id();
                match jobs
                    .queue_application_deployment(
                        &app,
                        &deployment_uuid,
                        QueueOptions {
                            force_rebuild: false,
                            restart_only: action == "restart",
                            is_mcp: true,
                            ..Default::default()
                        },
                    )
                    .await
                {
                    Ok(Queued::Queued { .. }) => {
                        let mut m = Map::new();
                        m.insert(
                            "message".into(),
                            Value::String(
                                if action == "restart" {
                                    "Restart request queued."
                                } else {
                                    "Deployment request queued."
                                }
                                .to_owned(),
                            ),
                        );
                        m.insert(
                            "deployment_uuid".into(),
                            Value::String(deployment_uuid.clone()),
                        );
                        m.insert(
                            "next_tools".into(),
                            json!([{
                                "tool": "get_deployment",
                                "args": {"uuid": deployment_uuid},
                                "hint": "Poll deployment status",
                            }]),
                        );
                        m
                    }
                    Ok(Queued::Skipped {
                        deployment_uuid: existing,
                    }) => {
                        let mut m = Map::new();
                        m.insert(
                            "message".into(),
                            Value::String("Deployment already queued for this commit.".into()),
                        );
                        m.insert("deployment_uuid".into(), Value::String(existing));
                        m
                    }
                    Ok(Queued::QueueFull) => {
                        let mut m = Map::new();
                        m.insert(
                            "message".into(),
                            Value::String(
                                "Deployment queue is full. Please wait for existing deployments to complete."
                                    .into(),
                            ),
                        );
                        m.insert("deployment_uuid".into(), Value::Null);
                        m
                    }
                    Err(e) => {
                        let (k, l) = load_redaction_secrets(ctx, applications::MORPH, app.id).await;
                        let kr: Vec<&str> = k.iter().map(String::as_str).collect();
                        let lr: Vec<&str> = l.iter().map(String::as_str).collect();
                        return mcp_error(
                            ctx,
                            "control",
                            &redact_log_text(&e, &kr, &lr),
                            ctx_resource_uuid(uuid),
                        )
                        .await;
                    }
                }
            }
        }
        PrimaryResource::Database(db) => {
            if !ctx.auth.can_db(AccessLevel::Write, &db) {
                return mcp_error(
                    ctx,
                    "control",
                    "This action is unauthorized.",
                    ctx_resource_uuid(uuid),
                )
                .await;
            }
            let mut m = Map::new();
            if action == "stop" {
                jobs.spawn_database_stop(db, true);
                m.insert(
                    "message".into(),
                    Value::String("Database stopping request queued.".into()),
                );
            } else if action == "start" && db.str("status").unwrap_or_default().contains("running")
            {
                m.insert(
                    "message".into(),
                    Value::String("Database is already running.".into()),
                );
            } else {
                if let Some(err_msg) = jobs.start_prerequisite_error(&db).await {
                    return mcp_error(ctx, "control", &err_msg, ctx_resource_uuid(uuid)).await;
                }
                let res = if action == "restart" {
                    jobs.spawn_database_restart(db, Some(ctx.auth.user_id))
                } else {
                    jobs.spawn_database_start(db, Some(ctx.auth.user_id))
                };
                if let Err(err_msg) = res {
                    return mcp_error(ctx, "control", err_msg, ctx_resource_uuid(uuid)).await;
                }
                m.insert(
                    "message".into(),
                    Value::String(
                        if action == "restart" {
                            "Database restart request queued."
                        } else {
                            "Database starting request queued."
                        }
                        .to_owned(),
                    ),
                );
            }
            m
        }
        PrimaryResource::Service(svc) => {
            if !ctx
                .auth
                .can_resource(AccessLevel::Deploy, svc.int("environment_id"), &svc.uuid)
            {
                return mcp_error(
                    ctx,
                    "control",
                    "This action is unauthorized.",
                    ctx_resource_uuid(uuid),
                )
                .await;
            }
            let mut m = Map::new();
            if action == "stop" {
                jobs.spawn_service_stop(svc);
                m.insert(
                    "message".into(),
                    Value::String("Service stopping request queued.".into()),
                );
            } else {
                let status = service_status_of(&ctx.state, &svc)
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                if action == "start" && status.contains("running") {
                    m.insert(
                        "message".into(),
                        Value::String("Service is already running.".into()),
                    );
                } else if action == "restart" {
                    jobs.spawn_service_start(svc.id, false, true);
                    m.insert(
                        "message".into(),
                        Value::String("Service restart request queued.".into()),
                    );
                } else {
                    jobs.spawn_service_start(svc.id, false, false);
                    m.insert(
                        "message".into(),
                        Value::String("Service starting request queued.".into()),
                    );
                }
            }
            m
        }
    };

    crate::audit::log(
        &ctx.state,
        &ctx.auth,
        &ctx.meta,
        "mcp.control",
        json!({
            "team_id": ctx.auth.team_id,
            "resource": resource_type,
            "action": action,
            "resource_uuid": uuid,
        }),
        "info",
    )
    .await;

    let mut data = Map::new();
    data.insert("ok".into(), Value::Bool(true));
    data.insert("resource".into(), Value::String(resource_type.to_owned()));
    data.insert("uuid".into(), Value::String(uuid.to_owned()));
    data.insert("action".into(), Value::String(action.to_owned()));
    for (k, v) in extra_fields {
        data.insert(k, v);
    }

    let mut actx = ctx_resource_uuid(uuid);
    actx.insert("action".into(), Value::String(action.to_owned()));
    mcp_success(
        ctx,
        "control",
        respond(ctx, Value::Object(data), Vec::new(), None),
        actx,
    )
    .await
}

pub(crate) fn deploy_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "uuid": {"type": "string", "description": "Application UUID. Give either uuid or tag."},
            "tag": {
                "type": "string",
                "description": "Tag name: deploys every application and service of the authenticated team with this tag. Needs confirm=true.",
            },
            "force": {"type": "boolean", "description": "Force rebuild (default false)."},
            "pull_request_id": {"type": "integer", "description": "Optional PR id for preview deploy (uuid only)."},
            "confirm": {"type": "boolean", "description": "Required true when deploying by tag."},
            "cancel_previous": {
                "type": "string",
                "enum": ["none", "queued", "building"],
                "description": "Cancel older webhook, API, and MCP deployments of the same application, pull request, and server: queued ones, or also ones still building. A deployment that started to replace containers always finishes. Manual, restart, and rollback deployments are never cancelled. Default none.",
            },
        }
    })
}

pub(crate) async fn deploy(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "deploy", "deploy").await {
        return err;
    }

    let uuid_val = args.get("uuid");
    let tag_val = args.get("tag");
    let has_uuid = match uuid_val {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    };
    let has_tag = match tag_val {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    };
    if has_uuid == has_tag {
        return mcp_error(
            ctx,
            "deploy",
            "Give exactly one of uuid or tag.",
            Map::new(),
        )
        .await;
    }

    let cancel_raw = args
        .get("cancel_previous")
        .and_then(Value::as_str)
        .unwrap_or("none")
        .trim()
        .to_ascii_lowercase();
    let Some(cancel_previous) = CancelPreviousDeployments::parse(&cancel_raw) else {
        return mcp_error(
            ctx,
            "deploy",
            "cancel_previous must be one of: none, queued, building.",
            Map::new(),
        )
        .await;
    };

    let force = parse_bool(args.get("force"));

    if has_tag {
        let Some(tag) = tag_val.and_then(Value::as_str) else {
            return mcp_error(ctx, "deploy", "tag must be a string.", Map::new()).await;
        };
        if args.get("pull_request_id").is_some_and(|v| !v.is_null()) {
            return mcp_error(
                ctx,
                "deploy",
                "pull_request_id cannot be used with tag.",
                Map::new(),
            )
            .await;
        }
        if let Some(err) = ensure_confirmed(ctx, "deploy", args, "deploy by tag").await {
            return err;
        }
        let mut body = Map::new();
        body.insert("tag".into(), Value::String(tag.to_owned()));
        body.insert("force".into(), Value::Bool(force));
        body.insert(
            "cancel_previous".into(),
            Value::String(cancel_previous.as_str().to_owned()),
        );
        let result = match call_rest_api(ctx, "POST", "deploy", &HashMap::new(), &body).await {
            Ok(r) => r,
            Err(msg) => {
                let mut c = Map::new();
                c.insert("tag".into(), Value::String(tag.to_owned()));
                return mcp_error(ctx, "deploy", &msg, c).await;
            }
        };
        let mut actx = Map::new();
        actx.insert("tag".into(), Value::String(tag.to_owned()));
        actx.insert("status".into(), json!(result.status));
        if result.status >= 400 {
            let msg = result
                .body
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("Request failed.");
            return mcp_error(ctx, "deploy", msg, actx).await;
        }
        crate::audit::log(
            &ctx.state,
            &ctx.auth,
            &ctx.meta,
            "mcp.deploy",
            json!({
                "team_id": ctx.auth.team_id,
                "tag": tag,
                "force_rebuild": force,
            }),
            "info",
        )
        .await;
        let messages = result
            .body
            .get("message")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let deployments = result
            .body
            .get("details")
            .cloned()
            .unwrap_or_else(|| json!([]));
        return mcp_success(
            ctx,
            "deploy",
            respond(
                ctx,
                json!({
                    "ok": true,
                    "tag": tag,
                    "force": force,
                    "messages": messages,
                    "deployments": deployments,
                }),
                Vec::new(),
                None,
            ),
            actx,
        )
        .await;
    }

    let Some(uuid) = uuid_val.and_then(Value::as_str) else {
        return mcp_error(ctx, "deploy", "uuid argument is required.", Map::new()).await;
    };

    let Ok(Some(app)) = applications::find_in_team(&ctx.state.db, ctx.auth.team_id, uuid).await
    else {
        return mcp_error(
            ctx,
            "deploy",
            &format!("Application [{uuid}] not found."),
            ctx_resource_uuid(uuid),
        )
        .await;
    };
    if !ctx.auth.can_app(AccessLevel::Deploy, &app) {
        return mcp_error(
            ctx,
            "deploy",
            "This action is unauthorized.",
            ctx_resource_uuid(uuid),
        )
        .await;
    }

    let pull_request_id = parse_int(args.get("pull_request_id")).unwrap_or(0);
    if !(0..=2_147_483_647).contains(&pull_request_id) {
        return mcp_error(
            ctx,
            "deploy",
            "pull_request_id must be between 0 and 2147483647.",
            ctx_resource_uuid(uuid),
        )
        .await;
    }

    let Some(jobs) = ctx.state.jobs.as_ref() else {
        return mcp_error(
            ctx,
            "deploy",
            "Remote execution is not configured in this process.",
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    let deployment_uuid = new_public_id();
    let result = match jobs
        .queue_application_deployment(
            &app,
            &deployment_uuid,
            QueueOptions {
                pull_request_id,
                force_rebuild: force,
                is_mcp: true,
                cancel_previous: Some(cancel_previous),
                ..Default::default()
            },
        )
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return mcp_error(ctx, "deploy", &e, ctx_resource_uuid(uuid)).await;
        }
    };

    match result {
        Queued::Skipped {
            deployment_uuid: existing,
        } => {
            mcp_success(
                ctx,
                "deploy",
                respond(
                    ctx,
                    json!({
                        "ok": false,
                        "message": "Deployment already queued for this commit.",
                        "deployment_uuid": existing,
                    }),
                    Vec::new(),
                    None,
                ),
                ctx_resource_uuid(uuid),
            )
            .await
        }
        Queued::QueueFull => {
            mcp_success(
                ctx,
                "deploy",
                respond(
                    ctx,
                    json!({
                        "ok": false,
                        "message": "Deployment queue is full. Please wait for existing deployments to complete.",
                        "deployment_uuid": Value::Null,
                    }),
                    Vec::new(),
                    None,
                ),
                ctx_resource_uuid(uuid),
            )
            .await
        }
        Queued::Queued { .. } => {
            crate::audit::log(
                &ctx.state,
                &ctx.auth,
                &ctx.meta,
                "mcp.deploy",
                json!({
                    "team_id": ctx.auth.team_id,
                    "application_uuid": uuid,
                    "deployment_uuid": deployment_uuid,
                    "force_rebuild": force,
                    "pull_request_id": pull_request_id,
                }),
                "info",
            )
            .await;
            let mut actx = ctx_resource_uuid(uuid);
            actx.insert(
                "deployment_uuid".into(),
                Value::String(deployment_uuid.clone()),
            );
            mcp_success(
                ctx,
                "deploy",
                respond(
                    ctx,
                    json!({
                        "ok": true,
                        "message": "Deployment request queued.",
                        "application_uuid": uuid,
                        "deployment_uuid": deployment_uuid,
                        "force": force,
                        "pull_request_id": pull_request_id,
                        "next_tools": [{
                            "tool": "get_deployment",
                            "args": {"uuid": deployment_uuid, "include_log_summary": true},
                            "hint": "Poll status / failure summary",
                        }],
                    }),
                    Vec::new(),
                    None,
                ),
                actx,
            )
            .await
        }
    }
}

pub(crate) async fn cancel_deployment(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "deploy", "cancel_deployment").await {
        return err;
    }

    let uuid = match required_non_empty_str(args, "uuid", "uuid argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "cancel_deployment", msg, Map::new()).await,
    };

    let Some((rec, app)) = load_deployment_with_app(ctx, uuid).await else {
        return mcp_error(
            ctx,
            "cancel_deployment",
            &format!("Deployment [{uuid}] not found."),
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    if !ctx.auth.covers_whole_team() && !ctx.auth.can_app(AccessLevel::Deploy, &app) {
        return mcp_error(
            ctx,
            "cancel_deployment",
            "This action is unauthorized.",
            ctx_resource_uuid(uuid),
        )
        .await;
    }

    if ctx.state.db.ensure_writable().is_err() {
        return mcp_error(
            ctx,
            "cancel_deployment",
            "Database is read-only.",
            ctx_resource_uuid(uuid),
        )
        .await;
    }

    let dep_id = rec.get("id").and_then(Value::as_i64).unwrap_or(-1);
    let server_id = rec.get("server_id").and_then(Value::as_i64);
    let current_status = rec
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !matches!(current_status, "queued" | "in_progress") {
        return mcp_error(
            ctx,
            "cancel_deployment",
            &format!("Deployment cannot be cancelled. Current status: {current_status}"),
            ctx_resource_uuid(uuid),
        )
        .await;
    }

    let now = ctx.state.now();
    let transition =
        applications::transition_status(&ctx.state.db, dep_id, "cancelled-by-user", now).await;
    let prev = match transition {
        Ok(p) => p,
        Err(_) => {
            return mcp_error(
                ctx,
                "cancel_deployment",
                "Failed to cancel deployment.",
                ctx_resource_uuid(uuid),
            )
            .await;
        }
    };
    if !matches!(prev.as_deref(), Some("queued" | "in_progress")) {
        let refreshed = prev.unwrap_or_else(|| current_status.to_owned());
        return mcp_error(
            ctx,
            "cancel_deployment",
            &format!("Deployment cannot be cancelled. Current status: {refreshed}"),
            ctx_resource_uuid(uuid),
        )
        .await;
    }

    let _ = coolify_db::database_parts::update_row(
        &ctx.state.db,
        "application_deployment_queues",
        dep_id,
        &[("finished_at", ColumnValue::Time(now))],
        now,
    )
    .await;

    let entry = applications::LogEntry {
        command: None,
        output: "Deployment cancelled by user via MCP.".to_owned(),
        kind: "stderr",
        timestamp: chrono::Utc::now()
            .format("%Y-%m-%dT%H:%M:%S%.6fZ")
            .to_string(),
        hidden: false,
        batch: 1,
    };
    let _ = applications::append_log(&ctx.state.db, dep_id, &[entry], now).await;

    if let Some(jobs) = ctx.state.jobs.as_ref() {
        if let Ok(Some(dep)) = applications::deployment_by_uuid(&ctx.state.db, uuid).await {
            jobs.cleanup_cancelled_deployment(&dep).await;
        }
        jobs.sync_github_deployment(dep_id);
        if let Some(sid) = server_id {
            jobs.queue_next_deployment(app.id, sid).await;
        }
    }

    crate::audit::log(
        &ctx.state,
        &ctx.auth,
        &ctx.meta,
        "mcp.deployment.cancelled",
        json!({
            "team_id": ctx.auth.team_id,
            "deployment_uuid": uuid,
            "application_id": app.id.to_string(),
            "server_id": server_id,
        }),
        "info",
    )
    .await;

    mcp_success(
        ctx,
        "cancel_deployment",
        respond(
            ctx,
            json!({
                "ok": true,
                "message": "Deployment cancelled successfully.",
                "deployment_uuid": uuid,
                "status": "cancelled-by-user",
            }),
            Vec::new(),
            None,
        ),
        ctx_resource_uuid(uuid),
    )
    .await
}
