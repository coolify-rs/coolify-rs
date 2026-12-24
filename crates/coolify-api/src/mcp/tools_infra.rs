//! Infrastructure, project, environment, and cross-resource MCP tools:
//! `list_servers`, `get_server`, `get_server_domains`, `get_server_resources`,
//! `get_server_metrics`, `list_destinations`, `get_destination`,
//! `list_projects`, `get_project`, `get_environment`, `list_resources`.

use std::collections::HashSet;

use coolify_db::{applications, databases, destinations, projects, servers, services};
use serde_json::{Map, Value, json};

use crate::mcp::McpCtx;
use crate::mcp::response::{
    DEFAULT_PER_PAGE, MAX_PER_PAGE, ToolOutcome, actions_for_project, actions_for_server,
    ctx_resource_uuid, ensure_ability, mcp_error, mcp_success, optional_non_empty_str,
    pagination_args, pagination_meta, parse_int, parse_strict_int, required_non_empty_str, respond,
    scrub_sensitive,
};
use crate::routes::servers::ip_accessor;
use crate::routes::services::status_of as service_status_of;

pub(crate) fn list_servers_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "reachable": {
                "type": "boolean",
                "description": "Optional filter: only reachable (true) or unreachable (false) servers.",
            },
            "page": {"type": "integer", "description": "Page number (default 1)."},
            "per_page": {"type": "integer", "description": "Items per page (default 50, max 100)."},
        }
    })
}

pub(crate) async fn list_servers(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_servers").await {
        return err;
    }

    let reachable_filter: Option<bool> = match args.get("reachable") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(Value::String(s)) => match s.to_ascii_lowercase().as_str() {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => {
                return mcp_error(
                    ctx,
                    "list_servers",
                    "reachable must be true or false.",
                    Map::new(),
                )
                .await;
            }
        },
        Some(_) => {
            return mcp_error(
                ctx,
                "list_servers",
                "reachable must be true or false.",
                Map::new(),
            )
            .await;
        }
    };

    let p_args = pagination_args(args, DEFAULT_PER_PAGE, MAX_PER_PAGE);
    let mut rows = servers::list_by_name(&ctx.state.db, ctx.auth.team_id)
        .await
        .unwrap_or_default();
    if let Some(want) = reachable_filter {
        rows.retain(|s| {
            s.settings
                .as_ref()
                .and_then(|st| st.get("is_reachable"))
                .and_then(Value::as_bool)
                == Some(want)
        });
    }
    let total = rows.len();
    let page: Vec<Value> = rows
        .into_iter()
        .skip(p_args.offset)
        .take(p_args.per_page)
        .map(|s| {
            let ip = s
                .record
                .get("ip")
                .and_then(Value::as_str)
                .map(ip_accessor)
                .map_or(Value::Null, Value::String);
            let is_reachable = s
                .settings
                .as_ref()
                .and_then(|st| st.get("is_reachable"))
                .cloned()
                .unwrap_or(Value::Null);
            let is_usable = s
                .settings
                .as_ref()
                .and_then(|st| st.get("is_usable"))
                .cloned()
                .unwrap_or(Value::Null);
            json!({
                "uuid": s.uuid,
                "name": s.record.get("name").cloned().unwrap_or(Value::Null),
                "ip": ip,
                "is_reachable": is_reachable,
                "is_usable": is_usable,
            })
        })
        .collect();

    let mut extra = Map::new();
    if let Some(want) = reachable_filter {
        extra.insert(
            "reachable".into(),
            Value::String(if want { "true" } else { "false" }.to_owned()),
        );
    }
    let meta = pagination_meta("list_servers", &p_args, total, extra);
    mcp_success(
        ctx,
        "list_servers",
        respond(ctx, Value::Array(page), Vec::new(), Some(meta)),
        Map::new(),
    )
    .await
}

pub(crate) fn uuid_required_schema(desc: &str) -> Value {
    json!({
        "type": "object",
        "properties": {
            "uuid": {"type": "string", "description": desc},
        },
        "required": ["uuid"],
    })
}

pub(crate) async fn get_server(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "get_server").await {
        return err;
    }

    let uuid = match required_non_empty_str(args, "uuid", "uuid argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "get_server", msg, Map::new()).await,
    };

    let Ok(Some(server)) = servers::find(&ctx.state.db, ctx.auth.team_id, uuid).await else {
        return mcp_error(
            ctx,
            "get_server",
            &format!("Server [{uuid}] not found."),
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    let raw_val = match crate::routes::servers::present_for_mcp(&ctx.state, &ctx.auth, &server) {
        Ok(v) => v,
        Err(_) => {
            return mcp_error(
                ctx,
                "get_server",
                "Failed to serialize server.",
                ctx_resource_uuid(uuid),
            )
            .await;
        }
    };
    let mut data = match scrub_sensitive(raw_val, &[]) {
        Value::Object(m) => m,
        _ => Map::new(),
    };
    let setting = |k: &str| {
        server
            .settings
            .as_ref()
            .and_then(|st| st.get(k))
            .cloned()
            .unwrap_or(Value::Null)
    };
    data.insert("is_reachable".into(), setting("is_reachable"));
    data.insert("is_usable".into(), setting("is_usable"));
    data.insert("connection_timeout".into(), setting("connection_timeout"));

    mcp_success(
        ctx,
        "get_server",
        respond(ctx, Value::Object(data), actions_for_server(uuid), None),
        ctx_resource_uuid(uuid),
    )
    .await
}

fn domain_host_without_port(fqdn: &str) -> String {
    let stripped = fqdn.replace("http://", "").replace("https://", "");
    let authority = stripped.split('/').next().unwrap_or_default().trim();
    if authority.starts_with('[')
        && let Some(end) = authority.find(']')
    {
        return authority[..=end].to_owned();
    }
    authority
        .split(':')
        .next()
        .unwrap_or_default()
        .trim()
        .to_owned()
}

pub(crate) async fn get_server_domains(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "get_server_domains").await {
        return err;
    }

    let uuid = match required_non_empty_str(args, "uuid", "uuid argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "get_server_domains", msg, Map::new()).await,
    };

    let Ok(Some(server)) = servers::find(&ctx.state.db, ctx.auth.team_id, uuid).await else {
        return mcp_error(
            ctx,
            "get_server_domains",
            &format!("Server [{uuid}] not found."),
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    let apps = applications::list_for_team(&ctx.state.db, ctx.auth.team_id)
        .await
        .unwrap_or_default();
    let mut domains: Vec<Value> = Vec::new();
    for app in apps
        .into_iter()
        .filter(|a| a.server_id() == Some(server.id))
    {
        let fqdn_list: Vec<String> = app
            .str("fqdn")
            .unwrap_or_default()
            .split(',')
            .map(domain_host_without_port)
            .filter(|d| !d.is_empty())
            .collect();
        if !fqdn_list.is_empty() {
            domains.push(json!({
                "resource_type": "application",
                "resource_uuid": app.uuid,
                "resource_name": app.raw.get("name").cloned().unwrap_or(Value::Null),
                "domains": fqdn_list,
            }));
        }
    }

    mcp_success(
        ctx,
        "get_server_domains",
        respond(
            ctx,
            json!({
                "server_uuid": server.uuid,
                "domains": domains,
            }),
            Vec::new(),
            None,
        ),
        ctx_resource_uuid(uuid),
    )
    .await
}

pub(crate) async fn get_server_resources(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "get_server_resources").await {
        return err;
    }

    let uuid = match required_non_empty_str(args, "uuid", "uuid argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "get_server_resources", msg, Map::new()).await,
    };

    let Ok(Some(server)) = servers::find(&ctx.state.db, ctx.auth.team_id, uuid).await else {
        return mcp_error(
            ctx,
            "get_server_resources",
            &format!("Server [{uuid}] not found."),
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    let raw_resources = crate::routes::destinations::defined_resources(&ctx.state, server.id)
        .await
        .unwrap_or_default();
    let resources: Vec<Value> = raw_resources
        .into_iter()
        .map(|r| scrub_sensitive(r, &[]))
        .collect();

    mcp_success(
        ctx,
        "get_server_resources",
        respond(
            ctx,
            json!({
                "server_uuid": server.uuid,
                "resources": resources,
            }),
            Vec::new(),
            None,
        ),
        ctx_resource_uuid(uuid),
    )
    .await
}

pub(crate) fn get_server_metrics_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "server_uuid": {"type": "string", "description": "Server UUID."},
            "minutes": {
                "type": "integer",
                "description": "How many minutes of history to return (default 60, max 43200 = 30 days).",
            },
        },
        "required": ["server_uuid"],
    })
}

pub(crate) async fn get_server_metrics(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "get_server_metrics").await {
        return err;
    }

    let err_msg = "server_uuid argument is required.";
    let uuid = match required_non_empty_str(args, "server_uuid", err_msg) {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "get_server_metrics", msg, Map::new()).await,
    };

    let minutes: i64 = match args.get("minutes") {
        None => 60,
        Some(v) => match parse_strict_int(Some(v)) {
            Some(m) if m >= 1 => m.min(43_200),
            _ => {
                return mcp_error(
                    ctx,
                    "get_server_metrics",
                    "minutes must be a positive integer.",
                    Map::new(),
                )
                .await;
            }
        },
    };

    let Ok(Some(server)) = servers::find(&ctx.state.db, ctx.auth.team_id, uuid).await else {
        return mcp_error(
            ctx,
            "get_server_metrics",
            &format!("Server [{uuid}] not found."),
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    let metrics_enabled = server
        .settings
        .as_ref()
        .and_then(|st| st.get("is_metrics_enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !metrics_enabled {
        return mcp_error(
            ctx,
            "get_server_metrics",
            "Metrics are not enabled for this server. Enable Sentinel metrics in the server settings first.",
            ctx_resource_uuid(uuid),
        )
        .await;
    }

    let data = crate::ui_fleet_metrics::mcp_server_metrics(&ctx.state, &server, minutes).await;
    let mut audit_ctx = ctx_resource_uuid(uuid);
    audit_ctx.insert("minutes".into(), json!(minutes));
    mcp_success(
        ctx,
        "get_server_metrics",
        respond(ctx, data, Vec::new(), None),
        audit_ctx,
    )
    .await
}

pub(crate) fn list_destinations_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "server_uuid": {"type": "string", "description": "Optional server UUID filter."},
            "page": {"type": "integer", "description": "Page number (default 1)."},
            "per_page": {"type": "integer", "description": "Items per page (default 50, max 100)."},
        }
    })
}

pub(crate) async fn list_destinations(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_destinations").await {
        return err;
    }

    let server_uuid = match optional_non_empty_str(
        args,
        "server_uuid",
        false,
        "server_uuid must be a non-empty string.",
    ) {
        Ok(s) => s,
        Err(msg) => return mcp_error(ctx, "list_destinations", msg, Map::new()).await,
    };

    let rows = if let Some(suuid) = server_uuid {
        let Ok(Some(server)) = servers::find(&ctx.state.db, ctx.auth.team_id, suuid).await else {
            return mcp_error(
                ctx,
                "list_destinations",
                &format!("Server [{suuid}] not found."),
                ctx_resource_uuid(suuid),
            )
            .await;
        };
        destinations::list_for_server(&ctx.state.db, server.id)
            .await
            .unwrap_or_default()
    } else {
        destinations::list_for_team(&ctx.state.db, ctx.auth.team_id)
            .await
            .unwrap_or_default()
    };

    let p_args = pagination_args(args, DEFAULT_PER_PAGE, MAX_PER_PAGE);
    let total = rows.len();
    let page: Vec<Value> = rows
        .into_iter()
        .skip(p_args.offset)
        .take(p_args.per_page)
        .map(|d| {
            json!({
                "uuid": d.uuid,
                "name": d.name,
                "network": d.network,
                "type": d.kind.as_str(),
                "server_uuid": d.server_uuid,
            })
        })
        .collect();

    let mut extra = Map::new();
    if let Some(suuid) = server_uuid {
        extra.insert("server_uuid".into(), Value::String(suuid.to_owned()));
    }
    let meta = pagination_meta("list_destinations", &p_args, total, extra);
    mcp_success(
        ctx,
        "list_destinations",
        respond(ctx, Value::Array(page), Vec::new(), Some(meta)),
        Map::new(),
    )
    .await
}

pub(crate) async fn get_destination(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "get_destination").await {
        return err;
    }

    let uuid = match required_non_empty_str(args, "uuid", "uuid argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "get_destination", msg, Map::new()).await,
    };

    let Ok(Some(dest)) = destinations::find_in_team(&ctx.state.db, ctx.auth.team_id, uuid).await
    else {
        return mcp_error(
            ctx,
            "get_destination",
            &format!("Destination [{uuid}] not found."),
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    mcp_success(
        ctx,
        "get_destination",
        respond(ctx, dest.transform(), Vec::new(), None),
        ctx_resource_uuid(uuid),
    )
    .await
}

pub(crate) fn pagination_only_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "page": {"type": "integer", "description": "Page number (default 1)."},
            "per_page": {"type": "integer", "description": "Items per page (default 50, max 100)."},
        }
    })
}

pub(crate) async fn list_projects(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_projects").await {
        return err;
    }

    let p_args = pagination_args(args, DEFAULT_PER_PAGE, MAX_PER_PAGE);
    let mut rows = projects::list(&ctx.state.db, ctx.auth.team_id)
        .await
        .unwrap_or_default();
    rows.sort_by(|a, b| {
        a.get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .cmp(b.get("name").and_then(Value::as_str).unwrap_or(""))
    });
    let total = rows.len();
    let page: Vec<Value> = rows
        .into_iter()
        .skip(p_args.offset)
        .take(p_args.per_page)
        .map(|p| {
            json!({
                "uuid": p.get("uuid").cloned().unwrap_or(Value::Null),
                "name": p.get("name").cloned().unwrap_or(Value::Null),
                "description": p.get("description").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    let meta = pagination_meta("list_projects", &p_args, total, Map::new());
    mcp_success(
        ctx,
        "list_projects",
        respond(ctx, Value::Array(page), Vec::new(), Some(meta)),
        Map::new(),
    )
    .await
}

pub(crate) async fn get_project(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "get_project").await {
        return err;
    }

    let uuid = match required_non_empty_str(args, "uuid", "uuid argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "get_project", msg, Map::new()).await,
    };

    let Ok(Some(project)) = projects::find(&ctx.state.db, ctx.auth.team_id, uuid).await else {
        return mcp_error(
            ctx,
            "get_project",
            &format!("Project [{uuid}] not found."),
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    let mut envs = projects::environment_briefs(&ctx.state.db, project.id)
        .await
        .unwrap_or_default();
    envs.sort_by(|a, b| {
        a.get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .cmp(b.get("name").and_then(Value::as_str).unwrap_or(""))
    });
    let env_summaries: Vec<Value> = envs
        .iter()
        .map(|e| {
            json!({
                "uuid": e.get("uuid").cloned().unwrap_or(Value::Null),
                "name": e.get("name").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();

    let apps = applications::list_for_team(&ctx.state.db, ctx.auth.team_id)
        .await
        .unwrap_or_default();
    let svcs = services::list_for_team(&ctx.state.db, ctx.auth.team_id)
        .await
        .unwrap_or_default();
    let dbs = databases::list_for_team(&ctx.state.db, ctx.auth.team_id)
        .await
        .unwrap_or_default();

    let app_count = apps
        .iter()
        .filter(|a| a.project.get("id").and_then(Value::as_i64) == Some(project.id))
        .count();
    let svc_count = svcs
        .iter()
        .filter(|s| s.project.get("id").and_then(Value::as_i64) == Some(project.id))
        .count();
    let db_count = dbs
        .iter()
        .filter(|d| d.project.get("id").and_then(Value::as_i64) == Some(project.id))
        .count();

    let data = scrub_sensitive(
        json!({
            "uuid": project.uuid,
            "name": project.name,
            "description": project.description,
            "environments": env_summaries,
            "counts": {
                "applications": app_count,
                "services": svc_count,
                "databases": db_count,
            },
        }),
        &[],
    );
    mcp_success(
        ctx,
        "get_project",
        respond(ctx, data, actions_for_project(uuid), None),
        ctx_resource_uuid(uuid),
    )
    .await
}

pub(crate) fn get_environment_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "project_uuid": {"type": "string", "description": "Project UUID."},
            "environment_name_or_uuid": {"type": "string", "description": "Environment name or UUID."},
            "sample_per_type": {
                "type": "integer",
                "description": "Max resources per type in the sample (default 50, max 100). Use list_* tools for full inventory.",
            },
        },
        "required": ["project_uuid", "environment_name_or_uuid"],
    })
}

pub(crate) async fn get_environment(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "get_environment").await {
        return err;
    }

    let p_err = "project_uuid argument is required.";
    let project_uuid = match required_non_empty_str(args, "project_uuid", p_err) {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "get_environment", msg, Map::new()).await,
    };
    let e_err = "environment_name_or_uuid argument is required.";
    let env_key = match required_non_empty_str(args, "environment_name_or_uuid", e_err) {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "get_environment", msg, Map::new()).await,
    };

    let Ok(Some(project)) = projects::find(&ctx.state.db, ctx.auth.team_id, project_uuid).await
    else {
        return mcp_error(
            ctx,
            "get_environment",
            &format!("Project [{project_uuid}] not found."),
            ctx_resource_uuid(project_uuid),
        )
        .await;
    };

    let Ok(Some(env)) = projects::find_environment(&ctx.state.db, project.id, env_key).await else {
        return mcp_error(
            ctx,
            "get_environment",
            &format!("Environment [{env_key}] not found."),
            ctx_resource_uuid(env_key),
        )
        .await;
    };

    let sample_per_type = usize::try_from(
        parse_int(args.get("sample_per_type"))
            .unwrap_or(DEFAULT_PER_PAGE as i64)
            .clamp(1, MAX_PER_PAGE as i64),
    )
    .unwrap_or(DEFAULT_PER_PAGE);

    let mut apps = applications::list_for_environment(&ctx.state.db, env.id)
        .await
        .unwrap_or_default();
    apps.sort_by(|a, b| {
        a.str("name")
            .unwrap_or("")
            .cmp(b.str("name").unwrap_or(""))
            .then_with(|| a.id.cmp(&b.id))
    });
    let app_count = apps.len();
    let app_items: Vec<Value> = apps
        .into_iter()
        .take(sample_per_type)
        .map(|app| {
            json!({
                "uuid": app.uuid,
                "name": app.raw.get("name").cloned().unwrap_or(Value::Null),
                "status": app.raw.get("status").cloned().unwrap_or(Value::Null),
                "fqdn": app.raw.get("fqdn").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();

    let mut svcs = services::list_for_team(&ctx.state.db, ctx.auth.team_id)
        .await
        .unwrap_or_default();
    svcs.retain(|s| s.int("environment_id") == Some(env.id));
    svcs.sort_by(|a, b| {
        a.str("name")
            .unwrap_or("")
            .cmp(b.str("name").unwrap_or(""))
            .then_with(|| a.id.cmp(&b.id))
    });
    let svc_count = svcs.len();
    let mut svc_items = Vec::new();
    for svc in svcs.into_iter().take(sample_per_type) {
        let status = service_status_of(&ctx.state, &svc).await.ok().flatten();
        svc_items.push(json!({
            "uuid": svc.uuid,
            "name": svc.raw.get("name").cloned().unwrap_or(Value::Null),
            "status": status,
        }));
    }

    let mut dbs = databases::list_for_team(&ctx.state.db, ctx.auth.team_id)
        .await
        .unwrap_or_default();
    dbs.retain(|d| d.int("environment_id") == Some(env.id));
    dbs.sort_by(|a, b| {
        a.str("name")
            .unwrap_or("")
            .to_ascii_lowercase()
            .cmp(&b.str("name").unwrap_or("").to_ascii_lowercase())
    });
    let db_count = dbs.len();
    let db_items: Vec<Value> = dbs
        .into_iter()
        .take(sample_per_type)
        .map(|db| {
            json!({
                "uuid": db.uuid,
                "name": db.raw.get("name").cloned().unwrap_or(Value::Null),
                "status": db.raw.get("status").cloned().unwrap_or(Value::Null),
                "type": db.kind.type_name(),
            })
        })
        .collect();

    let trunc_apps = app_count > sample_per_type;
    let trunc_svcs = svc_count > sample_per_type;
    let trunc_dbs = db_count > sample_per_type;
    let mut next_tools: Vec<Value> = Vec::new();
    if trunc_apps {
        next_tools.push(json!({
            "tool": "list_applications",
            "args": {"environment_uuid": env.uuid},
            "hint": "Full application list for this environment",
        }));
    }
    if trunc_svcs {
        next_tools.push(json!({
            "tool": "list_services",
            "args": {"environment_uuid": env.uuid},
            "hint": "Full service list for this environment",
        }));
    }
    if trunc_dbs {
        next_tools.push(json!({
            "tool": "list_databases",
            "args": {"environment_uuid": env.uuid},
            "hint": "Full database list for this environment",
        }));
    }

    let data = scrub_sensitive(
        json!({
            "uuid": env.uuid,
            "name": env.name,
            "project": {
                "uuid": project.uuid,
                "name": project.name,
            },
            "sample_per_type": sample_per_type,
            "counts": {
                "applications": app_count,
                "services": svc_count,
                "databases": db_count,
            },
            "truncated": {
                "applications": trunc_apps,
                "services": trunc_svcs,
                "databases": trunc_dbs,
            },
            "applications": app_items,
            "services": svc_items,
            "databases": db_items,
            "next_tools": next_tools,
        }),
        &[],
    );
    mcp_success(
        ctx,
        "get_environment",
        respond(ctx, data, Vec::new(), None),
        ctx_resource_uuid(&env.uuid),
    )
    .await
}

pub(crate) fn list_resources_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "type": {"type": "string", "description": "Optional filter: application, service, or database."},
            "project_uuid": {"type": "string", "description": "Optional project UUID filter."},
            "tag": {"type": "string", "description": "Optional tag name filter."},
            "page": {"type": "integer", "description": "Page number (default 1)."},
            "per_page": {"type": "integer", "description": "Items per page (default 50, max 100)."},
        }
    })
}

async fn tagged_ids(ctx: &McpCtx, morph: &str, tag_name: &str) -> HashSet<i64> {
    let ids: Vec<i64> = sqlx::query_scalar(
        "SELECT tg.taggable_id FROM taggables tg \
         JOIN tags t ON t.id = tg.tag_id \
         WHERE tg.taggable_type = $1 AND t.name = $2",
    )
    .bind(morph)
    .bind(tag_name)
    .fetch_all(ctx.state.db.pool())
    .await
    .unwrap_or_default();
    ids.into_iter().collect()
}

pub(crate) async fn list_resources(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_resources").await {
        return err;
    }

    let type_filter = match args.get("type") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if matches!(s.as_str(), "application" | "service" | "database") => {
            Some(s.as_str())
        }
        Some(_) => {
            return mcp_error(
                ctx,
                "list_resources",
                "type must be one of: application, service, database.",
                Map::new(),
            )
            .await;
        }
    };
    let project_uuid = match optional_non_empty_str(
        args,
        "project_uuid",
        false,
        "project_uuid must be a non-empty string.",
    ) {
        Ok(p) => p,
        Err(msg) => return mcp_error(ctx, "list_resources", msg, Map::new()).await,
    };
    let tag_name = match optional_non_empty_str(
        args,
        "tag",
        true,
        "tag argument must be a non-empty string.",
    ) {
        Ok(t) => t,
        Err(msg) => return mcp_error(ctx, "list_resources", msg, Map::new()).await,
    };

    let p_args = pagination_args(args, DEFAULT_PER_PAGE, MAX_PER_PAGE);
    let team_id = ctx.auth.team_id;
    let mut items: Vec<(String, Value)> = Vec::new();

    if type_filter.is_none() || type_filter == Some("application") {
        let allowed_ids = match tag_name {
            Some(t) => Some(tagged_ids(ctx, applications::MORPH, t).await),
            None => None,
        };
        let apps = applications::list_for_team(&ctx.state.db, team_id)
            .await
            .unwrap_or_default();
        for app in apps {
            if let Some(pu) = project_uuid
                && app.project.get("uuid").and_then(Value::as_str) != Some(pu)
            {
                continue;
            }
            if let Some(ref ids) = allowed_ids
                && !ids.contains(&app.id)
            {
                continue;
            }
            let name = app.str("name").unwrap_or_default().to_owned();
            items.push((
                name,
                json!({
                    "uuid": app.uuid,
                    "name": app.raw.get("name").cloned().unwrap_or(Value::Null),
                    "type": "application",
                    "status": app.raw.get("status").cloned().unwrap_or(Value::Null),
                    "project_uuid": app.project.get("uuid").cloned().unwrap_or(Value::Null),
                    "project_name": app.project.get("name").cloned().unwrap_or(Value::Null),
                }),
            ));
        }
    }

    if type_filter.is_none() || type_filter == Some("service") {
        let allowed_ids = match tag_name {
            Some(t) => Some(tagged_ids(ctx, services::MORPH, t).await),
            None => None,
        };
        let svcs = services::list_for_team(&ctx.state.db, team_id)
            .await
            .unwrap_or_default();
        for svc in svcs {
            if let Some(pu) = project_uuid
                && svc.project.get("uuid").and_then(Value::as_str) != Some(pu)
            {
                continue;
            }
            if let Some(ref ids) = allowed_ids
                && !ids.contains(&svc.id)
            {
                continue;
            }
            let status = service_status_of(&ctx.state, &svc).await.ok().flatten();
            let name = svc.str("name").unwrap_or_default().to_owned();
            items.push((
                name,
                json!({
                    "uuid": svc.uuid,
                    "name": svc.raw.get("name").cloned().unwrap_or(Value::Null),
                    "type": "service",
                    "status": status,
                    "project_uuid": svc.project.get("uuid").cloned().unwrap_or(Value::Null),
                    "project_name": svc.project.get("name").cloned().unwrap_or(Value::Null),
                }),
            ));
        }
    }

    if type_filter.is_none() || type_filter == Some("database") {
        let dbs = databases::list_for_team(&ctx.state.db, team_id)
            .await
            .unwrap_or_default();
        let mut tag_cache: std::collections::HashMap<&'static str, HashSet<i64>> =
            std::collections::HashMap::new();
        for db in dbs {
            if let Some(pu) = project_uuid
                && db.project.get("uuid").and_then(Value::as_str) != Some(pu)
            {
                continue;
            }
            if let Some(t) = tag_name {
                let morph = db.kind.morph();
                if !tag_cache.contains_key(morph) {
                    tag_cache.insert(morph, tagged_ids(ctx, morph, t).await);
                }
                if !tag_cache.get(morph).is_some_and(|s| s.contains(&db.id)) {
                    continue;
                }
            }
            let name = db.str("name").unwrap_or_default().to_owned();
            items.push((
                name,
                json!({
                    "uuid": db.uuid,
                    "name": db.raw.get("name").cloned().unwrap_or(Value::Null),
                    "type": db.kind.type_name(),
                    "status": db.raw.get("status").cloned().unwrap_or(Value::Null),
                    "project_uuid": db.project.get("uuid").cloned().unwrap_or(Value::Null),
                    "project_name": db.project.get("name").cloned().unwrap_or(Value::Null),
                }),
            ));
        }
    }

    items.sort_by(|a, b| a.0.cmp(&b.0));
    let total = items.len();
    let page: Vec<Value> = items
        .into_iter()
        .skip(p_args.offset)
        .take(p_args.per_page)
        .map(|(_, v)| v)
        .collect();

    let mut extra = Map::new();
    if let Some(t) = type_filter {
        extra.insert("type".into(), Value::String(t.to_owned()));
    }
    if let Some(pu) = project_uuid {
        extra.insert("project_uuid".into(), Value::String(pu.to_owned()));
    }
    if let Some(tn) = tag_name {
        extra.insert("tag".into(), Value::String(tn.to_owned()));
    }
    let meta = pagination_meta("list_resources", &p_args, total, extra);
    mcp_success(
        ctx,
        "list_resources",
        respond(ctx, Value::Array(page), Vec::new(), Some(meta)),
        Map::new(),
    )
    .await
}
