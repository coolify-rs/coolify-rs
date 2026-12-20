//! Database, backup, service, and template MCP tools:
//! `list_databases`, `get_database`, `list_database_backups`,
//! `list_backup_executions`, `list_services`, `get_service`,
//! `list_service_applications`, `get_service_application`,
//! `list_service_databases`, `get_service_database`, `list_service_templates`.

use coolify_db::database_parts::{self, BACKUP_EXECUTION, SCHEDULED_DATABASE_BACKUP};
use coolify_db::records::parse_row;
use coolify_db::services::{self, SERVICE, SERVICE_APPLICATION, SERVICE_DATABASE, SubKind};
use coolify_db::{databases, projects, servers};
use coolify_jobs::services::templates::get_service_templates;
use serde_json::{Map, Value, json};

use crate::mcp::McpCtx;
use crate::mcp::response::{
    DEFAULT_PER_PAGE, MAX_PER_PAGE, ToolOutcome, actions_for_database, actions_for_service,
    ctx_resource_uuid, ensure_ability, mcp_error, mcp_success, optional_non_empty_str,
    pagination_args, pagination_meta, redact_log_text, required_non_empty_str, respond,
    scrub_sensitive,
};
use crate::routes::databases::configuration_attributes;
use crate::routes::services::status_of as service_status_of;
use crate::serialize::serialize_record;

pub(crate) fn list_databases_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "project_uuid": {"type": "string", "description": "Optional project UUID filter."},
            "environment_uuid": {"type": "string", "description": "Optional environment UUID filter."},
            "server_uuid": {"type": "string", "description": "Optional server UUID filter."},
            "status": {"type": "string", "description": "Optional status substring filter."},
            "name": {"type": "string", "description": "Optional name substring filter."},
            "page": {"type": "integer", "description": "Page number (default 1)."},
            "per_page": {"type": "integer", "description": "Items per page (default 50, max 100)."},
        }
    })
}

pub(crate) async fn list_databases(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_databases").await {
        return err;
    }

    let project_uuid = match optional_non_empty_str(
        args,
        "project_uuid",
        false,
        "project_uuid must be a non-empty string.",
    ) {
        Ok(v) => v,
        Err(msg) => return mcp_error(ctx, "list_databases", msg, Map::new()).await,
    };
    let environment_uuid = match optional_non_empty_str(
        args,
        "environment_uuid",
        false,
        "environment_uuid must be a non-empty string.",
    ) {
        Ok(v) => v,
        Err(msg) => return mcp_error(ctx, "list_databases", msg, Map::new()).await,
    };
    let server_uuid = match optional_non_empty_str(
        args,
        "server_uuid",
        false,
        "server_uuid must be a non-empty string.",
    ) {
        Ok(v) => v,
        Err(msg) => return mcp_error(ctx, "list_databases", msg, Map::new()).await,
    };
    let status_filter =
        match optional_non_empty_str(args, "status", true, "status must be a non-empty string.") {
            Ok(v) => v,
            Err(msg) => return mcp_error(ctx, "list_databases", msg, Map::new()).await,
        };
    let name_filter = match optional_non_empty_str(
        args,
        "name",
        true,
        "name argument must be a non-empty string.",
    ) {
        Ok(v) => v,
        Err(msg) => return mcp_error(ctx, "list_databases", msg, Map::new()).await,
    };

    let p_args = pagination_args(args, DEFAULT_PER_PAGE, MAX_PER_PAGE);
    let team_id = ctx.auth.team_id;

    let mut extra = Map::new();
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
                let meta = pagination_meta("list_databases", &p_args, 0, extra);
                return mcp_success(
                    ctx,
                    "list_databases",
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
                let meta = pagination_meta("list_databases", &p_args, 0, extra);
                return mcp_success(
                    ctx,
                    "list_databases",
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
                let meta = pagination_meta("list_databases", &p_args, 0, extra);
                return mcp_success(
                    ctx,
                    "list_databases",
                    respond(ctx, json!([]), Vec::new(), Some(meta)),
                    Map::new(),
                )
                .await;
            }
        }
    } else {
        None
    };

    let mut rows = databases::list_for_team(&ctx.state.db, team_id)
        .await
        .unwrap_or_default();
    let status_lc = status_filter.map(str::to_ascii_lowercase);
    let name_lc = name_filter.map(str::to_ascii_lowercase);

    rows.retain(|db| {
        if let Some(pid) = filter_project_id
            && db.project.get("id").and_then(Value::as_i64) != Some(pid)
        {
            return false;
        }
        if let Some(eid) = filter_env_id
            && db.int("environment_id") != Some(eid)
        {
            return false;
        }
        if let Some(sid) = filter_server_id
            && db.server_id() != Some(sid)
        {
            return false;
        }
        if let Some(ref st) = status_lc
            && !db
                .str("status")
                .unwrap_or_default()
                .to_ascii_lowercase()
                .contains(st)
        {
            return false;
        }
        if let Some(ref nf) = name_lc
            && !db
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
            .then_with(|| a.uuid.cmp(&b.uuid))
    });

    let total = rows.len();
    let page: Vec<Value> = rows
        .into_iter()
        .skip(p_args.offset)
        .take(p_args.per_page)
        .map(|db| {
            json!({
                "uuid": db.uuid,
                "name": db.raw.get("name").cloned().unwrap_or(Value::Null),
                "status": db.raw.get("status").cloned().unwrap_or(Value::Null),
                "type": db.kind.type_name(),
                "project_uuid": db.project.get("uuid").cloned().unwrap_or(Value::Null),
                "project_name": db.project.get("name").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();

    let meta = pagination_meta("list_databases", &p_args, total, extra);
    mcp_success(
        ctx,
        "list_databases",
        respond(ctx, Value::Array(page), Vec::new(), Some(meta)),
        Map::new(),
    )
    .await
}

pub(crate) async fn get_database(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "get_database").await {
        return err;
    }

    let uuid = match required_non_empty_str(args, "uuid", "uuid argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "get_database", msg, Map::new()).await,
    };

    let Ok(Some(db)) = databases::find_in_team(&ctx.state.db, ctx.auth.team_id, uuid).await else {
        return mcp_error(
            ctx,
            "get_database",
            &format!("Database [{uuid}] not found."),
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    let mut rec = databases::present(db.kind, db.raw.clone());
    rec.insert(
        "database_type".into(),
        Value::String(db.kind.type_name().to_owned()),
    );
    let visible_sensitive: &[&str] = if ctx.auth.can_read_sensitive {
        configuration_attributes(db.kind)
    } else {
        &[]
    };
    let serialized = Value::Object(serialize_record(rec));
    let data = scrub_sensitive(serialized, visible_sensitive);
    let status_val = db.str("status");

    mcp_success(
        ctx,
        "get_database",
        respond(ctx, data, actions_for_database(uuid, status_val), None),
        ctx_resource_uuid(uuid),
    )
    .await
}

pub(crate) async fn list_database_backups(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_database_backups").await {
        return err;
    }

    let uuid = match required_non_empty_str(args, "uuid", "uuid argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "list_database_backups", msg, Map::new()).await,
    };

    let Ok(Some(db)) = databases::find_in_team(&ctx.state.db, ctx.auth.team_id, uuid).await else {
        return mcp_error(
            ctx,
            "list_database_backups",
            &format!("Database [{uuid}] not found."),
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    let rows = database_parts::backups_of(&ctx.state.db, ctx.auth.team_id, db.kind.morph(), db.id)
        .await
        .unwrap_or_default();
    let mut backups = Vec::with_capacity(rows.len());
    for raw in rows {
        let backup_id = raw.get("id").and_then(Value::as_i64).unwrap_or(-1);
        let primary_s3_id = raw.get("s3_storage_id").and_then(Value::as_i64);
        let primary_s3_uuid: Option<String> = if let Some(sid) = primary_s3_id {
            sqlx::query_scalar("SELECT uuid FROM s3_storages WHERE id = $1")
                .bind(sid)
                .fetch_optional(ctx.state.db.pool())
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        let mut s3_uuids: Vec<String> =
            database_parts::backup_destinations(&ctx.state.db, backup_id)
                .await
                .unwrap_or_default()
                .into_iter()
                .filter_map(|r| r.get("uuid").and_then(Value::as_str).map(ToOwned::to_owned))
                .collect();
        if s3_uuids.is_empty()
            && let Some(ref pu) = primary_s3_uuid
        {
            s3_uuids.push(pu.clone());
        }

        let presented = SCHEDULED_DATABASE_BACKUP.present(raw);
        let obj = serialize_record(presented);
        let get = |k: &str| obj.get(k).cloned().unwrap_or(Value::Null);
        backups.push(scrub_sensitive(
            json!({
                "uuid": get("uuid"),
                "enabled": get("enabled"),
                "frequency": get("frequency"),
                "database_backup_retention_amount_locally": get("database_backup_retention_amount_locally"),
                "save_s3": get("save_s3"),
                "s3_storage_uuid": primary_s3_uuid,
                "s3_storage_uuids": s3_uuids,
                "created_at": get("created_at"),
                "updated_at": get("updated_at"),
            }),
            &[],
        ));
    }

    mcp_success(
        ctx,
        "list_database_backups",
        respond(
            ctx,
            json!({
                "database_uuid": uuid,
                "backups": backups,
            }),
            Vec::new(),
            None,
        ),
        ctx_resource_uuid(uuid),
    )
    .await
}

pub(crate) fn list_backup_executions_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "database_uuid": {"type": "string", "description": "Database UUID."},
            "scheduled_backup_uuid": {"type": "string", "description": "Scheduled backup UUID."},
            "page": {"type": "integer", "description": "Page number (default 1)."},
            "per_page": {"type": "integer", "description": "Items per page (default 50, max 100)."},
        },
        "required": ["database_uuid", "scheduled_backup_uuid"],
    })
}

pub(crate) async fn list_backup_executions(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_backup_executions").await {
        return err;
    }

    let db_uuid = match required_non_empty_str(
        args,
        "database_uuid",
        "database_uuid argument is required.",
    ) {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "list_backup_executions", msg, Map::new()).await,
    };
    let backup_uuid = match required_non_empty_str(
        args,
        "scheduled_backup_uuid",
        "scheduled_backup_uuid argument is required.",
    ) {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "list_backup_executions", msg, Map::new()).await,
    };

    let Ok(Some(db)) = databases::find_in_team(&ctx.state.db, ctx.auth.team_id, db_uuid).await
    else {
        return mcp_error(
            ctx,
            "list_backup_executions",
            &format!("Database [{db_uuid}] not found."),
            ctx_resource_uuid(db_uuid),
        )
        .await;
    };

    let Ok(Some(backup)) = database_parts::backup_of(
        &ctx.state.db,
        ctx.auth.team_id,
        db.kind.morph(),
        db.id,
        backup_uuid,
    )
    .await
    else {
        return mcp_error(
            ctx,
            "list_backup_executions",
            &format!("Backup schedule [{backup_uuid}] not found."),
            ctx_resource_uuid(backup_uuid),
        )
        .await;
    };

    let backup_id = backup.get("id").and_then(Value::as_i64).unwrap_or(-1);
    let include_message = ctx.auth.has_read_sensitive_ability();
    let p_args = pagination_args(args, DEFAULT_PER_PAGE, MAX_PER_PAGE);

    let total: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM scheduled_database_backup_executions \
         WHERE scheduled_database_backup_id = $1",
    )
    .bind(backup_id)
    .fetch_one(ctx.state.db.pool())
    .await
    .unwrap_or(0);

    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT row_to_json(e)::text FROM scheduled_database_backup_executions e \
         WHERE e.scheduled_database_backup_id = $1 \
         ORDER BY e.created_at DESC, e.id DESC LIMIT $2 OFFSET $3",
    )
    .bind(backup_id)
    .bind(p_args.per_page as i64)
    .bind(p_args.offset as i64)
    .fetch_all(ctx.state.db.pool())
    .await
    .unwrap_or_default();

    let executions: Vec<Value> = rows
        .iter()
        .filter_map(|r| parse_row(r).ok())
        .map(|rec| {
            let presented = BACKUP_EXECUTION.present(rec);
            let obj = serialize_record(presented);
            let get = |k: &str| obj.get(k).cloned().unwrap_or(Value::Null);
            let mut row = Map::new();
            row.insert("uuid".into(), get("uuid"));
            row.insert("status".into(), get("status"));
            row.insert("message_included".into(), Value::Bool(include_message));
            row.insert("size".into(), get("size"));
            row.insert("filename".into(), get("filename"));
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
    extra.insert("database_uuid".into(), Value::String(db_uuid.to_owned()));
    extra.insert(
        "scheduled_backup_uuid".into(),
        Value::String(backup_uuid.to_owned()),
    );
    let meta = pagination_meta(
        "list_backup_executions",
        &p_args,
        usize::try_from(total).unwrap_or(0),
        extra,
    );

    mcp_success(
        ctx,
        "list_backup_executions",
        respond(
            ctx,
            json!({
                "database_uuid": db_uuid,
                "scheduled_backup_uuid": backup_uuid,
                "message_included": include_message,
                "executions": executions,
            }),
            Vec::new(),
            Some(meta),
        ),
        ctx_resource_uuid(backup_uuid),
    )
    .await
}

pub(crate) fn list_services_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "project_uuid": {"type": "string", "description": "Optional project UUID filter."},
            "environment_uuid": {"type": "string", "description": "Optional environment UUID filter."},
            "server_uuid": {"type": "string", "description": "Optional server UUID filter."},
            "status": {"type": "string", "description": "Optional status substring filter."},
            "name": {"type": "string", "description": "Optional name substring filter."},
            "page": {"type": "integer", "description": "Page number (default 1)."},
            "per_page": {"type": "integer", "description": "Items per page (default 50, max 100)."},
        }
    })
}

pub(crate) async fn list_services(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_services").await {
        return err;
    }

    let project_uuid = match optional_non_empty_str(
        args,
        "project_uuid",
        false,
        "project_uuid must be a non-empty string.",
    ) {
        Ok(v) => v,
        Err(msg) => return mcp_error(ctx, "list_services", msg, Map::new()).await,
    };
    let environment_uuid = match optional_non_empty_str(
        args,
        "environment_uuid",
        false,
        "environment_uuid must be a non-empty string.",
    ) {
        Ok(v) => v,
        Err(msg) => return mcp_error(ctx, "list_services", msg, Map::new()).await,
    };
    let server_uuid = match optional_non_empty_str(
        args,
        "server_uuid",
        false,
        "server_uuid must be a non-empty string.",
    ) {
        Ok(v) => v,
        Err(msg) => return mcp_error(ctx, "list_services", msg, Map::new()).await,
    };
    let status_filter =
        match optional_non_empty_str(args, "status", true, "status must be a non-empty string.") {
            Ok(v) => v,
            Err(msg) => return mcp_error(ctx, "list_services", msg, Map::new()).await,
        };
    let name_filter = match optional_non_empty_str(
        args,
        "name",
        true,
        "name argument must be a non-empty string.",
    ) {
        Ok(v) => v,
        Err(msg) => return mcp_error(ctx, "list_services", msg, Map::new()).await,
    };

    let p_args = pagination_args(args, DEFAULT_PER_PAGE, MAX_PER_PAGE);
    let team_id = ctx.auth.team_id;

    let mut extra = Map::new();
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
                let meta = pagination_meta("list_services", &p_args, 0, extra);
                return mcp_success(
                    ctx,
                    "list_services",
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
                let meta = pagination_meta("list_services", &p_args, 0, extra);
                return mcp_success(
                    ctx,
                    "list_services",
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
                let meta = pagination_meta("list_services", &p_args, 0, extra);
                return mcp_success(
                    ctx,
                    "list_services",
                    respond(ctx, json!([]), Vec::new(), Some(meta)),
                    Map::new(),
                )
                .await;
            }
        }
    } else {
        None
    };

    let mut rows = services::list_for_team(&ctx.state.db, team_id)
        .await
        .unwrap_or_default();
    let name_lc = name_filter.map(str::to_ascii_lowercase);
    rows.retain(|svc| {
        if let Some(pid) = filter_project_id
            && svc.project.get("id").and_then(Value::as_i64) != Some(pid)
        {
            return false;
        }
        if let Some(eid) = filter_env_id
            && svc.int("environment_id") != Some(eid)
        {
            return false;
        }
        if let Some(sid) = filter_server_id
            && svc.server_id() != Some(sid)
        {
            return false;
        }
        if let Some(ref nf) = name_lc
            && !svc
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

    let status_lc = status_filter.map(|s| s.trim().to_ascii_lowercase());
    let mut matched = Vec::new();
    for svc in rows {
        let st = service_status_of(&ctx.state, &svc).await.ok().flatten();
        if let Some(ref needle) = status_lc
            && !st
                .as_deref()
                .unwrap_or_default()
                .to_ascii_lowercase()
                .contains(needle)
        {
            continue;
        }
        matched.push(json!({
            "uuid": svc.uuid,
            "name": svc.raw.get("name").cloned().unwrap_or(Value::Null),
            "status": st,
            "project_uuid": svc.project.get("uuid").cloned().unwrap_or(Value::Null),
            "project_name": svc.project.get("name").cloned().unwrap_or(Value::Null),
            "environment_name": svc.environment.get("name").cloned().unwrap_or(Value::Null),
            "environment_uuid": svc.environment.get("uuid").cloned().unwrap_or(Value::Null),
        }));
    }

    let total = matched.len();
    let page: Vec<Value> = matched
        .into_iter()
        .skip(p_args.offset)
        .take(p_args.per_page)
        .collect();
    let meta = pagination_meta("list_services", &p_args, total, extra);

    mcp_success(
        ctx,
        "list_services",
        respond(ctx, Value::Array(page), Vec::new(), Some(meta)),
        Map::new(),
    )
    .await
}

pub(crate) async fn get_service(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "get_service").await {
        return err;
    }

    let uuid = match required_non_empty_str(args, "uuid", "uuid argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "get_service", msg, Map::new()).await,
    };

    let Ok(Some(svc)) = services::find_in_team(&ctx.state.db, ctx.auth.team_id, uuid).await else {
        return mcp_error(
            ctx,
            "get_service",
            &format!("Service [{uuid}] not found."),
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    let mut rec = SERVICE.present(svc.raw.clone());
    crate::routes::locked_values::redact_service(&ctx.state, &svc, &mut rec).await;
    let status = service_status_of(&ctx.state, &svc).await.ok().flatten();

    let visible_sensitive: &[&str] = if ctx.auth.can_read_sensitive {
        &["docker_compose", "docker_compose_raw"]
    } else {
        &[]
    };
    let serialized = Value::Object(serialize_record(rec));
    let data = scrub_sensitive(serialized, visible_sensitive);

    mcp_success(
        ctx,
        "get_service",
        respond(
            ctx,
            data,
            actions_for_service(uuid, status.as_deref()),
            None,
        ),
        ctx_resource_uuid(uuid),
    )
    .await
}

pub(crate) async fn list_service_applications(
    ctx: &McpCtx,
    args: &Map<String, Value>,
) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_service_applications").await {
        return err;
    }

    let uuid = match required_non_empty_str(args, "uuid", "uuid argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "list_service_applications", msg, Map::new()).await,
    };

    let Ok(Some(svc)) = services::find_in_team(&ctx.state.db, ctx.auth.team_id, uuid).await else {
        return mcp_error(
            ctx,
            "list_service_applications",
            &format!("Service [{uuid}] not found."),
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    let subs = services::subs(&ctx.state.db, SubKind::Application, svc.id)
        .await
        .unwrap_or_default();
    let apps: Vec<Value> = subs
        .into_iter()
        .map(|sub| {
            let get = |k: &str| sub.raw.get(k).cloned().unwrap_or(Value::Null);
            scrub_sensitive(
                json!({
                    "uuid": sub.uuid,
                    "name": sub.name,
                    "human_name": get("human_name"),
                    "status": get("status"),
                    "fqdn": get("fqdn"),
                    "image": get("image"),
                }),
                &[],
            )
        })
        .collect();

    mcp_success(
        ctx,
        "list_service_applications",
        respond(
            ctx,
            json!({
                "service_uuid": uuid,
                "applications": apps,
            }),
            Vec::new(),
            None,
        ),
        ctx_resource_uuid(uuid),
    )
    .await
}

pub(crate) fn service_child_schema(child_desc: &str) -> Value {
    json!({
        "type": "object",
        "properties": {
            "service_uuid": {"type": "string", "description": "Parent service UUID."},
            "uuid": {"type": "string", "description": child_desc},
        },
        "required": ["service_uuid", "uuid"],
    })
}

pub(crate) async fn get_service_application(
    ctx: &McpCtx,
    args: &Map<String, Value>,
) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "get_service_application").await {
        return err;
    }

    let service_uuid =
        match required_non_empty_str(args, "service_uuid", "service_uuid argument is required.") {
            Ok(u) => u,
            Err(msg) => return mcp_error(ctx, "get_service_application", msg, Map::new()).await,
        };
    let uuid = match required_non_empty_str(args, "uuid", "uuid argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "get_service_application", msg, Map::new()).await,
    };

    let Ok(Some(svc)) = services::find_in_team(&ctx.state.db, ctx.auth.team_id, service_uuid).await
    else {
        return mcp_error(
            ctx,
            "get_service_application",
            &format!("Service application [{uuid}] not found."),
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    let subs = services::subs(&ctx.state.db, SubKind::Application, svc.id)
        .await
        .unwrap_or_default();
    let Some(app) = subs.into_iter().find(|s| s.uuid == uuid) else {
        return mcp_error(
            ctx,
            "get_service_application",
            &format!("Service application [{uuid}] not found."),
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    let presented = SERVICE_APPLICATION.present(app.raw);
    let obj = serialize_record(presented);
    let get = |k: &str| obj.get(k).cloned().unwrap_or(Value::Null);
    let data = scrub_sensitive(
        json!({
            "uuid": app.uuid,
            "service_uuid": service_uuid,
            "name": get("name"),
            "human_name": get("human_name"),
            "description": get("description"),
            "status": get("status"),
            "fqdn": get("fqdn"),
            "ports": get("ports"),
            "exposes": get("exposes"),
            "image": get("image"),
            "exclude_from_status": get("exclude_from_status"),
            "required_fqdn": get("required_fqdn"),
            "is_log_drain_enabled": get("is_log_drain_enabled"),
            "is_include_timestamps": get("is_include_timestamps"),
            "is_gzip_enabled": get("is_gzip_enabled"),
            "is_stripprefix_enabled": get("is_stripprefix_enabled"),
            "last_online_at": get("last_online_at"),
            "created_at": get("created_at"),
            "updated_at": get("updated_at"),
        }),
        &[],
    );

    mcp_success(
        ctx,
        "get_service_application",
        respond(
            ctx,
            data,
            vec![json!({
                "tool": "get_logs",
                "args": {"resource": "service_application", "uuid": uuid, "parent_uuid": service_uuid},
                "hint": "Container logs",
            })],
            None,
        ),
        ctx_resource_uuid(uuid),
    )
    .await
}

pub(crate) async fn list_service_databases(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_service_databases").await {
        return err;
    }

    let uuid = match required_non_empty_str(args, "uuid", "uuid argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "list_service_databases", msg, Map::new()).await,
    };

    let Ok(Some(svc)) = services::find_in_team(&ctx.state.db, ctx.auth.team_id, uuid).await else {
        return mcp_error(
            ctx,
            "list_service_databases",
            &format!("Service [{uuid}] not found."),
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    let subs = services::subs(&ctx.state.db, SubKind::Database, svc.id)
        .await
        .unwrap_or_default();
    let dbs: Vec<Value> = subs
        .into_iter()
        .map(|sub| {
            let get = |k: &str| sub.raw.get(k).cloned().unwrap_or(Value::Null);
            scrub_sensitive(
                json!({
                    "uuid": sub.uuid,
                    "name": sub.name,
                    "human_name": get("human_name"),
                    "status": get("status"),
                    "image": get("image"),
                }),
                &[],
            )
        })
        .collect();

    mcp_success(
        ctx,
        "list_service_databases",
        respond(
            ctx,
            json!({
                "service_uuid": uuid,
                "databases": dbs,
            }),
            Vec::new(),
            None,
        ),
        ctx_resource_uuid(uuid),
    )
    .await
}

pub(crate) async fn get_service_database(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "get_service_database").await {
        return err;
    }

    let service_uuid =
        match required_non_empty_str(args, "service_uuid", "service_uuid argument is required.") {
            Ok(u) => u,
            Err(msg) => return mcp_error(ctx, "get_service_database", msg, Map::new()).await,
        };
    let uuid = match required_non_empty_str(args, "uuid", "uuid argument is required.") {
        Ok(u) => u,
        Err(msg) => return mcp_error(ctx, "get_service_database", msg, Map::new()).await,
    };

    let Ok(Some(svc)) = services::find_in_team(&ctx.state.db, ctx.auth.team_id, service_uuid).await
    else {
        return mcp_error(
            ctx,
            "get_service_database",
            &format!("Service database [{uuid}] not found."),
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    let subs = services::subs(&ctx.state.db, SubKind::Database, svc.id)
        .await
        .unwrap_or_default();
    let Some(db) = subs.into_iter().find(|s| s.uuid == uuid) else {
        return mcp_error(
            ctx,
            "get_service_database",
            &format!("Service database [{uuid}] not found."),
            ctx_resource_uuid(uuid),
        )
        .await;
    };

    let presented = SERVICE_DATABASE.present(db.raw);
    let obj = serialize_record(presented);
    let get = |k: &str| obj.get(k).cloned().unwrap_or(Value::Null);
    let data = scrub_sensitive(
        json!({
            "uuid": db.uuid,
            "service_uuid": service_uuid,
            "name": get("name"),
            "human_name": get("human_name"),
            "description": get("description"),
            "status": get("status"),
            "fqdn": get("fqdn"),
            "ports": get("ports"),
            "exposes": get("exposes"),
            "image": get("image"),
            "exclude_from_status": get("exclude_from_status"),
            "public_port": get("public_port"),
            "is_public": get("is_public"),
            "is_log_drain_enabled": get("is_log_drain_enabled"),
            "is_include_timestamps": get("is_include_timestamps"),
            "is_gzip_enabled": get("is_gzip_enabled"),
            "is_stripprefix_enabled": get("is_stripprefix_enabled"),
            "custom_type": get("custom_type"),
            "last_online_at": get("last_online_at"),
            "created_at": get("created_at"),
            "updated_at": get("updated_at"),
        }),
        &[],
    );

    mcp_success(
        ctx,
        "get_service_database",
        respond(
            ctx,
            data,
            vec![json!({
                "tool": "get_logs",
                "args": {"resource": "service_database", "uuid": uuid, "parent_uuid": service_uuid},
                "hint": "Container logs",
            })],
            None,
        ),
        ctx_resource_uuid(uuid),
    )
    .await
}

pub(crate) fn list_service_templates_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "search": {
                "type": "string",
                "description": "Case-insensitive text to match in the template name, slogan, category, or tags.",
            },
            "page": {"type": "integer", "description": "Page number (default 1)."},
            "per_page": {"type": "integer", "description": "Items per page (default 50, max 100)."},
        }
    })
}

pub(crate) async fn list_service_templates(ctx: &McpCtx, args: &Map<String, Value>) -> ToolOutcome {
    if let Some(err) = ensure_ability(ctx, "read", "list_service_templates").await {
        return err;
    }

    let search = args
        .get("search")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_lowercase())
        .unwrap_or_default();

    let mut templates: Vec<Value> = get_service_templates()
        .iter()
        .filter_map(|(key, tmpl)| {
            let slogan = tmpl.get("slogan").and_then(Value::as_str);
            let category = tmpl.get("category").and_then(Value::as_str);
            let tags: Vec<&str> = tmpl
                .get("tags")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let documentation = tmpl.get("documentation").and_then(Value::as_str);
            let port = match tmpl.get("port") {
                Some(Value::String(s)) => Some(s.clone()),
                Some(Value::Number(n)) => Some(n.to_string()),
                Some(Value::Bool(b)) => Some(if *b { "1" } else { "" }.to_owned()),
                _ => None,
            };
            if !search.is_empty() {
                let haystack = format!(
                    "{} {} {} {}",
                    key,
                    slogan.unwrap_or(""),
                    category.unwrap_or(""),
                    tags.join(" ")
                )
                .to_lowercase();
                if !haystack.contains(&search) {
                    return None;
                }
            }
            Some(json!({
                "type": key,
                "slogan": slogan,
                "category": category,
                "tags": tags,
                "documentation": documentation,
                "port": port,
            }))
        })
        .collect();

    templates.sort_by(|a, b| {
        a.get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .cmp(b.get("type").and_then(Value::as_str).unwrap_or(""))
    });

    let p_args = pagination_args(args, DEFAULT_PER_PAGE, MAX_PER_PAGE);
    let total = templates.len();
    let page: Vec<Value> = templates
        .drain(..)
        .skip(p_args.offset)
        .take(p_args.per_page)
        .collect();
    let mut extra = Map::new();
    if !search.is_empty() {
        extra.insert("search".into(), Value::String(search));
    }
    let meta = pagination_meta("list_service_templates", &p_args, total, extra);

    mcp_success(
        ctx,
        "list_service_templates",
        respond(ctx, Value::Array(page), Vec::new(), Some(meta)),
        Map::new(),
    )
    .await
}
