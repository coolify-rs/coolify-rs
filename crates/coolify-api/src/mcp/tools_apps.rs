//! Application, preview, deployment, tag, and GitHub App MCP tools:
//! `list_applications`, `get_application`, `list_application_previews`,
//! `list_deployments`, `get_deployment`, `list_tags`, `list_github_apps`,
//! `list_github_repositories`, `list_github_branches`.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::Duration;

use coolify_db::applications::{self, ApplicationRow};
use coolify_db::records::{APPLICATION, APPLICATION_DEPLOYMENT_QUEUE, Record, parse_row};
use coolify_db::{projects, servers};
use coolify_jobs::{git_http, github};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::mcp::McpCtx;
use crate::mcp::response::{
    DEFAULT_PER_PAGE, MAX_PER_PAGE, ToolOutcome, actions_for_application, actions_for_deployment,
    ctx_resource_uuid, ensure_ability, mcp_error, mcp_success, optional_non_empty_str,
    pagination_args, pagination_meta, parse_bool, parse_int, redact_log_text,
    required_non_empty_str, respond, scrub_sensitive,
};
use crate::routes::applications::{COMMAND_AND_CONFIGURATION_ATTRIBUTES, status_getter};
use crate::serialize::serialize_record;

const DEFAULT_LOG_LINES: usize = 40;
const MAX_LOG_LINES: usize = 100;
const MAX_LOG_CHARS: usize = 8_000;

static GITHUB_PATH_SEGMENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_.-]+$").unwrap_or_else(|_| unreachable!()));

pub(crate) fn list_applications_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "tag": {"type": "string", "description": "Optional tag name filter."},
            "project_uuid": {"type": "string", "description": "Optional project UUID filter."},
            "environment_uuid": {"type": "string", "description": "Optional environment UUID filter."},
            "server_uuid": {"type": "string", "description": "Optional server UUID filter (via destination)."},
            "status": {"type": "string", "description": "Optional status substring filter (e.g. running, exited)."},
            "name": {"type": "string", "description": "Optional name substring filter."},
            "page": {"type": "integer", "description": "Page number (default 1)."},
            "per_page": {"type": "integer", "description": "Items per page (default 50, max 100)."},
        }
    })
}

pub(crate) async fn list_applications(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_applications").await {
        return err;
    }

    let tag_name = match optional_non_empty_str(
        args,
        "tag",
        true,
        "tag argument must be a non-empty string.",
    ) {
        Ok(v) => v,
        Err(msg) => return mcp_error(ctx, "list_applications", msg, Map::new()).await,
    };
    let project_uuid = match optional_non_empty_str(
        args,
        "project_uuid",
        false,
        "project_uuid must be a non-empty string.",
    ) {
        Ok(v) => v,
        Err(msg) => return mcp_error(ctx, "list_applications", msg, Map::new()).await,
    };
    let environment_uuid = match optional_non_empty_str(
        args,
        "environment_uuid",
        false,
        "environment_uuid must be a non-empty string.",
    ) {
        Ok(v) => v,
        Err(msg) => return mcp_error(ctx, "list_applications", msg, Map::new()).await,
    };
    let server_uuid = match optional_non_empty_str(
        args,
        "server_uuid",
        false,
        "server_uuid must be a non-empty string.",
    ) {
        Ok(v) => v,
        Err(msg) => return mcp_error(ctx, "list_applications", msg, Map::new()).await,
    };
    let status_filter =
        match optional_non_empty_str(args, "status", true, "status must be a non-empty string.") {
            Ok(v) => v,
            Err(msg) => return mcp_error(ctx, "list_applications", msg, Map::new()).await,
        };
    let name_filter = match optional_non_empty_str(
        args,
        "name",
        true,
        "name argument must be a non-empty string.",
    ) {
        Ok(v) => v,
        Err(msg) => return mcp_error(ctx, "list_applications", msg, Map::new()).await,
    };

    let p_args = pagination_args(args, DEFAULT_PER_PAGE, MAX_PER_PAGE);
    let team_id = ctx.auth.team_id;

    let mut extra = Map::new();
    if let Some(v) = tag_name {
        extra.insert("tag".into(), Value::String(v.to_owned()));
    }
    if let Some(v) = project_uuid {
        extra.insert("project_uuid".into(), Value::String(v.to_owned()));
    }
    if let Some(v) = environment_uuid {
        extra.insert("environment_uuid".into(), Value::String(v.to_owned()));
    }
    if let Some(v) = server_uuid {
        extra.insert("server_uuid".into(), Value::String(v.to_owned()));
    }
    if let Some(v) = status_filter {
        extra.insert("status".into(), Value::String(v.to_owned()));
    }
    if let Some(v) = name_filter {
        extra.insert("name".into(), Value::String(v.to_owned()));
    }

    let filter_project_id = if let Some(pu) = project_uuid {
        match projects::find(&ctx.state.db, team_id, pu).await {
            Ok(Some(p)) => Some(p.id),
            _ => {
                let meta = pagination_meta("list_applications", &p_args, 0, extra);
                return mcp_success(
                    ctx,
                    "list_applications",
                    respond(ctx, json!([]), Vec::new(), Some(meta)),
                    Map::new(),
                )
                .await;
            }
        }
    } else {
        None
    };

    let filter_env_id = if let Some(eu) = environment_uuid {
        match projects::team_environment_by_uuid(&ctx.state.db, team_id, eu).await {
            Ok(Some((id, _, _))) => Some(id),
            _ => {
                let meta = pagination_meta("list_applications", &p_args, 0, extra);
                return mcp_success(
                    ctx,
                    "list_applications",
                    respond(ctx, json!([]), Vec::new(), Some(meta)),
                    Map::new(),
                )
                .await;
            }
        }
    } else {
        None
    };

    let filter_server_id = if let Some(su) = server_uuid {
        match servers::find(&ctx.state.db, team_id, su).await {
            Ok(Some(s)) => Some(s.id),
            _ => {
                let meta = pagination_meta("list_applications", &p_args, 0, extra);
                return mcp_success(
                    ctx,
                    "list_applications",
                    respond(ctx, json!([]), Vec::new(), Some(meta)),
                    Map::new(),
                )
                .await;
            }
        }
    } else {
        None
    };

    let tagged_app_ids: Option<HashSet<i64>> = if let Some(tn) = tag_name {
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT tg.taggable_id FROM taggables tg \
             JOIN tags t ON t.id = tg.tag_id \
             WHERE tg.taggable_type = $1 AND t.name = $2",
        )
        .bind(applications::MORPH)
        .bind(tn)
        .fetch_all(ctx.state.db.pool())
        .await
        .unwrap_or_default();
        Some(ids.into_iter().collect())
    } else {
        None
    };

    let mut rows = applications::list_for_team(&ctx.state.db, team_id)
        .await
        .unwrap_or_default();
    let status_lc = status_filter.map(str::to_ascii_lowercase);
    let name_lc = name_filter.map(str::to_ascii_lowercase);

    rows.retain(|app| {
        if let Some(pid) = filter_project_id
            && app.project.get("id").and_then(Value::as_i64) != Some(pid)
        {
            return false;
        }
        if let Some(eid) = filter_env_id
            && app.int("environment_id") != Some(eid)
        {
            return false;
        }
        if let Some(sid) = filter_server_id
            && app.server_id() != Some(sid)
        {
            return false;
        }
        if let Some(ref ids) = tagged_app_ids
            && !ids.contains(&app.id)
        {
            return false;
        }
        if let Some(ref st) = status_lc
            && !app
                .str("status")
                .unwrap_or_default()
                .to_ascii_lowercase()
                .contains(st)
        {
            return false;
        }
        if let Some(ref nf) = name_lc
            && !app
                .str("name")
                .unwrap_or_default()
                .to_ascii_lowercase()
                .contains(nf)
        {
            return false;
        }
        true
    });

    rows.sort_by(|a, b| {
        a.str("name")
            .unwrap_or("")
            .cmp(b.str("name").unwrap_or(""))
            .then_with(|| a.id.cmp(&b.id))
    });

    let total = rows.len();
    let page: Vec<Value> = rows
        .into_iter()
        .skip(p_args.offset)
        .take(p_args.per_page)
        .map(|app| {
            json!({
                "uuid": app.uuid,
                "name": app.raw.get("name").cloned().unwrap_or(Value::Null),
                "status": app.raw.get("status").cloned().unwrap_or(Value::Null),
                "fqdn": app.raw.get("fqdn").cloned().unwrap_or(Value::Null),
                "git_repository": app.raw.get("git_repository").cloned().unwrap_or(Value::Null),
                "project_uuid": app.project.get("uuid").cloned().unwrap_or(Value::Null),
                "project_name": app.project.get("name").cloned().unwrap_or(Value::Null),
                "environment_name": app.environment.get("name").cloned().unwrap_or(Value::Null),
                "environment_uuid": app.environment.get("uuid").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();

    let meta = pagination_meta("list_applications", &p_args, total, extra);
    mcp_success(
        ctx,
        "list_applications",
        respond(ctx, Value::Array(page), Vec::new(), Some(meta)),
        Map::new(),
    )
    .await
}

pub(crate) async fn get_application(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "get_application").await {
        return err;
    }

    let uuid = match required_non_empty_str(args, "uuid", "uuid argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "get_application", msg, Map::new()).await,
    };

    let Ok(Some(app)) = applications::find_in_team(&ctx.state.db, ctx.auth.team_id, uuid).await
    else {
        return mcp_error(
            ctx,
            "get_application",
            &format!("Application [{uuid}] not found."),
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    let mut rec = APPLICATION.present(app.raw.clone());
    rec.insert(
        "status".into(),
        Value::String(status_getter(app.str("status"))),
    );
    crate::routes::locked_values::redact_application(&ctx.state, &app, &mut rec).await;

    let visible_sensitive: &[&str] = if ctx.auth.can_read_sensitive {
        COMMAND_AND_CONFIGURATION_ATTRIBUTES
    } else {
        &[]
    };
    let serialized = Value::Object(serialize_record(rec));
    let data = scrub_sensitive(serialized, visible_sensitive);
    let status_val = data
        .get("status")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let actions = actions_for_application(uuid, status_val.as_deref());

    mcp_success(
        ctx,
        "get_application",
        respond(ctx, data, actions, None),
        ctx_resource_uuid(uuid),
    )
    .await
}

pub(crate) fn list_application_previews_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "uuid": {"type": "string", "description": "Application UUID."},
            "page": {"type": "integer", "description": "Page number (default 1)."},
            "per_page": {"type": "integer", "description": "Items per page (default 50, max 100)."},
        },
        "required": ["uuid"],
    })
}

pub(crate) async fn list_application_previews(
    ctx: &McpCtx,
    args: &Map<String, Value>,
) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_application_previews").await {
        return err;
    }

    let uuid = match required_non_empty_str(args, "uuid", "uuid argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "list_application_previews", msg, Map::new()).await,
    };

    let Ok(Some(app)) = applications::find_in_team(&ctx.state.db, ctx.auth.team_id, uuid).await
    else {
        return mcp_error(
            ctx,
            "list_application_previews",
            &format!("Application [{uuid}] not found."),
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    let p_args = pagination_args(args, DEFAULT_PER_PAGE, MAX_PER_PAGE);
    let total: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM application_previews WHERE application_id = $1 AND deleted_at IS NULL",
    )
    .bind(app.id)
    .fetch_one(ctx.state.db.pool())
    .await
    .unwrap_or(0);

    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT row_to_json(ap)::text FROM application_previews ap \
         WHERE ap.application_id = $1 AND ap.deleted_at IS NULL \
         ORDER BY ap.pull_request_id DESC LIMIT $2 OFFSET $3",
    )
    .bind(app.id)
    .bind(p_args.per_page as i64)
    .bind(p_args.offset as i64)
    .fetch_all(ctx.state.db.pool())
    .await
    .unwrap_or_default();

    let previews: Vec<Value> = rows
        .iter()
        .filter_map(|r| parse_row(r).ok())
        .map(|rec| {
            let obj = serialize_record(rec);
            let get = |k: &str| obj.get(k).cloned().unwrap_or(Value::Null);
            scrub_sensitive(
                json!({
                    "uuid": get("uuid"),
                    "pull_request_id": get("pull_request_id"),
                    "pull_request_html_url": get("pull_request_html_url"),
                    "fqdn": get("fqdn"),
                    "status": get("status"),
                    "git_type": get("git_type"),
                    "docker_registry_image_tag": get("docker_registry_image_tag"),
                    "last_online_at": get("last_online_at"),
                    "created_at": get("created_at"),
                    "updated_at": get("updated_at"),
                }),
                &[],
            )
        })
        .collect();

    let mut extra = Map::new();
    extra.insert("uuid".into(), Value::String(uuid.to_owned()));
    let meta = pagination_meta(
        "list_application_previews",
        &p_args,
        usize::try_from(total).unwrap_or(0),
        extra,
    );
    let actions = vec![
        json!({"tool": "get_application", "args": {"uuid": uuid}, "hint": "Parent application"}),
        json!({"tool": "list_deployments", "args": {"application_uuid": uuid}, "hint": "Deployments (includes PR deploys)"}),
    ];

    mcp_success(
        ctx,
        "list_application_previews",
        respond(
            ctx,
            json!({
                "application_uuid": uuid,
                "previews": previews,
            }),
            actions,
            Some(meta),
        ),
        ctx_resource_uuid(uuid),
    )
    .await
}

pub(crate) fn list_deployments_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "application_uuid": {"type": "string", "description": "Optional application UUID for deployment history."},
            "status": {"type": "string", "description": "Optional status filter when not using application_uuid: in_progress, queued, finished, failed, or all."},
            "page": {"type": "integer", "description": "Page number (default 1)."},
            "per_page": {"type": "integer", "description": "Items per page (default 50, max 100)."},
        }
    })
}

fn summarize_deployment(rec: Record, application_uuid: Option<&str>) -> Value {
    let is_mcp = rec.get("is_mcp").cloned().unwrap_or(Value::Null);
    let presented = APPLICATION_DEPLOYMENT_QUEUE.present(rec);
    let obj = serialize_record(presented);
    let get = |k: &str| obj.get(k).cloned().unwrap_or(Value::Null);
    scrub_sensitive(
        json!({
            "deployment_uuid": get("deployment_uuid"),
            "application_uuid": application_uuid.map_or(Value::Null, |u| Value::String(u.to_owned())),
            "application_name": get("application_name"),
            "server_name": get("server_name"),
            "status": get("status"),
            "commit": get("commit"),
            "commit_message": get("commit_message"),
            "pull_request_id": get("pull_request_id"),
            "force_rebuild": get("force_rebuild"),
            "is_webhook": get("is_webhook"),
            "is_api": get("is_api"),
            "is_mcp": is_mcp,
            "deployment_url": get("deployment_url"),
            "created_at": get("created_at"),
            "updated_at": get("updated_at"),
            "finished_at": get("finished_at"),
        }),
        &[],
    )
}

pub(crate) async fn list_deployments(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_deployments").await {
        return err;
    }

    let app_uuid = match optional_non_empty_str(
        args,
        "application_uuid",
        false,
        "application_uuid must be a non-empty string.",
    ) {
        Ok(v) => v,
        Err(msg) => return mcp_error(ctx, "list_deployments", msg, Map::new()).await,
    };

    let p_args = pagination_args(args, DEFAULT_PER_PAGE, MAX_PER_PAGE);
    let team_id = ctx.auth.team_id;

    if let Some(auuid) = app_uuid {
        let Ok(Some(app)) = applications::find_in_team(&ctx.state.db, team_id, auuid).await else {
            return mcp_error(
                ctx,
                "list_deployments",
                &format!("Application [{auuid}] not found."),
                ctx_resource_uuid(auuid),
            )
            .await;
        };
        let app_id_str = app.id.to_string();
        let total: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM application_deployment_queues WHERE application_id = $1",
        )
        .bind(&app_id_str)
        .fetch_one(ctx.state.db.pool())
        .await
        .unwrap_or(0);

        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT row_to_json(d)::text FROM application_deployment_queues d \
             WHERE d.application_id = $1 ORDER BY d.created_at DESC LIMIT $2 OFFSET $3",
        )
        .bind(&app_id_str)
        .bind(p_args.per_page as i64)
        .bind(p_args.offset as i64)
        .fetch_all(ctx.state.db.pool())
        .await
        .unwrap_or_default();

        let summaries: Vec<Value> = rows
            .iter()
            .filter_map(|r| parse_row(r).ok())
            .map(|rec| summarize_deployment(rec, Some(&app.uuid)))
            .collect();

        let mut extra = Map::new();
        extra.insert("application_uuid".into(), Value::String(auuid.to_owned()));
        let meta = pagination_meta(
            "list_deployments",
            &p_args,
            usize::try_from(total).unwrap_or(0),
            extra,
        );
        return mcp_success(
            ctx,
            "list_deployments",
            respond(ctx, Value::Array(summaries), Vec::new(), Some(meta)),
            Map::new(),
        )
        .await;
    }

    let status_arg = args.get("status").and_then(Value::as_str);
    let statuses: Option<Vec<String>> = match status_arg {
        Some("all") => None,
        Some(s) if !s.is_empty() => Some(vec![s.to_owned()]),
        _ => Some(vec!["in_progress".to_owned(), "queued".to_owned()]),
    };

    let apps = applications::list_for_team(&ctx.state.db, team_id)
        .await
        .unwrap_or_default();
    let app_uuid_by_id: HashMap<String, String> = apps
        .iter()
        .map(|a| (a.id.to_string(), a.uuid.clone()))
        .collect();
    let app_id_strings: Vec<String> = app_uuid_by_id.keys().cloned().collect();

    let (total, rows): (i64, Vec<String>) = if app_id_strings.is_empty() {
        (0, Vec::new())
    } else if let Some(ref st) = statuses {
        let total = sqlx::query_scalar(
            "SELECT count(*) FROM application_deployment_queues \
             WHERE application_id = ANY($1) AND status = ANY($2)",
        )
        .bind(&app_id_strings)
        .bind(st)
        .fetch_one(ctx.state.db.pool())
        .await
        .unwrap_or(0);
        let rows = sqlx::query_scalar(
            "SELECT row_to_json(d)::text FROM application_deployment_queues d \
             WHERE d.application_id = ANY($1) AND d.status = ANY($2) \
             ORDER BY d.id DESC LIMIT $3 OFFSET $4",
        )
        .bind(&app_id_strings)
        .bind(st)
        .bind(p_args.per_page as i64)
        .bind(p_args.offset as i64)
        .fetch_all(ctx.state.db.pool())
        .await
        .unwrap_or_default();
        (total, rows)
    } else {
        let total = sqlx::query_scalar(
            "SELECT count(*) FROM application_deployment_queues WHERE application_id = ANY($1)",
        )
        .bind(&app_id_strings)
        .fetch_one(ctx.state.db.pool())
        .await
        .unwrap_or(0);
        let rows = sqlx::query_scalar(
            "SELECT row_to_json(d)::text FROM application_deployment_queues d \
             WHERE d.application_id = ANY($1) ORDER BY d.id DESC LIMIT $2 OFFSET $3",
        )
        .bind(&app_id_strings)
        .bind(p_args.per_page as i64)
        .bind(p_args.offset as i64)
        .fetch_all(ctx.state.db.pool())
        .await
        .unwrap_or_default();
        (total, rows)
    };

    let summaries: Vec<Value> = rows
        .iter()
        .filter_map(|r| parse_row(r).ok())
        .map(|rec| {
            let aid = rec
                .get("application_id")
                .and_then(|v| {
                    v.as_str()
                        .map(ToOwned::to_owned)
                        .or_else(|| v.as_i64().map(|n| n.to_string()))
                })
                .unwrap_or_default();
            let auuid = app_uuid_by_id.get(&aid).map(String::as_str);
            summarize_deployment(rec, auuid)
        })
        .collect();

    let mut extra = Map::new();
    if let Some(s) = status_arg
        && !s.is_empty()
    {
        extra.insert("status".into(), Value::String(s.to_owned()));
    }
    let meta = pagination_meta(
        "list_deployments",
        &p_args,
        usize::try_from(total).unwrap_or(0),
        extra,
    );
    mcp_success(
        ctx,
        "list_deployments",
        respond(ctx, Value::Array(summaries), Vec::new(), Some(meta)),
        Map::new(),
    )
    .await
}

pub(crate) fn get_deployment_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "uuid": {"type": "string", "description": "Deployment UUID."},
            "include_log_summary": {
                "type": "boolean",
                "description": "If true, include a capped redacted tail of deploy output; requires read:sensitive (default false).",
            },
            "log_lines": {
                "type": "integer",
                "description": "Log summary lines when include_log_summary is true (default 40, max 100).",
            },
        },
        "required": ["uuid"],
    })
}

fn tail_truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut start = s.len() - max_bytes;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].to_owned()
}

fn build_log_summary(raw_logs: Option<&str>, max_lines: usize) -> Value {
    let Some(raw) = raw_logs.filter(|s| !s.trim().is_empty()) else {
        return json!({
            "available": false,
            "lines": 0,
            "truncated": false,
            "text": Value::Null,
        });
    };

    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Array(entries)) => {
            let mut outputs: Vec<String> = Vec::new();
            for entry in entries {
                let Some(obj) = entry.as_object() else {
                    continue;
                };
                if parse_bool(obj.get("hidden")) {
                    continue;
                }
                let kind = obj.get("type").and_then(Value::as_str).unwrap_or("stdout");
                let output = obj.get("output").and_then(Value::as_str).unwrap_or("");
                let prefix = if kind == "stderr" || kind == "error" {
                    "[err] "
                } else {
                    ""
                };
                let line = format!("{prefix}{}", redact_log_text(output, &[], &[]));
                if !line.trim().is_empty() {
                    outputs.push(line);
                }
            }
            let total_outputs = outputs.len();
            let start = total_outputs.saturating_sub(max_lines);
            let tail = &outputs[start..];
            let joined = tail.join("\n");
            let truncated = total_outputs > max_lines || joined.len() > MAX_LOG_CHARS;
            let text = tail_truncate_utf8(&joined, MAX_LOG_CHARS);
            json!({
                "available": true,
                "lines": tail.len(),
                "truncated": truncated,
                "text": text,
            })
        }
        Ok(_) => json!({
            "available": false,
            "lines": 0,
            "truncated": false,
            "text": Value::Null,
        }),
        Err(_) => {
            let redacted = redact_log_text(raw, &[], &[]);
            let all_lines: Vec<&str> = redacted.lines().collect();
            let start = all_lines.len().saturating_sub(max_lines);
            let tail = &all_lines[start..];
            let joined = tail.join("\n");
            let truncated = all_lines.len() > max_lines || joined.len() > MAX_LOG_CHARS;
            let text = tail_truncate_utf8(&joined, MAX_LOG_CHARS);
            let line_count = text.matches('\n').count() + 1;
            json!({
                "available": true,
                "lines": line_count,
                "truncated": truncated,
                "text": text,
            })
        }
    }
}

pub(crate) async fn load_deployment_with_app(
    ctx: &McpCtx,
    uuid: &str,
) -> Option<(Record, ApplicationRow)> {
    let row_text: String = sqlx::query_scalar(
        "SELECT row_to_json(d)::text FROM application_deployment_queues d \
         WHERE d.deployment_uuid = $1 LIMIT 1",
    )
    .bind(uuid)
    .fetch_optional(ctx.state.db.pool())
    .await
    .ok()??;
    let rec = parse_row(&row_text).ok()?;
    let app_id: i64 = rec.get("application_id").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
    })?;
    let app = applications::find_with_trashed(&ctx.state.db, app_id)
        .await
        .ok()??;
    if app.team_id != ctx.auth.team_id || !applications::visible(&app) {
        return None;
    }
    Some((rec, app))
}

pub(crate) async fn get_deployment(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "get_deployment").await {
        return err;
    }

    let include_summary = parse_bool(args.get("include_log_summary"));
    if include_summary
        && let Some(err) = ensure_ability(ctx, "read:sensitive", "get_deployment").await
    {
        return err;
    }

    let uuid = match required_non_empty_str(args, "uuid", "uuid argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "get_deployment", msg, Map::new()).await,
    };

    let Some((rec, app)) = load_deployment_with_app(ctx, uuid).await else {
        return mcp_error(
            ctx,
            "get_deployment",
            &format!("Deployment [{uuid}] not found."),
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    let raw_logs = rec
        .get("logs")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let is_mcp = rec.get("is_mcp").cloned().unwrap_or(Value::Null);
    let presented = APPLICATION_DEPLOYMENT_QUEUE.present(rec);
    let obj = serialize_record(presented);
    let get = |k: &str| obj.get(k).cloned().unwrap_or(Value::Null);

    let mut data = match scrub_sensitive(
        json!({
            "deployment_uuid": get("deployment_uuid"),
            "application_uuid": app.uuid,
            "application_name": get("application_name"),
            "server_name": get("server_name"),
            "status": get("status"),
            "commit": get("commit"),
            "commit_message": get("commit_message"),
            "pull_request_id": get("pull_request_id"),
            "force_rebuild": get("force_rebuild"),
            "is_webhook": get("is_webhook"),
            "is_api": get("is_api"),
            "is_mcp": is_mcp,
            "restart_only": get("restart_only"),
            "rollback": get("rollback"),
            "git_type": get("git_type"),
            "deployment_url": get("deployment_url"),
            "docker_registry_image_tag": get("docker_registry_image_tag"),
            "created_at": get("created_at"),
            "updated_at": get("updated_at"),
            "finished_at": get("finished_at"),
        }),
        &[],
    ) {
        Value::Object(m) => m,
        _ => Map::new(),
    };

    if include_summary {
        let lines = usize::try_from(
            parse_int(args.get("log_lines"))
                .unwrap_or(DEFAULT_LOG_LINES as i64)
                .clamp(1, MAX_LOG_LINES as i64),
        )
        .unwrap_or(DEFAULT_LOG_LINES);
        data.insert(
            "log_summary".into(),
            build_log_summary(raw_logs.as_deref(), lines),
        );
    }

    mcp_success(
        ctx,
        "get_deployment",
        respond(
            ctx,
            Value::Object(data),
            actions_for_deployment(uuid, Some(&app.uuid)),
            None,
        ),
        ctx_resource_uuid(uuid),
    )
    .await
}

pub(crate) async fn list_tags(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_tags").await {
        return err;
    }

    let p_args = pagination_args(args, DEFAULT_PER_PAGE, MAX_PER_PAGE);
    let total: i64 = sqlx::query_scalar("SELECT count(*) FROM tags WHERE team_id = $1")
        .bind(ctx.auth.team_id)
        .fetch_one(ctx.state.db.pool())
        .await
        .unwrap_or(0);

    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT uuid, name FROM tags WHERE team_id = $1 ORDER BY name LIMIT $2 OFFSET $3",
    )
    .bind(ctx.auth.team_id)
    .bind(p_args.per_page as i64)
    .bind(p_args.offset as i64)
    .fetch_all(ctx.state.db.pool())
    .await
    .unwrap_or_default();

    let tags: Vec<Value> = rows
        .into_iter()
        .map(|(uuid, name)| json!({"uuid": uuid, "name": name}))
        .collect();
    let meta = pagination_meta(
        "list_tags",
        &p_args,
        usize::try_from(total).unwrap_or(0),
        Map::new(),
    );
    mcp_success(
        ctx,
        "list_tags",
        respond(ctx, Value::Array(tags), Vec::new(), Some(meta)),
        Map::new(),
    )
    .await
}

pub(crate) async fn list_github_apps(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_github_apps").await {
        return err;
    }

    let p_args = pagination_args(args, DEFAULT_PER_PAGE, MAX_PER_PAGE);
    let total: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM github_apps WHERE team_id = $1 OR is_system_wide = true",
    )
    .bind(ctx.auth.team_id)
    .fetch_one(ctx.state.db.pool())
    .await
    .unwrap_or(0);

    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT row_to_json(g)::text FROM github_apps g \
         WHERE g.team_id = $1 OR g.is_system_wide = true \
         ORDER BY g.name LIMIT $2 OFFSET $3",
    )
    .bind(ctx.auth.team_id)
    .bind(p_args.per_page as i64)
    .bind(p_args.offset as i64)
    .fetch_all(ctx.state.db.pool())
    .await
    .unwrap_or_default();

    let apps: Vec<Value> = rows
        .iter()
        .filter_map(|r| parse_row(r).ok())
        .map(|rec| {
            let get = |k: &str| rec.get(k).cloned().unwrap_or(Value::Null);
            let app_type = rec
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("github_app");
            scrub_sensitive(
                json!({
                    "uuid": get("uuid"),
                    "name": get("name"),
                    "organization": get("organization"),
                    "api_url": get("api_url"),
                    "html_url": get("html_url"),
                    "is_system_wide": get("is_system_wide"),
                    "is_public": get("is_public"),
                    "type": app_type,
                }),
                &[],
            )
        })
        .collect();

    let meta = pagination_meta(
        "list_github_apps",
        &p_args,
        usize::try_from(total).unwrap_or(0),
        Map::new(),
    );
    mcp_success(
        ctx,
        "list_github_apps",
        respond(ctx, Value::Array(apps), Vec::new(), Some(meta)),
        Map::new(),
    )
    .await
}

async fn find_github_app(ctx: &McpCtx, uuid: &str) -> Option<Record> {
    let row: String = sqlx::query_scalar(
        "SELECT row_to_json(g)::text FROM github_apps g \
         WHERE g.uuid = $1 AND (g.team_id = $2 OR g.is_system_wide = true) LIMIT 1",
    )
    .bind(uuid)
    .bind(ctx.auth.team_id)
    .fetch_optional(ctx.state.db.pool())
    .await
    .ok()??;
    parse_row(&row).ok()
}

fn is_filled(rec: &Record, key: &str) -> bool {
    match rec.get(key) {
        None | Some(Value::Null) => false,
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Number(_)) => true,
        _ => false,
    }
}

pub(crate) fn list_github_repositories_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "github_app_uuid": {"type": "string", "description": "GitHub app UUID."},
        },
        "required": ["github_app_uuid"],
    })
}

pub(crate) async fn list_github_repositories(
    ctx: &McpCtx,
    args: &Map<String, Value>,
) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_github_repositories").await {
        return err;
    }

    let app_uuid = match required_non_empty_str(
        args,
        "github_app_uuid",
        "github_app_uuid argument is required.",
    ) {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "list_github_repositories", msg, Map::new()).await,
    };

    let Some(app) = find_github_app(ctx, app_uuid).await else {
        return mcp_error(
            ctx,
            "list_github_repositories",
            &format!("GitHub app [{app_uuid}] not found."),
            ctx_resource_uuid(app_uuid),
        )
        .await;
    };

    let is_public = app
        .get("is_public")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if is_public
        || !is_filled(&app, "app_id")
        || !is_filled(&app, "installation_id")
        || !is_filled(&app, "private_key_id")
    {
        return mcp_error(
            ctx,
            "list_github_repositories",
            "This GitHub source is public or missing app installation credentials. list_github_repositories requires a configured GitHub App with installation access. Use list_github_apps to pick a non-public app, or list_github_branches with owner/repo for public repositories.",
            ctx_resource_uuid(app_uuid),
        )
        .await;
    }

    let token = match github::installation_token_within(
        &ctx.state.db,
        ctx.state.encrypter.as_ref(),
        Some(&app),
        Some(Duration::from_secs(20)),
    )
    .await
    {
        Ok(t) => t,
        Err(e) => {
            return mcp_error(
                ctx,
                "list_github_repositories",
                &format!("Failed to load repositories: {e}"),
                ctx_resource_uuid(app_uuid),
            )
            .await;
        }
    };

    let api_url = app
        .get("api_url")
        .and_then(Value::as_str)
        .unwrap_or("https://api.github.com")
        .trim_end_matches('/');
    let client = match git_http::client(
        Some(&ctx.state.db),
        git_http::may_use_private_networks(&app),
        api_url,
        Duration::from_secs(20),
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            return mcp_error(
                ctx,
                "list_github_repositories",
                &format!("Failed to load repositories: {e}"),
                ctx_resource_uuid(app_uuid),
            )
            .await;
        }
    };

    let mut repositories: Vec<Value> = Vec::new();
    for page in 1..=20 {
        let url = format!("{api_url}/installation/repositories?per_page=100&page={page}");
        let resp = match client
            .get(&url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                return mcp_error(
                    ctx,
                    "list_github_repositories",
                    &format!("Failed to load repositories: {e}"),
                    ctx_resource_uuid(app_uuid),
                )
                .await;
            }
        };

        let status = resp.status().as_u16();
        if status >= 400 {
            let hint = match status {
                401 | 403 => "GitHub app credentials/installation invalid or missing permissions.",
                404 => "GitHub installation or endpoint not found.",
                _ => "GitHub API request failed.",
            };
            return mcp_error(
                ctx,
                "list_github_repositories",
                &format!("{hint} (HTTP {status})"),
                ctx_resource_uuid(app_uuid),
            )
            .await;
        }

        let body: Value = resp.json().await.unwrap_or(Value::Null);
        let Some(batch) = body.get("repositories").and_then(Value::as_array) else {
            break;
        };
        if batch.is_empty() {
            break;
        }
        let batch_len = batch.len();
        for repo in batch {
            repositories.push(json!({
                "id": repo.get("id").cloned().unwrap_or(Value::Null),
                "name": repo.get("name").cloned().unwrap_or(Value::Null),
                "full_name": repo.get("full_name").cloned().unwrap_or(Value::Null),
                "private": repo.get("private").cloned().unwrap_or(Value::Null),
                "html_url": repo.get("html_url").cloned().unwrap_or(Value::Null),
                "default_branch": repo.get("default_branch").cloned().unwrap_or(Value::Null),
            }));
        }
        if batch_len < 100 {
            break;
        }
    }

    mcp_success(
        ctx,
        "list_github_repositories",
        respond(
            ctx,
            json!({
                "github_app_uuid": app_uuid,
                "repositories": repositories,
            }),
            Vec::new(),
            None,
        ),
        ctx_resource_uuid(app_uuid),
    )
    .await
}

pub(crate) fn list_github_branches_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "github_app_uuid": {"type": "string", "description": "GitHub app UUID."},
            "owner": {"type": "string", "description": "Repository owner."},
            "repo": {"type": "string", "description": "Repository name."},
        },
        "required": ["github_app_uuid", "owner", "repo"],
    })
}

pub(crate) async fn list_github_branches(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_github_branches").await {
        return err;
    }

    let app_uuid = match required_non_empty_str(
        args,
        "github_app_uuid",
        "github_app_uuid argument is required.",
    ) {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "list_github_branches", msg, Map::new()).await,
    };
    let owner = match required_non_empty_str(args, "owner", "owner argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "list_github_branches", msg, Map::new()).await,
    };
    let repo = match required_non_empty_str(args, "repo", "repo argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "list_github_branches", msg, Map::new()).await,
    };

    if !GITHUB_PATH_SEGMENT.is_match(owner) {
        return mcp_error(
            ctx,
            "list_github_branches",
            "owner must be a valid GitHub login or organization name.",
            Map::new(),
        )
        .await;
    }
    if !GITHUB_PATH_SEGMENT.is_match(repo) {
        return mcp_error(
            ctx,
            "list_github_branches",
            "repo must be a valid GitHub repository name.",
            Map::new(),
        )
        .await;
    }

    let Some(app) = find_github_app(ctx, app_uuid).await else {
        return mcp_error(
            ctx,
            "list_github_branches",
            &format!("GitHub app [{app_uuid}] not found."),
            ctx_resource_uuid(app_uuid),
        )
        .await;
    };

    let is_public = app
        .get("is_public")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_creds = is_filled(&app, "app_id")
        && is_filled(&app, "installation_id")
        && is_filled(&app, "private_key_id");
    if !is_public && !has_creds {
        return mcp_error(
            ctx,
            "list_github_branches",
            "This GitHub app is not public and is missing installation credentials. Configure the app, or use a public GitHub source.",
            ctx_resource_uuid(app_uuid),
        )
        .await;
    }

    let token = if is_public {
        None
    } else {
        match github::installation_token_within(
            &ctx.state.db,
            ctx.state.encrypter.as_ref(),
            Some(&app),
            Some(Duration::from_secs(20)),
        )
        .await
        {
            Ok(t) => Some(t),
            Err(e) => {
                return mcp_error(
                    ctx,
                    "list_github_branches",
                    &format!("Failed to load branches: {e}"),
                    ctx_resource_uuid(app_uuid),
                )
                .await;
            }
        }
    };

    let api_url = app
        .get("api_url")
        .and_then(Value::as_str)
        .unwrap_or("https://api.github.com")
        .trim_end_matches('/');
    let client = match git_http::client(
        Some(&ctx.state.db),
        git_http::may_use_private_networks(&app),
        api_url,
        Duration::from_secs(20),
    )
    .await
    {
        Ok(c) => c,
        Err(e) => {
            return mcp_error(
                ctx,
                "list_github_branches",
                &format!("Failed to load branches: {e}"),
                ctx_resource_uuid(app_uuid),
            )
            .await;
        }
    };

    let mut branches: Vec<Value> = Vec::new();
    for page in 1..=20 {
        let url = format!("{api_url}/repos/{owner}/{repo}/branches?per_page=100&page={page}");
        let mut req = client
            .get(&url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(ref tok) = token {
            req = req.header("Authorization", format!("Bearer {tok}"));
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                return mcp_error(
                    ctx,
                    "list_github_branches",
                    &format!("Failed to load branches: {e}"),
                    ctx_resource_uuid(app_uuid),
                )
                .await;
            }
        };

        let status = resp.status().as_u16();
        if status >= 400 {
            let hint = match status {
                401 | 403 => "GitHub app credentials/installation invalid or missing permissions.",
                404 => "Repository not found or not accessible to this GitHub app.",
                _ => "GitHub API request failed.",
            };
            return mcp_error(
                ctx,
                "list_github_branches",
                &format!("{hint} (HTTP {status})"),
                ctx_resource_uuid(app_uuid),
            )
            .await;
        }

        let body: Value = resp.json().await.unwrap_or(Value::Null);
        let Some(batch) = body.as_array() else {
            break;
        };
        if batch.is_empty() {
            break;
        }
        let batch_len = batch.len();
        for branch in batch {
            branches.push(json!({
                "name": branch.get("name").cloned().unwrap_or(Value::Null),
                "protected": branch.get("protected").cloned().unwrap_or(Value::Null),
                "commit_sha": branch
                    .get("commit")
                    .and_then(|c| c.get("sha"))
                    .cloned()
                    .unwrap_or(Value::Null),
            }));
        }
        if batch_len < 100 {
            break;
        }
    }

    mcp_success(
        ctx,
        "list_github_branches",
        respond(
            ctx,
            json!({
                "github_app_uuid": app_uuid,
                "owner": owner,
                "repo": repo,
                "branches": branches,
            }),
            Vec::new(),
            None,
        ),
        ctx_resource_uuid(app_uuid),
    )
    .await
}
