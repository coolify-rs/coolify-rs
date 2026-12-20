//! Discovery, health, and team MCP tools:
//! `coolify_help`, `get_infrastructure_overview`, `search_resources`,
//! `list_unhealthy_resources`, `get_current_team`, `list_team_members`.

use std::collections::HashSet;

use coolify_db::{applications, databases, projects, servers, services, teams};
use serde_json::{Map, Value, json};

use crate::mcp::response::{
    DEFAULT_PER_PAGE, MAX_PER_PAGE, ToolOutcome, ensure_ability, is_not_healthy_running,
    looks_healthy, mcp_error, mcp_success, optional_non_empty_str, pagination_args,
    pagination_meta, parse_bool, parse_int, respond, scrub_sensitive,
};
use crate::mcp::{McpCtx, visible_tools_metadata};
use crate::routes::servers::ip_accessor;
use crate::routes::services::status_of as service_status_of;

struct RecipeStep {
    tool: &'static str,
    action: Option<&'static str>,
    note: &'static str,
}

struct Recipe {
    name: &'static str,
    description: &'static str,
    steps: &'static [RecipeStep],
}

const RECIPES: &[Recipe] = &[
    Recipe {
        name: "deploy_app_from_git",
        description: "Create and deploy an application from a Git repository",
        steps: &[
            RecipeStep {
                tool: "list_projects",
                action: None,
                note: "Find the project, or create one with manage_project action=create.",
            },
            RecipeStep {
                tool: "get_project",
                action: None,
                note: "Pick the environment (name or UUID).",
            },
            RecipeStep {
                tool: "list_servers",
                action: None,
                note: "Pick a reachable server_uuid.",
            },
            RecipeStep {
                tool: "list_destinations",
                action: None,
                note: "Needed only when the server has more than one destination.",
            },
            RecipeStep {
                tool: "list_github_apps",
                action: None,
                note: "Private repo: use a GitHub app, or a deploy key (manage_private_key).",
            },
            RecipeStep {
                tool: "create_application",
                action: Some("public"),
                note: "Or action=github_app / deploy_key. Set git_repository, git_branch, build_pack, ports_exposes.",
            },
            RecipeStep {
                tool: "manage_env",
                action: Some("bulk_update"),
                note: "Set environment variables (resource=application).",
            },
            RecipeStep {
                tool: "deploy",
                action: None,
                note: "Queue the first deployment.",
            },
            RecipeStep {
                tool: "get_deployment",
                action: None,
                note: "Follow the status; include_log_summary=true on failure.",
            },
        ],
    },
    Recipe {
        name: "add_database_to_app",
        description: "Create a database and connect an application to it",
        steps: &[
            RecipeStep {
                tool: "get_application",
                action: None,
                note: "Note the project, environment, and server of the app.",
            },
            RecipeStep {
                tool: "create_database",
                action: Some("postgresql"),
                note: "Use the same environment and server_uuid as the app.",
            },
            RecipeStep {
                tool: "control",
                action: None,
                note: "Start the database (resource=database, action=start).",
            },
            RecipeStep {
                tool: "get_env_values",
                action: None,
                note: "Read the internal connection URL (needs read:sensitive).",
            },
            RecipeStep {
                tool: "manage_env",
                action: Some("create"),
                note: "Add DATABASE_URL to the application.",
            },
            RecipeStep {
                tool: "deploy",
                action: None,
                note: "Redeploy the app so it gets the new variable.",
            },
        ],
    },
    Recipe {
        name: "deploy_service_from_template",
        description: "Deploy a one-click service",
        steps: &[
            RecipeStep {
                tool: "list_service_templates",
                action: None,
                note: "Find the template type (search=...).",
            },
            RecipeStep {
                tool: "create_service",
                action: Some("template"),
                note: "Set type, project, environment, server_uuid.",
            },
            RecipeStep {
                tool: "manage_service",
                action: Some("update_application"),
                note: "Set domains on the service application.",
            },
            RecipeStep {
                tool: "control",
                action: None,
                note: "Start it (resource=service, action=start).",
            },
        ],
    },
    Recipe {
        name: "add_server",
        description: "Connect a new server over SSH",
        steps: &[
            RecipeStep {
                tool: "manage_private_key",
                action: Some("create"),
                note: "Add the SSH private key (never returned again).",
            },
            RecipeStep {
                tool: "manage_server",
                action: Some("create"),
                note: "Set name, ip, port, user, private_key_uuid.",
            },
            RecipeStep {
                tool: "manage_server",
                action: Some("validate"),
                note: "Check the connection and install Docker if needed.",
            },
            RecipeStep {
                tool: "get_server",
                action: None,
                note: "Check that the server is reachable and usable.",
            },
            RecipeStep {
                tool: "manage_proxy",
                action: Some("get"),
                note: "Check the proxy.",
            },
        ],
    },
    Recipe {
        name: "debug_failed_deploy",
        description: "Find why a deployment failed",
        steps: &[
            RecipeStep {
                tool: "list_deployments",
                action: None,
                note: "application_uuid=... for the history.",
            },
            RecipeStep {
                tool: "get_deployment",
                action: None,
                note: "include_log_summary=true (needs read:sensitive).",
            },
            RecipeStep {
                tool: "list_env_keys",
                action: None,
                note: "Check for missing variables (names only).",
            },
            RecipeStep {
                tool: "get_logs",
                action: None,
                note: "Only if the container runs (needs read:sensitive).",
            },
            RecipeStep {
                tool: "deploy",
                action: None,
                note: "Redeploy after the fix; force=true to rebuild.",
            },
        ],
    },
    Recipe {
        name: "configure_dns",
        description: "Point the domains of an application or service to its server with Cloudflare DNS",
        steps: &[
            RecipeStep {
                tool: "manage_integration_tokens",
                action: Some("create"),
                note: "Add a Cloudflare token once (provider=cloudflare, capabilities=[dns]); the secret is never returned.",
            },
            RecipeStep {
                tool: "manage_dns",
                action: Some("status"),
                note: "Check the providers and records of each domain.",
            },
            RecipeStep {
                tool: "manage_dns",
                action: Some("create"),
                note: "Create the record for one hostname. On a conflict, ask the user before replace.",
            },
        ],
    },
    Recipe {
        name: "backup_database",
        description: "Back up a database to an S3, SFTP, FTPS, or WebDAV storage",
        steps: &[
            RecipeStep {
                tool: "manage_s3_storage",
                action: Some("create"),
                note: "Add the storage with its type (s3, sftp, ftps, webdav; bucket and region only for s3). The secret is never returned.",
            },
            RecipeStep {
                tool: "manage_s3_storage",
                action: Some("validate"),
                note: "Check the credentials.",
            },
            RecipeStep {
                tool: "manage_backup",
                action: Some("create"),
                note: "Set frequency, s3_storage_uuid, save_s3=true; backup_now=true runs it at once.",
            },
            RecipeStep {
                tool: "list_backup_executions",
                action: None,
                note: "Check the result.",
            },
        ],
    },
];

const START_HERE: &[&str] = &[
    "get_infrastructure_overview",
    "search_resources",
    "list_unhealthy_resources",
];

fn first_sentence_summary(desc: &str) -> String {
    let first = desc.split(". ").next().unwrap_or(desc);
    format!("{}.", first.trim_end_matches('.'))
}

fn truncate_summary(desc: &str) -> String {
    let mut s = first_sentence_summary(desc);
    if s.chars().count() > 140 {
        let cut: String = s.chars().take(140).collect();
        s = format!("{cut}...");
    }
    s
}

pub(crate) fn coolify_help_schema() -> Value {
    let recipe_names: Vec<&str> = RECIPES.iter().map(|r| r.name).collect();
    json!({
        "type": "object",
        "properties": {
            "topic": {
                "type": "string",
                "enum": recipe_names,
                "description": "Optional recipe: step-by-step guide for a multi-step task.",
            },
            "search": {
                "type": "string",
                "description": "Optional: only list tools whose name or summary contains this text.",
            }
        }
    })
}

pub(crate) async fn coolify_help(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "coolify_help").await {
        return err;
    }

    let mut tools = visible_tools_metadata(ctx);

    if let Some(topic_val) = args.get("topic")
        && !topic_val.is_null()
    {
        let recipe = topic_val
            .as_str()
            .and_then(|t| RECIPES.iter().find(|r| r.name == t));
        let Some(recipe) = recipe else {
            let names: Vec<&str> = RECIPES.iter().map(|r| r.name).collect();
            return mcp_error(
                ctx,
                "coolify_help",
                &format!("Unknown topic. Use: {}.", names.join(", ")),
                Map::new(),
            )
            .await;
        };
        let steps: Vec<Value> = recipe
            .steps
            .iter()
            .map(|step| {
                let available = tools.iter().find(|t| t.name == step.tool).is_some_and(|t| {
                    step.action
                        .is_none_or(|a| t.actions.as_ref().is_some_and(|acts| acts.contains(&a)))
                });
                let mut m = Map::new();
                m.insert("tool".into(), Value::String(step.tool.to_owned()));
                if let Some(action) = step.action {
                    m.insert("action".into(), Value::String(action.to_owned()));
                }
                m.insert("note".into(), Value::String(step.note.to_owned()));
                m.insert("available".into(), Value::Bool(available));
                Value::Object(m)
            })
            .collect();
        return mcp_success(
            ctx,
            "coolify_help",
            respond(
                ctx,
                json!({
                    "topic": recipe.name,
                    "description": recipe.description,
                    "steps": steps,
                    "notes": [
                        "Steps with available=false need more token abilities.",
                        "Ask the user before every action that needs confirm=true.",
                    ],
                }),
                Vec::new(),
                None,
            ),
            Map::new(),
        )
        .await;
    }

    let search = match optional_non_empty_str(
        args,
        "search",
        true,
        "search must be a non-empty string when provided.",
    ) {
        Ok(s) => s,
        Err(msg) => return mcp_error(ctx, "coolify_help", msg, Map::new()).await,
    };
    if let Some(needle) = search {
        let needle = needle.trim().to_ascii_lowercase();
        tools.retain(|t| {
            let summary = first_sentence_summary(t.description).to_ascii_lowercase();
            t.name.contains(&needle) || summary.contains(&needle)
        });
    }

    let start_here: Vec<&str> = START_HERE
        .iter()
        .copied()
        .filter(|name| tools.iter().any(|t| t.name == *name))
        .collect();
    let mut read_tools = Map::new();
    let mut change_tools = Map::new();
    for t in &tools {
        let summary = Value::String(truncate_summary(t.description));
        if t.read_only {
            read_tools.insert(t.name.to_owned(), summary);
        } else {
            change_tools.insert(t.name.to_owned(), summary);
        }
    }
    let mut recipes_map = Map::new();
    for r in RECIPES {
        recipes_map.insert(r.name.to_owned(), Value::String(r.description.to_owned()));
    }

    mcp_success(
        ctx,
        "coolify_help",
        respond(
            ctx,
            json!({
                "start_here": start_here,
                "read_tools": Value::Object(read_tools),
                "change_tools": Value::Object(change_tools),
                "recipes": Value::Object(recipes_map),
                "workflow": [
                    "Resolve a UUID with search_resources or list_*, then get_* for details.",
                    "Debug with list_deployments / get_deployment before get_logs.",
                    "Change tools use the same validation and permissions as the REST API.",
                    "Ask the user before every action that needs confirm=true.",
                    "Call coolify_help with topic=<recipe> for step-by-step guides.",
                ],
            }),
            Vec::new(),
            None,
        ),
        Map::new(),
    )
    .await
}

pub(crate) async fn get_infrastructure_overview(
    ctx: &McpCtx,
    _args: &Map<String, Value>,
) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "get_infrastructure_overview").await {
        return err;
    }

    let team_id = ctx.auth.team_id;
    let visible_servers = if ctx.auth.covers_whole_team() {
        match servers::list(&ctx.state.db, team_id).await {
            Ok(s) => s,
            Err(_) => {
                return mcp_error(
                    ctx,
                    "get_infrastructure_overview",
                    "Failed to load servers.",
                    Map::new(),
                )
                .await;
            }
        }
    } else {
        Vec::new()
    };

    let mut unreachable_servers = 0usize;
    let server_summaries: Vec<Value> = visible_servers
        .iter()
        .map(|s| {
            let reachable = s
                .settings
                .as_ref()
                .and_then(|st| st.get("is_reachable"))
                .cloned();
            if reachable.as_ref().and_then(Value::as_bool) == Some(false) {
                unreachable_servers += 1;
            }
            let usable = s
                .settings
                .as_ref()
                .and_then(|st| st.get("is_usable"))
                .cloned()
                .unwrap_or(Value::Null);
            let ip = s
                .record
                .get("ip")
                .and_then(Value::as_str)
                .map(ip_accessor)
                .map_or(Value::Null, Value::String);
            json!({
                "uuid": s.uuid,
                "name": s.record.get("name").cloned().unwrap_or(Value::Null),
                "ip": ip,
                "is_reachable": reachable.unwrap_or(Value::Null),
                "is_usable": usable,
            })
        })
        .collect();

    let Ok(project_rows) = projects::list(&ctx.state.db, team_id).await else {
        return mcp_error(
            ctx,
            "get_infrastructure_overview",
            "Failed to load projects.",
            Map::new(),
        )
        .await;
    };
    let Ok(apps) = applications::list_for_team(&ctx.state.db, team_id).await else {
        return mcp_error(
            ctx,
            "get_infrastructure_overview",
            "Failed to load applications.",
            Map::new(),
        )
        .await;
    };
    let Ok(svcs) = services::list_for_team(&ctx.state.db, team_id).await else {
        return mcp_error(
            ctx,
            "get_infrastructure_overview",
            "Failed to load services.",
            Map::new(),
        )
        .await;
    };
    let Ok(dbs) = databases::list_for_team(&ctx.state.db, team_id).await else {
        return mcp_error(
            ctx,
            "get_infrastructure_overview",
            "Failed to load databases.",
            Map::new(),
        )
        .await;
    };

    let mut total_apps = 0usize;
    let mut total_svcs = 0usize;
    let mut total_dbs = 0usize;
    let mut project_summaries = Vec::with_capacity(project_rows.len());
    for p in &project_rows {
        let pid = p.get("id").and_then(Value::as_i64).unwrap_or(-1);
        let ac = apps
            .iter()
            .filter(|a| a.project.get("id").and_then(Value::as_i64) == Some(pid))
            .count();
        let sc = svcs
            .iter()
            .filter(|s| s.project.get("id").and_then(Value::as_i64) == Some(pid))
            .count();
        let dc = dbs
            .iter()
            .filter(|d| d.project.get("id").and_then(Value::as_i64) == Some(pid))
            .count();
        total_apps += ac;
        total_svcs += sc;
        total_dbs += dc;
        project_summaries.push(json!({
            "uuid": p.get("uuid").cloned().unwrap_or(Value::Null),
            "name": p.get("name").cloned().unwrap_or(Value::Null),
            "counts": {
                "applications": ac,
                "services": sc,
                "databases": dc,
            },
        }));
    }

    let app_id_strings: Vec<String> = apps.iter().map(|a| a.id.to_string()).collect();
    let open_deployments: i64 = if app_id_strings.is_empty() {
        0
    } else {
        sqlx::query_scalar(
            "SELECT count(*) FROM application_deployment_queues \
             WHERE application_id = ANY($1) AND status IN ('in_progress', 'queued')",
        )
        .bind(&app_id_strings)
        .fetch_one(ctx.state.db.pool())
        .await
        .unwrap_or(0)
    };

    let non_running_apps = apps
        .iter()
        .filter(|a| is_not_healthy_running(a.str("status")))
        .count();

    let mut non_running_services = 0usize;
    for s in &svcs {
        let status = service_status_of(&ctx.state, s).await.ok().flatten();
        if !looks_healthy(status.as_deref()) {
            non_running_services += 1;
        }
    }

    let non_running_dbs = dbs
        .iter()
        .filter(|d| is_not_healthy_running(d.str("status")))
        .count();

    mcp_success(
        ctx,
        "get_infrastructure_overview",
        respond(
            ctx,
            json!({
                "coolify_version": ctx.state.version,
                "servers": server_summaries,
                "projects": project_summaries,
                "counts": {
                    "servers": server_summaries.len(),
                    "projects": project_summaries.len(),
                    "applications": total_apps,
                    "services": total_svcs,
                    "databases": total_dbs,
                    "open_deployments": open_deployments,
                },
                "health_hints": {
                    "unreachable_servers": unreachable_servers,
                    "applications_not_running": non_running_apps,
                    "services_not_running": non_running_services,
                    "databases_not_running": non_running_dbs,
                    "next": {
                        "tool": "list_unhealthy_resources",
                        "args": {"sample_only": true},
                        "hint": "Sample unhealthy resources + full counts",
                    },
                },
            }),
            Vec::new(),
            None,
        ),
        Map::new(),
    )
    .await
}

pub(crate) fn search_resources_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "query": {
                "type": "string",
                "description": "Search string (name, UUID, domain, IP, git repo).",
            },
            "types": {
                "type": "string",
                "description": "Optional comma-separated types: application,service,database,server,project.",
            },
            "limit": {
                "type": "integer",
                "description": "Max results (default 25, max 50).",
            },
        },
        "required": ["query"],
    })
}

pub(crate) async fn search_resources(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "search_resources").await {
        return err;
    }

    let query = match args.get("query").and_then(Value::as_str) {
        Some(s) if !s.trim().is_empty() => s.trim(),
        _ => {
            return mcp_error(
                ctx,
                "search_resources",
                "query argument is required.",
                Map::new(),
            )
            .await;
        }
    };

    let limit =
        usize::try_from(parse_int(args.get("limit")).unwrap_or(25).clamp(1, 50)).unwrap_or(25);
    let allowed = ["application", "service", "database", "server", "project"];
    let types_list: Vec<&str> = match args.get("types") {
        None | Some(Value::Null) => allowed.to_vec(),
        Some(Value::String(s)) => {
            let list: Vec<&str> = s
                .split(',')
                .map(str::trim)
                .filter(|t| allowed.contains(t))
                .collect();
            if list.is_empty() {
                return mcp_error(
                    ctx,
                    "search_resources",
                    "types must include application, service, database, server, and/or project.",
                    Map::new(),
                )
                .await;
            }
            list
        }
        Some(Value::Array(arr)) => {
            let list: Vec<&str> = arr
                .iter()
                .filter_map(Value::as_str)
                .filter(|t| allowed.contains(t))
                .collect();
            if list.is_empty() {
                return mcp_error(
                    ctx,
                    "search_resources",
                    "types must include application, service, database, server, and/or project.",
                    Map::new(),
                )
                .await;
            }
            list
        }
        Some(_) => {
            return mcp_error(
                ctx,
                "search_resources",
                "types must be a comma-separated string or omitted.",
                Map::new(),
            )
            .await;
        }
    };

    let team_id = ctx.auth.team_id;
    let needle_lc = query.to_ascii_lowercase();
    let contains_ci =
        |s: Option<&str>| s.is_some_and(|v| v.to_ascii_lowercase().contains(&needle_lc));

    let mut results: Vec<Value> = Vec::new();

    if types_list.contains(&"project")
        && let Ok(rows) = projects::list(&ctx.state.db, team_id).await
    {
        for p in rows
            .into_iter()
            .filter(|p| {
                contains_ci(p.get("name").and_then(Value::as_str))
                    || p.get("uuid").and_then(Value::as_str) == Some(query)
                    || contains_ci(p.get("description").and_then(Value::as_str))
            })
            .take(limit)
        {
            results.push(json!({
                "type": "project",
                "uuid": p.get("uuid").cloned().unwrap_or(Value::Null),
                "name": p.get("name").cloned().unwrap_or(Value::Null),
                "match": "name_or_uuid",
            }));
        }
    }

    if types_list.contains(&"server")
        && ctx.auth.covers_whole_team()
        && let Ok(rows) = servers::list(&ctx.state.db, team_id).await
    {
        for s in rows
            .into_iter()
            .filter(|s| {
                contains_ci(s.record.get("name").and_then(Value::as_str))
                    || s.uuid == query
                    || contains_ci(s.record.get("ip").and_then(Value::as_str))
            })
            .take(limit)
        {
            let ip = s
                .record
                .get("ip")
                .and_then(Value::as_str)
                .map(ip_accessor)
                .map_or(Value::Null, Value::String);
            results.push(json!({
                "type": "server",
                "uuid": s.uuid,
                "name": s.record.get("name").cloned().unwrap_or(Value::Null),
                "ip": ip,
                "match": "name_ip_or_uuid",
            }));
        }
    }

    if types_list.contains(&"application")
        && let Ok(rows) = applications::list_for_team(&ctx.state.db, team_id).await
    {
        for app in rows
            .into_iter()
            .filter(|a| {
                contains_ci(a.str("name"))
                    || a.uuid == query
                    || contains_ci(a.str("fqdn"))
                    || contains_ci(a.str("git_repository"))
            })
            .take(limit)
        {
            results.push(json!({
                "type": "application",
                "uuid": app.uuid,
                "name": app.raw.get("name").cloned().unwrap_or(Value::Null),
                "status": app.raw.get("status").cloned().unwrap_or(Value::Null),
                "fqdn": app.raw.get("fqdn").cloned().unwrap_or(Value::Null),
                "project_uuid": app.project.get("uuid").cloned().unwrap_or(Value::Null),
                "project_name": app.project.get("name").cloned().unwrap_or(Value::Null),
                "match": "name_domain_repo_or_uuid",
            }));
        }
    }

    if types_list.contains(&"service")
        && let Ok(rows) = services::list_for_team(&ctx.state.db, team_id).await
    {
        for svc in rows
            .into_iter()
            .filter(|s| contains_ci(s.str("name")) || s.uuid == query)
            .take(limit)
        {
            let status = service_status_of(&ctx.state, &svc).await.ok().flatten();
            results.push(json!({
                "type": "service",
                "uuid": svc.uuid,
                "name": svc.raw.get("name").cloned().unwrap_or(Value::Null),
                "status": status,
                "project_uuid": svc.project.get("uuid").cloned().unwrap_or(Value::Null),
                "project_name": svc.project.get("name").cloned().unwrap_or(Value::Null),
                "match": "name_or_uuid",
            }));
        }
    }

    if types_list.contains(&"database")
        && let Ok(rows) = databases::list_for_team(&ctx.state.db, team_id).await
    {
        for db in rows
            .into_iter()
            .filter(|d| contains_ci(d.str("name")) || d.uuid == query)
            .take(limit)
        {
            results.push(json!({
                "type": db.kind.type_name(),
                "resource_kind": "database",
                "uuid": db.uuid,
                "name": db.raw.get("name").cloned().unwrap_or(Value::Null),
                "status": db.raw.get("status").cloned().unwrap_or(Value::Null),
                "project_uuid": db.project.get("uuid").cloned().unwrap_or(Value::Null),
                "project_name": db.project.get("name").cloned().unwrap_or(Value::Null),
                "match": "name_or_uuid",
            }));
        }
    }

    results.sort_by_key(|item| {
        let exact = item
            .get("uuid")
            .and_then(Value::as_str)
            .is_some_and(|u| u.eq_ignore_ascii_case(query))
            || item
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.eq_ignore_ascii_case(query));
        if exact { 0u8 } else { 1u8 }
    });
    results.truncate(limit);
    let count = results.len();

    mcp_success(
        ctx,
        "search_resources",
        respond(
            ctx,
            json!({
                "query": query,
                "results": results,
                "count": count,
            }),
            Vec::new(),
            None,
        ),
        Map::new(),
    )
    .await
}

pub(crate) fn list_unhealthy_resources_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "sample_only": {
                "type": "boolean",
                "description": "If true, return only a small sample per type plus full summary counts (cheaper). Prefer this first.",
            },
            "sample_per_type": {
                "type": "integer",
                "description": "Sample size per type when sample_only=true (default 5, max 20).",
            },
            "page": {
                "type": "integer",
                "description": "Page number (default 1).",
            },
            "per_page": {
                "type": "integer",
                "description": "Items per page (default 20, max 100).",
            },
        }
    })
}

pub(crate) async fn list_unhealthy_resources(
    ctx: &McpCtx,
    args: &Map<String, Value>,
) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_unhealthy_resources").await {
        return err;
    }

    let sample_only = parse_bool(args.get("sample_only"));
    let raw_sample = parse_int(args.get("sample_per_type"))
        .unwrap_or(5)
        .clamp(1, 20);
    let sample_per_type = usize::try_from(raw_sample).unwrap_or(5);
    let p_args = pagination_args(args, 20, MAX_PER_PAGE);
    let team_id = ctx.auth.team_id;

    // 1) Servers
    let mut unhealthy_servers: Vec<Value> = if ctx.auth.covers_whole_team() {
        let mut rows = servers::list_by_name(&ctx.state.db, team_id)
            .await
            .unwrap_or_default();
        rows.sort_by(|a, b| {
            let na = a.record.get("name").and_then(Value::as_str).unwrap_or("");
            let nb = b.record.get("name").and_then(Value::as_str).unwrap_or("");
            na.cmp(nb).then_with(|| a.id.cmp(&b.id))
        });
        rows.into_iter()
            .filter_map(|s| {
                let st = s.settings.as_ref()?;
                let reachable = st
                    .get("is_reachable")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let usable = st
                    .get("is_usable")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if reachable && usable {
                    return None;
                }
                Some(json!({
                    "type": "server",
                    "uuid": s.uuid,
                    "name": s.record.get("name").cloned().unwrap_or(Value::Null),
                    "status": if reachable { "unreachable_or_unusable" } else { "unreachable" },
                    "is_reachable": reachable,
                    "is_usable": usable,
                    "reason": if !reachable { "server_unreachable" } else { "server_not_usable" },
                }))
            })
            .collect()
    } else {
        Vec::new()
    };

    // 2) Applications
    let mut app_rows = applications::list_for_team(&ctx.state.db, team_id)
        .await
        .unwrap_or_default();
    app_rows.retain(|a| is_not_healthy_running(a.str("status")));
    app_rows.sort_by(|a, b| {
        a.str("name")
            .unwrap_or("")
            .cmp(b.str("name").unwrap_or(""))
            .then_with(|| a.id.cmp(&b.id))
    });
    let unhealthy_apps: Vec<Value> = app_rows
        .into_iter()
        .map(|app| {
            json!({
                "type": "application",
                "uuid": app.uuid,
                "name": app.raw.get("name").cloned().unwrap_or(Value::Null),
                "status": app.raw.get("status").cloned().unwrap_or(Value::Null),
                "project_uuid": app.project.get("uuid").cloned().unwrap_or(Value::Null),
                "project_name": app.project.get("name").cloned().unwrap_or(Value::Null),
                "reason": "status_not_running",
            })
        })
        .collect();

    // 3) Services
    let mut svc_rows = services::list_for_team(&ctx.state.db, team_id)
        .await
        .unwrap_or_default();
    svc_rows.sort_by(|a, b| {
        a.str("name")
            .unwrap_or("")
            .cmp(b.str("name").unwrap_or(""))
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut unhealthy_services: Vec<Value> = Vec::new();
    for svc in svc_rows {
        let status = service_status_of(&ctx.state, &svc).await.ok().flatten();
        if !looks_healthy(status.as_deref()) {
            unhealthy_services.push(json!({
                "type": "service",
                "uuid": svc.uuid,
                "name": svc.raw.get("name").cloned().unwrap_or(Value::Null),
                "status": status,
                "project_uuid": svc.project.get("uuid").cloned().unwrap_or(Value::Null),
                "project_name": svc.project.get("name").cloned().unwrap_or(Value::Null),
                "reason": "status_not_running",
            }));
        }
    }

    // 4) Standalone databases sorted alphabetically by type_name, then name, then id
    let mut db_rows = databases::list_for_team(&ctx.state.db, team_id)
        .await
        .unwrap_or_default();
    db_rows.retain(|d| is_not_healthy_running(d.str("status")));
    db_rows.sort_by(|a, b| {
        a.kind
            .type_name()
            .cmp(b.kind.type_name())
            .then_with(|| a.str("name").unwrap_or("").cmp(b.str("name").unwrap_or("")))
            .then_with(|| a.id.cmp(&b.id))
    });
    let unhealthy_dbs: Vec<Value> = db_rows
        .into_iter()
        .map(|db| {
            json!({
                "type": db.kind.type_name(),
                "resource_kind": "database",
                "uuid": db.uuid,
                "name": db.raw.get("name").cloned().unwrap_or(Value::Null),
                "status": db.raw.get("status").cloned().unwrap_or(Value::Null),
                "project_uuid": db.project.get("uuid").cloned().unwrap_or(Value::Null),
                "project_name": db.project.get("name").cloned().unwrap_or(Value::Null),
                "reason": "status_not_running",
            })
        })
        .collect();

    let total = unhealthy_servers.len()
        + unhealthy_apps.len()
        + unhealthy_services.len()
        + unhealthy_dbs.len();
    let summary = json!({
        "total": total,
        "servers": unhealthy_servers.len(),
        "applications": unhealthy_apps.len(),
        "services": unhealthy_services.len(),
        "databases": unhealthy_dbs.len(),
    });

    if sample_only {
        let mut seen_db = HashSet::new();
        let db_samples: Vec<Value> = unhealthy_dbs
            .into_iter()
            .filter(|d| {
                d.get("uuid")
                    .and_then(Value::as_str)
                    .is_some_and(|u| seen_db.insert(u.to_owned()))
            })
            .take(sample_per_type)
            .collect();
        unhealthy_servers.truncate(sample_per_type);
        let app_samples: Vec<Value> = unhealthy_apps.into_iter().take(sample_per_type).collect();
        let svc_samples: Vec<Value> = unhealthy_services
            .into_iter()
            .take(sample_per_type)
            .collect();
        return mcp_success(
            ctx,
            "list_unhealthy_resources",
            respond(
                ctx,
                json!({
                    "sample_only": true,
                    "sample_per_type": sample_per_type,
                    "summary": summary,
                    "samples": {
                        "servers": unhealthy_servers,
                        "applications": app_samples,
                        "services": svc_samples,
                        "databases": db_samples,
                    },
                    "next": {
                        "tool": "list_unhealthy_resources",
                        "args": {"sample_only": false, "page": 1, "per_page": 20},
                        "hint": "Full paginated unhealthy list",
                    },
                }),
                Vec::new(),
                None,
            ),
            Map::new(),
        )
        .await;
    }

    // Global order: application, server, service, standalone-*
    let mut all = Vec::with_capacity(total);
    all.extend(unhealthy_apps);
    all.extend(unhealthy_servers);
    all.extend(unhealthy_services);
    all.extend(unhealthy_dbs);

    let page: Vec<Value> = all
        .into_iter()
        .skip(p_args.offset)
        .take(p_args.per_page)
        .collect();
    let mut extra = Map::new();
    extra.insert("sample_only".into(), Value::Bool(false));
    let meta = pagination_meta("list_unhealthy_resources", &p_args, total, extra);

    mcp_success(
        ctx,
        "list_unhealthy_resources",
        respond(
            ctx,
            json!({
                "unhealthy": page,
                "summary": summary,
            }),
            Vec::new(),
            Some(meta),
        ),
        Map::new(),
    )
    .await
}

pub(crate) async fn get_current_team(ctx: &McpCtx, _args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "get_current_team").await {
        return err;
    }

    let Ok(Some(team)) = teams::get(&ctx.state.db, ctx.auth.team_id).await else {
        return mcp_error(ctx, "get_current_team", "Team not found.", Map::new()).await;
    };
    let member_count: i64 = sqlx::query_scalar("SELECT count(*) FROM team_user WHERE team_id = $1")
        .bind(ctx.auth.team_id)
        .fetch_one(ctx.state.db.pool())
        .await
        .unwrap_or(0);

    let data = scrub_sensitive(
        json!({
            "name": team.get("name").cloned().unwrap_or(Value::Null),
            "description": team.get("description").cloned().unwrap_or(Value::Null),
            "personal_team": team.get("personal_team").and_then(Value::as_bool).unwrap_or(false),
            "member_count": member_count,
            "is_mcp_server_enabled": team
                .get("is_mcp_server_enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        }),
        &[],
    );
    mcp_success(
        ctx,
        "get_current_team",
        respond(ctx, data, Vec::new(), None),
        Map::new(),
    )
    .await
}

pub(crate) fn list_team_members_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "page": {"type": "integer", "description": "Page number (default 1)."},
            "per_page": {"type": "integer", "description": "Items per page (default 50, max 100)."},
        }
    })
}

pub(crate) async fn list_team_members(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_team_members").await {
        return err;
    }

    let Ok(Some(_)) = teams::get(&ctx.state.db, ctx.auth.team_id).await else {
        return mcp_error(ctx, "list_team_members", "Team not found.", Map::new()).await;
    };
    let p_args = pagination_args(args, DEFAULT_PER_PAGE, MAX_PER_PAGE);
    let mut rows = teams::member_rows(&ctx.state.db, ctx.auth.team_id)
        .await
        .unwrap_or_default();
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    let total = rows.len();
    let page: Vec<Value> = rows
        .into_iter()
        .skip(p_args.offset)
        .take(p_args.per_page)
        .map(|u| {
            scrub_sensitive(
                json!({
                    "name": u.name,
                    "email": u.email,
                    "role": u.role,
                }),
                &[],
            )
        })
        .collect();
    let meta = pagination_meta("list_team_members", &p_args, total, Map::new());
    mcp_success(
        ctx,
        "list_team_members",
        respond(ctx, Value::Array(page), Vec::new(), Some(meta)),
        Map::new(),
    )
    .await
}
