//! Coolify MCP server (`/mcp`, Streamable HTTP / JSON-RPC 2.0).
//!
//! Port of `routes/ai.php`, `App\Mcp\Servers\CoolifyServer`, its middleware
//! stack (`EnsureMcpEnabled`, `ApiIpAllowed`, `auth:sanctum`, `api.token.team`,
//! `EnsureTeamMcpEnabled`), all 83 tools, 2 resources, and 2 prompts.

pub(crate) mod resources_prompts;
pub(crate) mod response;
pub(crate) mod rest_bridge;
pub(crate) mod rest_tools;
pub(crate) mod tools_apps;
pub(crate) mod tools_data;
pub(crate) mod tools_discovery;
pub(crate) mod tools_infra;
pub(crate) mod tools_ops;

use std::convert::Infallible;
use std::net::SocketAddr;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde_json::{Map, Value, json};

use crate::audit::Meta;
use crate::auth::{
    AuthCtx, EXCEEDS_ACCESS_MESSAGE, audit_token_exceeds_access, audit_unauthenticated,
    authenticate, bearer,
};
use crate::ip::api_ip_allowed;
use crate::mcp::response::{ToolOutcome, token_can};
use crate::mcp::rest_bridge::ToolAnnotations;
use crate::mcp::rest_tools::find_rest_tool;
use crate::response::ApiError;
use crate::state::AppState;

const SERVER_NAME: &str = "Coolify";
const SERVER_VERSION: &str = "0.3.0";
const DEFAULT_PROTOCOL_VERSION: &str = "2025-11-25";
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];
const DEFAULT_PAGINATION_LENGTH: usize = 100;
const MAX_PAGINATION_LENGTH: usize = 100;

const INSTRUCTIONS: &str = "\
Coolify MCP for the authenticated team token. Every tool enforces team ownership.

Start here (prefer these before deep get_*):
1. coolify_help — tools this token can use, plus step-by-step recipes (topic=deploy_app_from_git, add_database_to_app, ...).
2. get_infrastructure_overview — counts + health_hints.
3. search_resources — fuzzy name/UUID/domain when type is unknown.
4. list_unhealthy_resources sample_only=true — cheap \"what's broken?\" sample + counts.

Then: list_*/get_* for details. Debug is DB-first:
- list_deployments → get_deployment(include_log_summary=true)
- list_env_keys / list_shared_env_keys (names only, never values)
- get_logs only if status is running; on failure use reason + next_tools (do not loop)
- get_vulnerabilities — image vulnerability scan results (list for the team, resource for one app/service/database); manage_image_scanning turns scanning on or off

Lifecycle (requires token ability **deploy**):
- control (start|stop|restart; stop needs confirm=true)
- deploy, cancel_deployment, rollback_application

Changes (requires token ability **write**, or **delete** for delete actions): manage_* and create_* tools. They run the same REST API routes, with the same validation and permissions. Destructive actions need confirm=true: ask the user first.

Prompts: troubleshoot_application, explain_failed_deploy.
Resources: coolify://overview, coolify://application/{uuid}.

Responses: `{ data, _actions?, _pagination? }`. Private keys, storage secrets, tokens, passwords, and webhook URLs are never returned. Env values only with get_env_values (read:sensitive). Full deploy logs are never returned; optional log summaries are best-effort redacted only.";

/// `CoolifyServer::TEAM_LEVEL_TOOLS`: hidden from tokens/members limited to
/// selected projects, environments, or resources.
const TEAM_LEVEL_TOOLS: &[&str] = &[
    "get_current_team",
    "list_team_members",
    "list_servers",
    "get_server",
    "get_server_domains",
    "get_server_resources",
    "get_server_metrics",
    "list_destinations",
    "get_destination",
    "list_tags",
    "list_github_apps",
    "list_github_repositories",
    "list_github_branches",
    "list_audit_events",
    "manage_tags",
    "manage_server",
    "manage_proxy",
    "manage_image_scanning",
    "manage_cloudflare_tunnel",
    "docker_cleanup",
    "manage_destination",
    "manage_registry",
    "manage_private_key",
    "manage_s3_storage",
    "manage_git_source",
    "manage_integration_tokens",
    "cloud_provider",
    "manage_notifications",
];

/// Exact 83-tool list matching `CoolifyServer::TOOLS` order.
const ALL_TOOLS: &[&str] = &[
    "coolify_help",
    "get_infrastructure_overview",
    "search_resources",
    "list_unhealthy_resources",
    "get_current_team",
    "list_team_members",
    "list_servers",
    "get_server",
    "get_server_domains",
    "get_server_resources",
    "list_destinations",
    "get_destination",
    "list_projects",
    "get_project",
    "get_environment",
    "list_resources",
    "list_applications",
    "get_application",
    "list_application_previews",
    "list_databases",
    "get_database",
    "list_database_backups",
    "list_backup_executions",
    "list_services",
    "get_service",
    "list_service_applications",
    "get_service_application",
    "list_service_databases",
    "get_service_database",
    "list_deployments",
    "get_deployment",
    "get_logs",
    "list_env_keys",
    "list_shared_env_keys",
    "list_storages",
    "list_resource_tags",
    "list_scheduled_tasks",
    "list_scheduled_task_executions",
    "list_tags",
    "list_github_apps",
    "list_github_repositories",
    "list_github_branches",
    "control",
    "deploy",
    "cancel_deployment",
    "manage_project",
    "create_database",
    "manage_database",
    "get_database_import",
    "list_service_templates",
    "create_service",
    "manage_service",
    "manage_env",
    "manage_shared_env",
    "get_env_values",
    "create_application",
    "manage_application",
    "manage_preview",
    "get_application_preview",
    "rollback_application",
    "list_rollback_images",
    "manage_scheduled_task",
    "manage_backup",
    "manage_storage",
    "manage_tags",
    "manage_dns",
    "manage_secret_manager",
    "manage_server",
    "manage_proxy",
    "manage_cloudflare_tunnel",
    "docker_cleanup",
    "manage_destination",
    "manage_registry",
    "manage_private_key",
    "manage_s3_storage",
    "manage_git_source",
    "manage_integration_tokens",
    "cloud_provider",
    "manage_notifications",
    "list_audit_events",
    "get_server_metrics",
    "get_vulnerabilities",
    "manage_image_scanning",
];

/// Authenticated per-request MCP execution context.
#[derive(Debug, Clone)]
pub(crate) struct McpCtx {
    pub state: AppState,
    rest: Router,
    pub auth: AuthCtx,
    pub meta: Meta,
    pub bearer: Option<String>,
    pub headers: HeaderMap,
    pub peer: Option<SocketAddr>,
    pub has_github_apps: bool,
}

/// Summary of one visible tool for `coolify_help`.
#[derive(Debug, Clone)]
pub(crate) struct VisibleToolMeta {
    pub name: &'static str,
    pub description: &'static str,
    pub read_only: bool,
    pub actions: Option<Vec<&'static str>>,
}

struct CustomToolMeta {
    description: &'static str,
    annotations: ToolAnnotations,
    schema: Value,
}

fn custom_tool_meta(name: &str) -> Option<CustomToolMeta> {
    let empty = || json!({"type": "object", "properties": {}});
    let m = match name {
        "coolify_help" => CustomToolMeta {
            description: "Start here. Lists the Coolify MCP tools this token can use and step-by-step recipes for multi-step tasks. Optional: topic (recipe name) or search (filter tools).",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_discovery::coolify_help_schema(),
        },
        "get_infrastructure_overview" => CustomToolMeta {
            description: "High-level overview of the authenticated team: Coolify version, servers, projects with resource counts, open deployments, and SQL-based health_hints counts. Start here or with coolify_help / search_resources.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: empty(),
        },
        "search_resources" => CustomToolMeta {
            description: "Fuzzy search across team-owned applications, services, databases, servers, and projects by name, UUID, or domain. Use when the resource type is unknown.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_discovery::search_resources_schema(),
        },
        "list_unhealthy_resources" => CustomToolMeta {
            description: "List team resources that look unhealthy or down. Prefer sample_only=true first (cheap sample + counts). Apps/DBs use SQL filters; services need a lightweight status scan. Full mode paginates without hydrating the full unhealthy set. Default per_page 20.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_discovery::list_unhealthy_resources_schema(),
        },
        "get_current_team" => CustomToolMeta {
            description: "Get the team associated with the authenticated API token.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: empty(),
        },
        "list_team_members" => CustomToolMeta {
            description: "List members of the team associated with the authenticated API token.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_discovery::list_team_members_schema(),
        },
        "list_servers" => CustomToolMeta {
            description: "List servers visible to the authenticated team token. Optional reachable filter (true/false).",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_infra::list_servers_schema(),
        },
        "get_server" => CustomToolMeta {
            description: "Get full details for a single server by UUID.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_infra::uuid_required_schema("Server UUID."),
        },
        "get_server_domains" => CustomToolMeta {
            description: "List domains hosted on a server owned by the authenticated team.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_infra::uuid_required_schema("Server UUID."),
        },
        "get_server_resources" => CustomToolMeta {
            description: "List resources defined on a server owned by the authenticated team.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_infra::uuid_required_schema("Server UUID."),
        },
        "get_server_metrics" => CustomToolMeta {
            description: "Get current and recent Sentinel metrics (CPU %, memory bytes, root disk %, load, network bytes/s) for one server of the authenticated team. Metrics must be enabled on the server. Requires read ability.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_infra::get_server_metrics_schema(),
        },
        "list_destinations" => CustomToolMeta {
            description: "List Docker destinations for the authenticated team. Optional server_uuid filter.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_infra::list_destinations_schema(),
        },
        "get_destination" => CustomToolMeta {
            description: "Get a Docker destination by UUID for the authenticated team.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_infra::uuid_required_schema("Destination UUID."),
        },
        "list_projects" => CustomToolMeta {
            description: "List projects owned by the authenticated team. Returns summary (uuid, name, description).",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_infra::pagination_only_schema(),
        },
        "get_project" => CustomToolMeta {
            description: "Get a project by UUID for the authenticated team, including environments and resource counts.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_infra::uuid_required_schema("Project UUID."),
        },
        "get_environment" => CustomToolMeta {
            description: "Get an environment by name or UUID within a team-owned project, with capped resource summaries and counts. Use list_applications / list_services / list_databases with environment_uuid for full inventory.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_infra::get_environment_schema(),
        },
        "list_resources" => CustomToolMeta {
            description: "List all resources (applications, services, databases) owned by the authenticated team. Optional filters: type, project_uuid, tag.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_infra::list_resources_schema(),
        },
        "list_applications" => CustomToolMeta {
            description: "List applications owned by the authenticated team. Filters: tag, project_uuid, environment_uuid, server_uuid, status, name.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_apps::list_applications_schema(),
        },
        "get_application" => CustomToolMeta {
            description: "Get full details for a single application by UUID. Commands and custom configuration (build, start, deployment, and healthcheck commands, docker run options, nginx configuration) need read:sensitive.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_infra::uuid_required_schema("Application UUID."),
        },
        "list_application_previews" => CustomToolMeta {
            description: "List pull-request preview deployments for an application owned by the authenticated team.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_apps::list_application_previews_schema(),
        },
        "list_databases" => CustomToolMeta {
            description: "List standalone databases owned by the authenticated team. Filters: project_uuid, environment_uuid, server_uuid, status, name.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_data::list_databases_schema(),
        },
        "get_database" => CustomToolMeta {
            description: "Get full details for a standalone database by UUID. Detects type across postgresql, mysql, mariadb, mongodb, redis, keydb, dragonfly, clickhouse, sqlite. Custom configuration (database config file, docker run options) needs read:sensitive.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_infra::uuid_required_schema("Database UUID."),
        },
        "list_database_backups" => CustomToolMeta {
            description: "List backup schedules for a standalone database owned by the authenticated team.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_infra::uuid_required_schema("Database UUID."),
        },
        "list_backup_executions" => CustomToolMeta {
            description: "List backup executions for a scheduled database backup owned by the authenticated team. Execution messages require read:sensitive and are best-effort redacted.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_data::list_backup_executions_schema(),
        },
        "list_services" => CustomToolMeta {
            description: "List services (multi-container stacks) owned by the authenticated team. Filters: project_uuid, environment_uuid, server_uuid, status, name.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_data::list_services_schema(),
        },
        "get_service" => CustomToolMeta {
            description: "Get full details for a single service (multi-container stack) by UUID. The compose files (docker_compose_raw, docker_compose) need read:sensitive.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_infra::uuid_required_schema("Service UUID."),
        },
        "list_service_applications" => CustomToolMeta {
            description: "List application components of a service stack owned by the authenticated team.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_infra::uuid_required_schema("Service UUID."),
        },
        "get_service_application" => CustomToolMeta {
            description: "Get a service application component by UUID, scoped to the authenticated team.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_data::service_child_schema("Service application UUID."),
        },
        "list_service_databases" => CustomToolMeta {
            description: "List database components of a service stack owned by the authenticated team.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_infra::uuid_required_schema("Service UUID."),
        },
        "get_service_database" => CustomToolMeta {
            description: "Get a service database component by UUID, scoped to the authenticated team.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_data::service_child_schema("Service database UUID."),
        },
        "list_service_templates" => CustomToolMeta {
            description: "List the one-click service templates that create_service accepts as type (name, slogan, category, tags, documentation, port). Never returns the Compose content. Optional search over name, slogan, category and tags. Requires read ability.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_data::list_service_templates_schema(),
        },
        "list_deployments" => CustomToolMeta {
            description: "List deployments for the authenticated team. Without application_uuid, returns in_progress/queued deployments. With application_uuid, returns that app's deployment history (paginated). Build logs are never included.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_apps::list_deployments_schema(),
        },
        "get_deployment" => CustomToolMeta {
            description: "Get deployment details by deployment UUID for the authenticated team. Optional include_log_summary requires read:sensitive and returns a capped, best-effort-redacted tail of build output (default off). Full logs and configuration snapshots are never returned; residual secrets in free-form log text may remain.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_apps::get_deployment_schema(),
        },
        "get_logs" => CustomToolMeta {
            description: "Fetch recent container logs for an application, database, service, or service child. Requires read:sensitive ability. Output is best-effort redacted (not a guarantee). Multi-container services require resource=service_application|service_database. Requires a running container on a reachable server. On failure returns structured reason + next_tools (DB-only follow-ups). Default 100 lines, max 500.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_ops::get_logs_schema(),
        },
        "list_env_keys" => CustomToolMeta {
            description: "List environment variable key names (never values) for an application, database, or service owned by the authenticated team.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_ops::resource_uuid_schema("application | database | service"),
        },
        "list_shared_env_keys" => CustomToolMeta {
            description: "List shared environment variable key names (never values) for a project or environment owned by the authenticated team. Scope: project | environment.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_ops::list_shared_env_keys_schema(),
        },
        "list_storages" => CustomToolMeta {
            description: "List persistent and file storage mounts for an application, database, or service owned by the authenticated team. File contents are never returned.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_ops::resource_uuid_schema("application | database | service"),
        },
        "list_resource_tags" => CustomToolMeta {
            description: "List tags attached to an application, database, or service owned by the authenticated team.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_ops::resource_uuid_schema("application | database | service"),
        },
        "list_scheduled_tasks" => CustomToolMeta {
            description: "List scheduled tasks for an application or service owned by the authenticated team. Task command bodies require read:sensitive; without it only metadata is returned.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_ops::resource_uuid_schema("application | service"),
        },
        "list_scheduled_task_executions" => CustomToolMeta {
            description: "List recent executions for a scheduled task on an application or service owned by the authenticated team. Execution messages require read:sensitive and are best-effort redacted.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_ops::list_scheduled_task_executions_schema(),
        },
        "list_tags" => CustomToolMeta {
            description: "List tags owned by the authenticated team.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_infra::pagination_only_schema(),
        },
        "list_github_apps" => CustomToolMeta {
            description: "List GitHub apps available to the authenticated team (team-owned or system-wide). Secrets are never returned.",
            annotations: ToolAnnotations::READ_ONLY,
            schema: tools_infra::pagination_only_schema(),
        },
        "list_github_repositories" => CustomToolMeta {
            description: "List repositories via a team GitHub app (calls GitHub API). Prefer list_github_apps first. Soft-registered only when a GitHub app exists.",
            annotations: ToolAnnotations::READ_ONLY_OPEN,
            schema: tools_apps::list_github_repositories_schema(),
        },
        "list_github_branches" => CustomToolMeta {
            description: "List branches for a repository via a team GitHub app (calls GitHub API). Soft-registered only when a GitHub app exists.",
            annotations: ToolAnnotations::READ_ONLY_OPEN,
            schema: tools_apps::list_github_branches_schema(),
        },
        "control" => CustomToolMeta {
            description: "Start, stop, or restart an application, database, service, or a single service application or service database (service_uuid + uuid) owned by the authenticated team. Requires deploy ability. Stop requires confirm=true.",
            annotations: ToolAnnotations::MUTATING,
            schema: tools_ops::control_schema(),
        },
        "deploy" => CustomToolMeta {
            description: "Queue a deployment for a team-owned application by UUID, or deploy every resource of the authenticated team that has a tag (tag + confirm=true). Give exactly one of uuid or tag. Requires deploy ability. Optional force rebuild, pull_request_id for previews (uuid only), and cancel_previous to cancel older queued or building deployments.",
            annotations: ToolAnnotations::MUTATING,
            schema: tools_ops::deploy_schema(),
        },
        "cancel_deployment" => CustomToolMeta {
            description: "Cancel a queued or in-progress deployment by deployment UUID for the authenticated team. Requires deploy ability.",
            annotations: ToolAnnotations::MUTATING_IDEMPOTENT,
            schema: tools_infra::uuid_required_schema("Deployment UUID."),
        },
        _ => return None,
    };
    Some(m)
}

/// Whether `name` is visible to the current authenticated actor & token.
pub(crate) fn tool_visible(ctx: &McpCtx, name: &str) -> bool {
    if !ALL_TOOLS.contains(&name) {
        return false;
    }
    if !ctx.auth.covers_whole_team() && TEAM_LEVEL_TOOLS.contains(&name) {
        return false;
    }
    if let Some(spec) = find_rest_tool(name) {
        return spec.should_register(ctx);
    }
    match name {
        "list_github_repositories" | "list_github_branches" => ctx.has_github_apps,
        "get_logs" => token_can(&ctx.auth, "read:sensitive"),
        "control" | "deploy" | "cancel_deployment" => token_can(&ctx.auth, "deploy"),
        _ => true,
    }
}

/// Metadata for every tool visible to `ctx`, in `CoolifyServer::TOOLS` order.
pub(crate) fn visible_tools_metadata(ctx: &McpCtx) -> Vec<VisibleToolMeta> {
    let mut out = Vec::new();
    for &name in ALL_TOOLS {
        if !tool_visible(ctx, name) {
            continue;
        }
        if let Some(spec) = find_rest_tool(name) {
            let actions = spec
                .available_actions(ctx)
                .into_iter()
                .map(|a| a.name)
                .collect();
            out.push(VisibleToolMeta {
                name: spec.name,
                description: spec.description,
                read_only: spec.annotations.read_only,
                actions: Some(actions),
            });
        } else if let Some(meta) = custom_tool_meta(name) {
            out.push(VisibleToolMeta {
                name,
                description: meta.description,
                read_only: meta.annotations.read_only,
                actions: None,
            });
        }
    }
    out
}

/// Mirrors Laravel `Str::headline(class_basename($tool))` for Coolify MCP tool names.
fn headline_from_snake(name: &str) -> String {
    name.split('_')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(c) => format!("{}{}", c.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Validates `cursor` and `per_page` list parameters like `ListTools` / `ListResources` / `ListPrompts`.
fn parse_list_pagination(params: &Map<String, Value>) -> Result<(usize, Option<String>), String> {
    let cursor = match params.get("cursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err("The cursor field must be a string.".to_owned()),
    };
    let per_page = match params.get("per_page") {
        None | Some(Value::Null) => DEFAULT_PAGINATION_LENGTH,
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                if i < 1 {
                    return Err("The per page field must be at least 1.".to_owned());
                }
                usize::try_from(i)
                    .unwrap_or(MAX_PAGINATION_LENGTH)
                    .min(MAX_PAGINATION_LENGTH)
            } else if let Some(u) = n.as_u64() {
                if u < 1 {
                    return Err("The per page field must be at least 1.".to_owned());
                }
                usize::try_from(u)
                    .unwrap_or(MAX_PAGINATION_LENGTH)
                    .min(MAX_PAGINATION_LENGTH)
            } else {
                return Err("The per page field must be an integer.".to_owned());
            }
        }
        Some(_) => return Err("The per page field must be an integer.".to_owned()),
    };
    Ok((per_page, cursor))
}

/// Mirrors `Laravel\Mcp\Server\Pagination\CursorPaginator::getStartOffsetFromCursor`.
fn decode_cursor_offset(cursor: Option<&str>) -> usize {
    let Some(raw) = cursor else {
        return 0;
    };
    let Ok(bytes) = BASE64_STANDARD.decode(raw) else {
        return 0;
    };
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&bytes) else {
        return 0;
    };
    let offset = match map.get("offset") {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => 0,
    };
    usize::try_from(offset.max(0)).unwrap_or(0)
}

/// Mirrors `Laravel\Mcp\Server\Pagination\CursorPaginator::createCursor`.
fn encode_cursor_offset(offset: usize) -> String {
    let json = format!(r#"{{"offset":{offset}}}"#);
    BASE64_STANDARD.encode(json.as_bytes())
}

/// Mirrors `Laravel\Mcp\Server\Pagination\CursorPaginator::paginate`.
fn paginate_list(
    key: &str,
    items: Vec<Value>,
    params: &Map<String, Value>,
) -> Result<Value, String> {
    let (per_page, cursor) = parse_list_pagination(params)?;
    let start_offset = decode_cursor_offset(cursor.as_deref());
    let total = items.len();
    let page: Vec<Value> = items
        .into_iter()
        .skip(start_offset)
        .take(per_page)
        .collect();
    let next_offset = start_offset.saturating_add(per_page);
    let mut result = Map::new();
    result.insert(key.to_owned(), Value::Array(page));
    if total > next_offset {
        result.insert(
            "nextCursor".into(),
            Value::String(encode_cursor_offset(next_offset)),
        );
    }
    Ok(Value::Object(result))
}

fn tools_list_items(ctx: &McpCtx) -> Vec<Value> {
    let mut tools = Vec::new();
    for &name in ALL_TOOLS {
        if !tool_visible(ctx, name) {
            continue;
        }
        let title = headline_from_snake(name);
        if let Some(spec) = find_rest_tool(name) {
            tools.push(json!({
                "name": spec.name,
                "title": title,
                "description": spec.description,
                "inputSchema": spec.input_schema(ctx),
                "annotations": spec.annotations.to_json(&title),
            }));
        } else if let Some(meta) = custom_tool_meta(name) {
            tools.push(json!({
                "name": name,
                "title": title,
                "description": meta.description,
                "inputSchema": meta.schema,
                "annotations": meta.annotations.to_json(&title),
            }));
        }
    }
    tools
}

async fn dispatch_tool(ctx: &McpCtx, name: &str, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(spec) = find_rest_tool(name) {
        return spec.handle(ctx, args).await;
    }
    match name {
        "coolify_help" => tools_discovery::coolify_help(ctx, args).await,
        "get_infrastructure_overview" => {
            tools_discovery::get_infrastructure_overview(ctx, args).await
        }
        "search_resources" => tools_discovery::search_resources(ctx, args).await,
        "list_unhealthy_resources" => tools_discovery::list_unhealthy_resources(ctx, args).await,
        "get_current_team" => tools_discovery::get_current_team(ctx, args).await,
        "list_team_members" => tools_discovery::list_team_members(ctx, args).await,
        "list_servers" => tools_infra::list_servers(ctx, args).await,
        "get_server" => tools_infra::get_server(ctx, args).await,
        "get_server_domains" => tools_infra::get_server_domains(ctx, args).await,
        "get_server_resources" => tools_infra::get_server_resources(ctx, args).await,
        "get_server_metrics" => tools_infra::get_server_metrics(ctx, args).await,
        "list_destinations" => tools_infra::list_destinations(ctx, args).await,
        "get_destination" => tools_infra::get_destination(ctx, args).await,
        "list_projects" => tools_infra::list_projects(ctx, args).await,
        "get_project" => tools_infra::get_project(ctx, args).await,
        "get_environment" => tools_infra::get_environment(ctx, args).await,
        "list_resources" => tools_infra::list_resources(ctx, args).await,
        "list_applications" => tools_apps::list_applications(ctx, args).await,
        "get_application" => tools_apps::get_application(ctx, args).await,
        "list_application_previews" => tools_apps::list_application_previews(ctx, args).await,
        "list_deployments" => tools_apps::list_deployments(ctx, args).await,
        "get_deployment" => tools_apps::get_deployment(ctx, args).await,
        "list_tags" => tools_apps::list_tags(ctx, args).await,
        "list_github_apps" => tools_apps::list_github_apps(ctx, args).await,
        "list_github_repositories" => tools_apps::list_github_repositories(ctx, args).await,
        "list_github_branches" => tools_apps::list_github_branches(ctx, args).await,
        "list_databases" => tools_data::list_databases(ctx, args).await,
        "get_database" => tools_data::get_database(ctx, args).await,
        "list_database_backups" => tools_data::list_database_backups(ctx, args).await,
        "list_backup_executions" => tools_data::list_backup_executions(ctx, args).await,
        "list_services" => tools_data::list_services(ctx, args).await,
        "get_service" => tools_data::get_service(ctx, args).await,
        "list_service_applications" => tools_data::list_service_applications(ctx, args).await,
        "get_service_application" => tools_data::get_service_application(ctx, args).await,
        "list_service_databases" => tools_data::list_service_databases(ctx, args).await,
        "get_service_database" => tools_data::get_service_database(ctx, args).await,
        "list_service_templates" => tools_data::list_service_templates(ctx, args).await,
        "get_logs" => tools_ops::get_logs(ctx, args).await,
        "list_env_keys" => tools_ops::list_env_keys(ctx, args).await,
        "list_shared_env_keys" => tools_ops::list_shared_env_keys(ctx, args).await,
        "list_storages" => tools_ops::list_storages(ctx, args).await,
        "list_resource_tags" => tools_ops::list_resource_tags(ctx, args).await,
        "list_scheduled_tasks" => tools_ops::list_scheduled_tasks(ctx, args).await,
        "list_scheduled_task_executions" => {
            tools_ops::list_scheduled_task_executions(ctx, args).await
        }
        "control" => tools_ops::control(ctx, args).await,
        "deploy" => tools_ops::deploy(ctx, args).await,
        "cancel_deployment" => tools_ops::cancel_deployment(ctx, args).await,
        _ => ToolOutcome::error(format!("Tool [{name}] not found.")),
    }
}

fn jsonrpc_response(body: Value) -> Response {
    let text = serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_owned());
    let mut res = (StatusCode::OK, text).into_response();
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    res
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_err(id: Option<Value>, code: i32, message: impl Into<String>) -> Value {
    let mut map = Map::new();
    map.insert("jsonrpc".into(), Value::String("2.0".into()));
    if let Some(id_val) = id {
        map.insert("id".into(), id_val);
    }
    map.insert(
        "error".into(),
        json!({
            "code": code,
            "message": message.into(),
        }),
    );
    Value::Object(map)
}

fn is_valid_request_id(v: &Value) -> bool {
    v.is_string() || v.is_i64() || v.is_u64()
}

const KNOWN_METHODS: &[&str] = &[
    "initialize",
    "ping",
    "tools/list",
    "tools/call",
    "resources/list",
    "resources/templates/list",
    "resources/read",
    "prompts/list",
    "prompts/get",
    "completion/complete",
];

async fn handle_one_message(ctx: &McpCtx, msg: &Value) -> Option<Value> {
    let Some(obj) = msg.as_object() else {
        return Some(jsonrpc_err(
            None,
            -32600,
            "Invalid Request: The request must be a JSON object.",
        ));
    };

    // Mirrors `Server::handle`: presence of `id` selects `JsonRpcRequest` vs `JsonRpcNotification`.
    let Some(raw_id) = obj.get("id") else {
        if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Some(jsonrpc_err(
                None,
                -32600,
                "Invalid Request: Invalid JSON-RPC version. Must be \"2.0\".",
            ));
        }
        if !obj.get("method").is_some_and(Value::is_string) {
            return Some(jsonrpc_err(
                None,
                -32600,
                "Invalid Request: Invalid or missing \"method\". Must be a string.",
            ));
        }
        if let Some(params) = obj.get("params")
            && !params.is_object()
        {
            return Some(jsonrpc_err(
                None,
                -32602,
                "Invalid params: The [params] member must be an object.",
            ));
        }
        return None;
    };

    if !is_valid_request_id(raw_id) {
        return Some(jsonrpc_err(
            None,
            -32600,
            "Invalid Request: The [id] member must be a string, number.",
        ));
    }
    let id = raw_id.clone();

    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Some(jsonrpc_err(
            Some(id),
            -32600,
            "Invalid Request: The [jsonrpc] member must be exactly [2.0].",
        ));
    }
    let Some(method) = obj.get("method").and_then(Value::as_str) else {
        return Some(jsonrpc_err(
            Some(id),
            -32600,
            "Invalid Request: The [method] member is required and must be a string.",
        ));
    };

    let params = match obj.get("params") {
        None => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => {
            return Some(jsonrpc_err(
                Some(id),
                -32602,
                "Invalid params: The [params] member must be an object.",
            ));
        }
    };

    if !KNOWN_METHODS.contains(&method) {
        return Some(jsonrpc_err(
            Some(id),
            -32601,
            format!("The method [{method}] was not found."),
        ));
    }

    // Mirrors `Server::runMethodHandle` calling `JsonRpcRequest::toRequest` before method dispatch.
    let arguments = match params.get("arguments") {
        None => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => {
            return Some(jsonrpc_err(
                Some(id),
                -32602,
                "Invalid params: The [arguments] member must be an object.",
            ));
        }
    };

    let response = match method {
        "initialize" => {
            let client_ver = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .filter(|v| SUPPORTED_PROTOCOL_VERSIONS.contains(v))
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            jsonrpc_ok(
                id,
                json!({
                    "protocolVersion": client_ver,
                    "capabilities": {
                        "tools": {"listChanged": false},
                        "resources": {"listChanged": false},
                        "prompts": {"listChanged": false},
                    },
                    "serverInfo": {
                        "name": SERVER_NAME,
                        "version": SERVER_VERSION,
                    },
                    "instructions": INSTRUCTIONS,
                }),
            )
        }
        "ping" => jsonrpc_ok(id, json!({})),
        "tools/list" => match paginate_list("tools", tools_list_items(ctx), &params) {
            Ok(res) => jsonrpc_ok(id, res),
            Err(msg) => jsonrpc_err(Some(id), -32602, msg),
        },
        "tools/call" => {
            let name = match params.get("name") {
                None | Some(Value::Null) => {
                    return Some(jsonrpc_err(Some(id), -32602, "Missing [name] parameter."));
                }
                Some(Value::String(s)) => s.as_str(),
                Some(_) => {
                    return Some(jsonrpc_err(
                        Some(id),
                        -32602,
                        "The name field must be a string.",
                    ));
                }
            };
            if !tool_visible(ctx, name) {
                return Some(jsonrpc_err(
                    Some(id),
                    -32602,
                    format!("Tool [{name}] not found."),
                ));
            }
            let outcome = dispatch_tool(ctx, name, &arguments).await;
            jsonrpc_ok(
                id,
                json!({
                    "content": [{"type": "text", "text": outcome.text}],
                    "isError": outcome.is_error,
                }),
            )
        }
        "resources/list" => {
            match paginate_list(
                "resources",
                resources_prompts::resources_list_items(),
                &params,
            ) {
                Ok(res) => jsonrpc_ok(id, res),
                Err(msg) => jsonrpc_err(Some(id), -32602, msg),
            }
        }
        "resources/templates/list" => match paginate_list(
            "resourceTemplates",
            resources_prompts::resource_templates_list_items(),
            &params,
        ) {
            Ok(res) => jsonrpc_ok(id, res),
            Err(msg) => jsonrpc_err(Some(id), -32602, msg),
        },
        "resources/read" => {
            let uri = match params.get("uri") {
                None | Some(Value::Null) => {
                    return Some(jsonrpc_err(Some(id), -32602, "Missing [uri] parameter."));
                }
                Some(Value::String(s)) if s.is_empty() => {
                    return Some(jsonrpc_err(Some(id), -32602, "Missing [uri] parameter."));
                }
                Some(Value::String(s)) => s.as_str(),
                Some(_) => {
                    return Some(jsonrpc_err(
                        Some(id),
                        -32602,
                        "The uri field must be a string.",
                    ));
                }
            };
            match resources_prompts::read_resource(ctx, uri).await {
                Ok(res) => jsonrpc_ok(id, res),
                Err((code, msg)) => jsonrpc_err(Some(id), code, msg),
            }
        }
        "prompts/list" => {
            match paginate_list("prompts", resources_prompts::prompts_list_items(), &params) {
                Ok(res) => jsonrpc_ok(id, res),
                Err(msg) => jsonrpc_err(Some(id), -32602, msg),
            }
        }
        "prompts/get" => {
            let name = match params.get("name") {
                None | Some(Value::Null) => {
                    return Some(jsonrpc_err(Some(id), -32602, "Missing [name] parameter."));
                }
                Some(Value::String(s)) if s.is_empty() => {
                    return Some(jsonrpc_err(Some(id), -32602, "Missing [name] parameter."));
                }
                Some(Value::String(s)) => s.as_str(),
                Some(_) => {
                    return Some(jsonrpc_err(
                        Some(id),
                        -32602,
                        "The name field must be a string.",
                    ));
                }
            };
            match resources_prompts::get_prompt(name, &arguments) {
                Ok(res) => jsonrpc_ok(id, res),
                Err((code, msg)) => jsonrpc_err(Some(id), code, msg),
            }
        }
        "completion/complete" => jsonrpc_err(
            Some(id),
            -32601,
            "Server does not support completions capability.",
        ),
        _ => jsonrpc_err(
            Some(id),
            -32601,
            format!("The method [{method}] was not found."),
        ),
    };
    Some(response)
}

struct OptionalPeer(Option<SocketAddr>);

impl FromRequestParts<AppState> for OptionalPeer {
    type Rejection = Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        _state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        Ok(Self(
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|c| c.0),
        ))
    }
}

async fn handle_mcp(
    State(state): State<AppState>,
    axum::Extension(rest): axum::Extension<Router>,
    OptionalPeer(peer): OptionalPeer,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    // 1. `mcp.enabled` (`EnsureMcpEnabled`): instance-wide kill switch (404 when disabled).
    if !state
        .db
        .schema()
        .has_column("instance_settings", "is_mcp_server_enabled")
    {
        return ApiError::Abort(StatusCode::NOT_FOUND, "").into_response();
    }
    let instance_row = sqlx::query_as::<_, (Option<bool>, Option<String>)>(
        "SELECT is_mcp_server_enabled, allowed_ips FROM instance_settings WHERE id = 0",
    )
    .fetch_optional(state.db.pool())
    .await;
    let (mcp_enabled, allowed_ips) = match instance_row {
        Ok(Some((enabled, ips))) => (enabled.unwrap_or(false), ips),
        Ok(None) => (false, None),
        Err(_) => return ApiError::Internal.into_response(),
    };
    if !mcp_enabled {
        return ApiError::Abort(StatusCode::NOT_FOUND, "").into_response();
    }

    // 2. `api.ip.allowed` (`ApiIpAllowed`).
    let peer_addr = peer.unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 0)));
    let client = state.trusted_proxies.client_ip(peer_addr, &headers);
    if !api_ip_allowed(allowed_ips.as_deref(), client) {
        return ApiError::IpNotAllowed.into_response();
    }

    // 3. `auth:sanctum` + `api.token.team` (`EnsureTokenBelongsToCurrentTeamMember`).
    let auth = match authenticate(&state, &headers).await {
        Ok(ctx) => ctx,
        Err(ApiError::Unauthenticated) => {
            audit_unauthenticated(&state, client, &headers).await;
            return ApiError::Unauthenticated.into_response();
        }
        Err(ApiError::TokenExceedsAccess(auth_ctx)) => {
            audit_token_exceeds_access(&state, &auth_ctx, client, &headers).await;
            let req_id = serde_json::from_slice::<Value>(&body)
                .ok()
                .and_then(|v| v.get("id").cloned())
                .filter(is_valid_request_id);
            return jsonrpc_response(jsonrpc_err(req_id, -32003, EXCEEDS_ACCESS_MESSAGE));
        }
        Err(e) => return e.into_response(),
    };

    // 4. `mcp.team.enabled` (`EnsureTeamMcpEnabled`).
    let team_enabled: bool = if state
        .db
        .schema()
        .has_column("teams", "is_mcp_server_enabled")
    {
        match sqlx::query_scalar::<_, Option<bool>>(
            "SELECT is_mcp_server_enabled FROM teams WHERE id = $1",
        )
        .bind(auth.team_id)
        .fetch_optional(state.db.pool())
        .await
        {
            Ok(Some(Some(true))) => true,
            Ok(_) => false,
            Err(_) => return ApiError::Internal.into_response(),
        }
    } else {
        false
    };
    if !team_enabled {
        return ApiError::Message(
            StatusCode::FORBIDDEN,
            "MCP server is disabled for this team.",
        )
        .into_response();
    }

    let has_github_apps: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM github_apps)")
        .fetch_one(state.db.pool())
        .await
        .unwrap_or(false);

    let meta = Meta {
        ip: Some(client.to_string()),
        user_agent: Some(
            headers
                .get(header::USER_AGENT)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.chars().take(200).collect::<String>())
                .unwrap_or_default(),
        ),
    };
    let access = auth.access.clone();
    let ctx = McpCtx {
        state,
        rest,
        auth,
        meta,
        bearer: bearer(&headers),
        headers,
        peer,
        has_github_apps,
    };

    let parsed: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => {
            return jsonrpc_response(jsonrpc_err(
                None,
                -32700,
                "Parse error: Invalid JSON was received by the server.",
            ));
        }
    };

    coolify_db::access::scope(access, async move {
        match handle_one_message(&ctx, &parsed).await {
            Some(resp) => jsonrpc_response(resp),
            None => StatusCode::ACCEPTED.into_response(),
        }
    })
    .await
}

/// Mount `/mcp` with a reusable REST service, not a back-reference in `AppState`.
pub fn routes(rest: Router) -> Router<AppState> {
    Router::new()
        .route("/mcp", post(handle_mcp))
        .layer(axum::Extension(rest))
}
