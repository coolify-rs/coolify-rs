//! MCP resources (`InfrastructureOverviewResource`, `ApplicationResource`) and
//! prompts (`TroubleshootApplication`, `ExplainFailedDeploy`).

use coolify_db::{applications, databases, projects, servers, services};
use serde_json::{Map, Value, json};

use crate::mcp::McpCtx;
use crate::mcp::response::{ToolOutcome, ensure_ability, scrub_sensitive};

/// `resources/list` static resource items.
pub(crate) fn resources_list_items() -> Vec<Value> {
    vec![json!({
        "name": "coolify-overview",
        "title": "Infrastructure Overview Resource",
        "description": "Team infrastructure overview JSON for the authenticated Coolify token.",
        "mimeType": "application/json",
        "uri": "coolify://overview",
    })]
}

/// `resources/templates/list` URI template items.
pub(crate) fn resource_templates_list_items() -> Vec<Value> {
    vec![json!({
        "name": "coolify-application",
        "title": "Application Resource",
        "description": "Application summary JSON for a team-owned application UUID (coolify://application/{uuid}).",
        "mimeType": "application/json",
        "uriTemplate": "coolify://application/{uuid}",
    })]
}

/// Result of `resources/read`: either JSON-RPC `result` or `(code, message)`.
pub(crate) async fn read_resource(ctx: &McpCtx, uri: &str) -> Result<Value, (i32, String)> {
    if uri == "coolify://overview" {
        return read_overview(ctx, uri).await;
    }
    if let Some(uuid) = uri.strip_prefix("coolify://application/")
        && !uuid.is_empty()
        && !uuid.contains('/')
    {
        return read_application(ctx, uri, uuid).await;
    }
    Err((-32602, format!("Resource [{uri}] not found.")))
}

async fn read_overview(ctx: &McpCtx, uri: &str) -> Result<Value, (i32, String)> {
    if let Some(ToolOutcome { text, .. }) = ensure_ability(ctx, "read", "coolify-overview").await {
        return Err((-32603, text));
    }

    let team_id = ctx.auth.team_id;
    let visible_servers = if ctx.auth.covers_whole_team() {
        servers::list(&ctx.state.db, team_id)
            .await
            .map_err(|_| (-32603, "Failed to load servers.".to_owned()))?
    } else {
        Vec::new()
    };

    let server_summaries: Vec<Value> = visible_servers
        .iter()
        .map(|s| {
            let ip = s
                .record
                .get("ip")
                .and_then(Value::as_str)
                .map(crate::routes::servers::ip_accessor)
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

    let project_rows = projects::list(&ctx.state.db, team_id)
        .await
        .map_err(|_| (-32603, "Failed to load projects.".to_owned()))?;
    let apps = applications::list_for_team(&ctx.state.db, team_id)
        .await
        .map_err(|_| (-32603, "Failed to load applications.".to_owned()))?;
    let svcs = services::list_for_team(&ctx.state.db, team_id)
        .await
        .map_err(|_| (-32603, "Failed to load services.".to_owned()))?;
    let dbs = databases::list_for_team(&ctx.state.db, team_id)
        .await
        .map_err(|_| (-32603, "Failed to load databases.".to_owned()))?;

    let project_summaries: Vec<Value> = project_rows
        .iter()
        .map(|p| {
            let pid = p.get("id").and_then(Value::as_i64).unwrap_or(-1);
            let app_count = apps
                .iter()
                .filter(|a| a.project.get("id").and_then(Value::as_i64) == Some(pid))
                .count();
            let svc_count = svcs
                .iter()
                .filter(|s| s.project.get("id").and_then(Value::as_i64) == Some(pid))
                .count();
            let db_count = dbs
                .iter()
                .filter(|d| d.project.get("id").and_then(Value::as_i64) == Some(pid))
                .count();
            json!({
                "uuid": p.get("uuid").cloned().unwrap_or(Value::Null),
                "name": p.get("name").cloned().unwrap_or(Value::Null),
                "counts": {
                    "applications": app_count,
                    "services": svc_count,
                    "databases": db_count,
                },
            })
        })
        .collect();

    let payload = json!({
        "coolify_version": ctx.state.version,
        "servers": server_summaries,
        "projects": project_summaries,
        "counts": {
            "servers": server_summaries.len(),
            "projects": project_summaries.len(),
        },
    });
    let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_owned());
    Ok(json!({
        "contents": [{
            "text": text,
            "uri": uri,
            "mimeType": "application/json",
        }]
    }))
}

async fn read_application(ctx: &McpCtx, uri: &str, uuid: &str) -> Result<Value, (i32, String)> {
    let err = ensure_ability(ctx, "read", "coolify-application").await;
    if let Some(ToolOutcome { text, .. }) = err {
        return Err((-32603, text));
    }

    let app = applications::find_in_team(&ctx.state.db, ctx.auth.team_id, uuid)
        .await
        .map_err(|_| (-32603, "Failed to load application.".to_owned()))?;
    let Some(app) = app else {
        return Err((-32603, format!("Application [{uuid}] not found.")));
    };

    let payload = scrub_sensitive(
        json!({
            "uuid": app.uuid,
            "name": app.raw.get("name").cloned().unwrap_or(Value::Null),
            "status": app.raw.get("status").cloned().unwrap_or(Value::Null),
            "fqdn": app.raw.get("fqdn").cloned().unwrap_or(Value::Null),
            "git_repository": app.raw.get("git_repository").cloned().unwrap_or(Value::Null),
            "git_branch": app.raw.get("git_branch").cloned().unwrap_or(Value::Null),
            "build_pack": app.raw.get("build_pack").cloned().unwrap_or(Value::Null),
            "project_uuid": app.project.get("uuid").cloned().unwrap_or(Value::Null),
            "project_name": app.project.get("name").cloned().unwrap_or(Value::Null),
            "environment_uuid": app.environment.get("uuid").cloned().unwrap_or(Value::Null),
            "environment_name": app.environment.get("name").cloned().unwrap_or(Value::Null),
        }),
        &[],
    );
    let text = serde_json::to_string_pretty(&payload).unwrap_or_else(|_| "{}".to_owned());
    Ok(json!({
        "contents": [{
            "text": text,
            "uri": uri,
            "mimeType": "application/json",
        }]
    }))
}

/// `prompts/list` items.
pub(crate) fn prompts_list_items() -> Vec<Value> {
    vec![
        json!({
            "name": "troubleshoot_application",
            "title": "Troubleshoot Application",
            "description": "DB-first guided workflow to diagnose an application. Live logs are optional and only when the container is running.",
            "arguments": [
                {
                    "name": "uuid",
                    "description": "Application UUID to troubleshoot.",
                    "required": true,
                }
            ]
        }),
        json!({
            "name": "explain_failed_deploy",
            "title": "Explain Failed Deploy",
            "description": "Guided workflow to explain a failed Coolify deployment using list/get deployment tools and optional log summary.",
            "arguments": [
                {
                    "name": "deployment_uuid",
                    "description": "Optional deployment UUID. Prefer this when known.",
                    "required": false,
                },
                {
                    "name": "application_uuid",
                    "description": "Optional application UUID when deployment UUID is unknown.",
                    "required": false,
                }
            ]
        }),
    ]
}

/// `prompts/get`.
pub(crate) fn get_prompt(name: &str, args: &Map<String, Value>) -> Result<Value, (i32, String)> {
    match name {
        "troubleshoot_application" => {
            let uuid = args
                .get("uuid")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("{application_uuid}");
            let text = format!(
                "You are troubleshooting a Coolify application (UUID: `{uuid}`) for the authenticated team.\n\
\n\
Use Coolify MCP tools over HTTP only (no shell/DB). Do not invent UUIDs. Team scope is enforced by the API token.\n\
\n\
## Phase A — always available (Coolify DB / API metadata)\n\
1. `get_application` uuid=`{uuid}` — name, status, fqdn, git, build pack.\n\
2. If status is not running (or unknown): `list_unhealthy_resources` with sample_only=true, then confirm this app is listed.\n\
3. `list_deployments` application_uuid=`{uuid}` — recent deploy statuses.\n\
4. For any failed/cancelled/in_progress deploy: `get_deployment` with that deployment_uuid and **include_log_summary=true** (build failure context without full logs).\n\
5. `list_env_keys` resource=application uuid=`{uuid}` — key **names only** (never values).\n\
6. `list_application_previews` uuid=`{uuid}` if the issue may be PR-related.\n\
7. `list_storages` / `list_scheduled_tasks` if storage or cron is relevant.\n\
\n\
## Phase B — optional live host tools (only if status starts with running)\n\
8. `get_logs` resource=application uuid=`{uuid}` lines=100–200.\n\
   - If response has `ok: false`, use `reason` and `next_tools` — do **not** retry logs blindly.\n\
   - Common reasons: not_running, server_unreachable, no_server.\n\
\n\
## Phase C — lifecycle (only if user asked to fix and token has deploy ability)\n\
9. `control` or `deploy` as appropriate; then poll `get_deployment`.\n\
\n\
## Summary format\n\
- Current status and whether server is reachable\n\
- Last successful vs last failed deploy (or none)\n\
- Evidence from deploy log_summary if any\n\
- Missing env key names if any\n\
- Recommended next operator actions (or control/deploy if already authorized)\n\
\n\
Never request secrets, private keys, or unbounded build logs."
            );
            Ok(json!({
                "description": "DB-first guided workflow to diagnose an application. Live logs are optional and only when the container is running.",
                "messages": [{
                    "role": "user",
                    "content": {
                        "type": "text",
                        "text": text,
                    }
                }]
            }))
        }
        "explain_failed_deploy" => {
            let deployment_uuid = args
                .get("deployment_uuid")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let application_uuid = args
                .get("application_uuid")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());

            let mut steps: Vec<String> = Vec::new();
            if let Some(d) = deployment_uuid {
                steps.push(format!(
                    "Call `get_deployment` with uuid=`{d}` and include_log_summary=true, log_lines=60."
                ));
                steps.push(
                    "Note status, commit, finished_at, and log_summary text (already redacted/truncated)."
                        .to_owned(),
                );
                steps.push(
                    "If application_uuid is present on the result, call `get_application` for context (branch, build pack, fqdn)."
                        .to_owned(),
                );
                steps.push(
                    "Optionally `list_deployments` with that application_uuid to compare with the previous successful deploy."
                        .to_owned(),
                );
            } else if let Some(a) = application_uuid {
                steps.push(format!(
                    "Call `list_deployments` with application_uuid=`{a}` and review the most recent failed/cancelled items."
                ));
                steps.push(
                    "Pick the failed deployment_uuid and call `get_deployment` with include_log_summary=true."
                        .to_owned(),
                );
                steps.push(format!(
                    "Call `get_application` with uuid=`{a}` for build/git context."
                ));
                steps.push(
                    "If useful, `list_env_keys` (names only) and `get_logs` for runtime errors after a partial deploy."
                        .to_owned(),
                );
            } else {
                steps.push(
                    "Call `list_deployments` (no application filter) to list currently in_progress/queued deployments, or ask the user for application_uuid / deployment_uuid."
                        .to_owned(),
                );
                steps.push(
                    "Once you have a deployment_uuid, call `get_deployment` with include_log_summary=true."
                        .to_owned(),
                );
            }
            steps.push(
                "Explain the failure in plain language: root cause hypothesis, evidence from log_summary, and safe next steps for the human operator."
                    .to_owned(),
            );
            steps.push(
                "Never request or display secret env values, private keys, or full unbounded build logs."
                    .to_owned(),
            );

            let numbered = steps
                .iter()
                .enumerate()
                .map(|(i, s)| format!("{}. {s}", i + 1))
                .collect::<Vec<_>>()
                .join("\n");
            let body = format!(
                "You are explaining a failed Coolify deployment for the authenticated team.\n\n{numbered}"
            );
            Ok(json!({
                "description": "Guided workflow to explain a failed Coolify deployment using list/get deployment tools and optional log summary.",
                "messages": [{
                    "role": "user",
                    "content": {
                        "type": "text",
                        "text": body,
                    }
                }]
            }))
        }
        _ => Err((-32602, format!("Prompt [{name}] not found."))),
    }
}
