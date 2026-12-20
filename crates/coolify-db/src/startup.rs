//! Safe startup writes of upstream's `app:init`: the environment-name slash fix, `cleanup:names`,
//! and the recovery of executions or activities left behind by a stopped process.
//!
//! Every write goes through the schema guard. Rows that another instance owns (by `worker_host`,
//! where the schema has the column) are left alone, and a rename that would collide with an
//! existing unique name is skipped instead of failing the whole startup pass.

use chrono::{DateTime, Duration, NaiveDateTime, SecondsFormat, Utc};
use coolify_domain::naming::sanitize_name;
use serde_json::{Value, json};

use crate::{Db, DbResult};

/// `Init::replaceSlashInEnvironmentName`: names with `/` become names with `-`.
pub async fn fix_environment_slashes(db: &Db, now: NaiveDateTime) -> DbResult<u64> {
    db.ensure_writable()?;
    let rows: Vec<(i64, Option<String>)> = sqlx::query_as(
        "SELECT id, name FROM environments WHERE name IS NOT NULL AND strpos(name, '/') > 0 ORDER BY id",
    )
    .fetch_all(db.pool())
    .await?;
    let mut changed = 0u64;
    for (id, name) in rows {
        let Some(name) = name else { continue };
        let fixed = name.replace('/', "-");
        if fixed == name {
            continue;
        }
        match sqlx::query(
            "UPDATE environments SET name = $1, updated_at = $2 WHERE id = $3 AND name = $4",
        )
        .bind(&fixed)
        .bind(now)
        .bind(id)
        .bind(&name)
        .execute(db.pool())
        .await
        {
            Ok(done) if done.rows_affected() == 1 => changed += 1,
            Ok(_) => {}
            Err(e) if is_unique_violation(&e) => {
                tracing::warn!(
                    environment_id = id,
                    "environment name not changed: the name with dashes is already used in its project"
                );
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(changed)
}

/// What one `cleanup:names` pass did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NameCleanup {
    pub processed: u64,
    pub cleaned: u64,
    pub skipped: u64,
}

/// `CleanupNames::$modelsToClean`, in upstream order: table name and whether the model uses
/// soft deletes (whose global scope hides trashed rows from `Model::all()`).
const NAME_TABLES: [(&str, bool); 19] = [
    ("projects", false),
    ("environments", false),
    ("applications", true),
    ("services", true),
    ("servers", true),
    ("teams", false),
    ("standalone_postgresqls", true),
    ("standalone_mysqls", true),
    ("standalone_redis", true),
    ("standalone_mongodbs", true),
    ("standalone_mariadbs", true),
    ("standalone_keydbs", true),
    ("standalone_dragonflies", true),
    ("standalone_clickhouses", true),
    ("standalone_sqlites", true),
    ("s3_storages", false),
    ("tags", false),
    ("private_keys", false),
    ("scheduled_tasks", false),
];

/// `cleanup:names`: sanitize the `name` column of upstream's models. Idempotent: a pass over
/// already sanitized rows changes nothing. Rows whose sanitized name collides with another row
/// (unique name indexes) keep their current name and are reported in `skipped`.
pub async fn cleanup_names(db: &Db, now: NaiveDateTime) -> DbResult<NameCleanup> {
    db.ensure_writable()?;
    let mut report = NameCleanup::default();
    for (table, soft_deletes) in NAME_TABLES {
        let select = if soft_deletes {
            format!("SELECT id, name FROM {table} WHERE deleted_at IS NULL ORDER BY id")
        } else {
            format!("SELECT id, name FROM {table} ORDER BY id")
        };
        let rows: Vec<(i64, Option<String>)> =
            match sqlx::query_as(&select).fetch_all(db.pool()).await {
                Ok(rows) => rows,
                Err(e) if is_missing_table(&e) => {
                    tracing::warn!(table, "name cleanup skipped: table is not present");
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
        let update =
            format!("UPDATE {table} SET name = $1, updated_at = $2 WHERE id = $3 AND name = $4");
        for (id, name) in rows {
            report.processed += 1;
            let Some(name) = name else { continue };
            let sanitized = sanitize_name(&name);
            if sanitized == name {
                continue;
            }
            match sqlx::query(&update)
                .bind(&sanitized)
                .bind(now)
                .bind(id)
                .bind(&name)
                .execute(db.pool())
                .await
            {
                Ok(done) if done.rows_affected() == 1 => report.cleaned += 1,
                Ok(_) => {
                    report.skipped += 1;
                }
                Err(e) if is_unique_violation(&e) => {
                    report.skipped += 1;
                    tracing::warn!(
                        table,
                        id,
                        "name not sanitized: the sanitized name is already used"
                    );
                }
                Err(e) if is_missing_table(&e) => {
                    report.skipped += 1;
                    tracing::warn!(table, id, "name cleanup stopped: table disappeared");
                    break;
                }
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(report)
}

/// Message of upstream's `Init` for a still `running` database backup execution.
pub const INTERRUPTED_EXECUTION_MESSAGE: &str =
    "Marked as failed during Coolify startup - job was interrupted";

/// `Init`: `ScheduledDatabaseBackupExecution::where('status', 'running')->update(...)`.
///
/// With the `worker_host` column (Coolify v4.6.0+), executions of another host stay running so
/// one instance does not fail another instance's backup; rows without a host (older writes) are
/// still recovered as upstream does.
pub async fn fail_interrupted_database_backups(
    db: &Db,
    host: &str,
    now: NaiveDateTime,
) -> DbResult<u64> {
    db.ensure_writable()?;
    let host = host.trim();
    // Without a hostname we cannot tell our own executions from another instance's; abstain.
    if host.is_empty() {
        return Ok(0);
    }
    let filter_by_host = db.schema().has_column(
        "scheduled_database_backup_executions",
        crate::worker_host::COLUMN,
    );
    let done = if filter_by_host {
        sqlx::query(
            "UPDATE scheduled_database_backup_executions SET status = 'failed', message = $1, \
             finished_at = $2, updated_at = $2 \
             WHERE status = 'running' AND (worker_host IS NULL OR worker_host = $3)",
        )
        .bind(INTERRUPTED_EXECUTION_MESSAGE)
        .bind(now)
        .bind(host)
        .execute(db.pool())
        .await?
    } else {
        sqlx::query(
            "UPDATE scheduled_database_backup_executions SET status = 'failed', message = $1, \
             finished_at = $2, updated_at = $2 WHERE status = 'running'",
        )
        .bind(INTERRUPTED_EXECUTION_MESSAGE)
        .bind(now)
        .execute(db.pool())
        .await?
    };
    Ok(done.rows_affected())
}

/// `ResourceStartActivity::QUEUED_STALE_AFTER_SECONDS`.
pub const QUEUED_STALE_AFTER_SECONDS: i64 = 600;
/// `ResourceStartActivity::IN_PROGRESS_STALE_AFTER_SECONDS`.
pub const IN_PROGRESS_STALE_AFTER_SECONDS: i64 = 900;
/// `ResourceStartActivity::IMPORT_MIN_STALE_AFTER_SECONDS`, also used by `databases.rs`.
pub const IMPORT_STALE_AFTER_SECONDS: i64 = 7200;

/// `ResourceStartActivity::INTERRUPTED_MESSAGE`.
pub const INTERRUPTED_ACTIVITY_MESSAGE: &str = "Interrupted by a Coolify restart.";
/// `ResourceStartActivity::IMPORT_PARTLY_RESTORED_MESSAGE`: coolify-rs keeps no persistent queue
/// to stop the remote restore, so the reason must not claim that it was stopped.
pub const IMPORT_PARTLY_RESTORED_MESSAGE: &str = "The database may be partly restored.";

/// `ResourceStartActivity::failInterrupted`: mark stale database starts, service starts and
/// database imports left behind at startup as errored. Unlike upstream, startup is not proof that
/// a job died when several instances share one database: only activities whose heartbeat is older
/// than their job can possibly run are failed, and an activity that names another owner host is
/// left alone. With no hostname, startup abstains. Upstream also queues the stop and cleanup of a
/// database import; coolify-rs has no persistent queue, so only the stored activity is failed,
/// with the honest partly-restored warning for imports.
pub async fn fail_interrupted_resource_activities(db: &Db, now: NaiveDateTime) -> DbResult<u64> {
    let host = crate::worker_host::worker_host();
    fail_interrupted_resource_activities_for_host(db, host, now).await
}

/// [`fail_interrupted_resource_activities`] with an explicit host, so callers and tests can verify
/// the ownership rules without depending on the process hostname.
pub async fn fail_interrupted_resource_activities_for_host(
    db: &Db,
    host: &str,
    now: NaiveDateTime,
) -> DbResult<u64> {
    db.ensure_writable()?;
    let host = host.trim();
    // Without a hostname we cannot tell our own activities from another instance's; abstain.
    if host.is_empty() {
        return Ok(0);
    }
    // Keep the service lookup out of the transaction: a missing optional table must not abort it.
    let service_uuids: Vec<String> = match sqlx::query_scalar::<_, String>(
        "SELECT s.uuid FROM services s WHERE s.deleted_at IS NULL AND s.uuid IS NOT NULL",
    )
    .fetch_all(db.pool())
    .await
    {
        Ok(uuids) => uuids,
        Err(e) if is_missing_table(&e) => Vec::new(),
        Err(e) => return Err(e.into()),
    };
    let mut tx = db.pool().begin().await?;
    type ActivityRow = (
        i64,
        Option<String>,
        String,
        Option<NaiveDateTime>,
        Option<NaiveDateTime>,
    );
    let rows: Vec<ActivityRow> = sqlx::query_as(
        "SELECT a.id, a.properties::text, a.description, a.created_at, a.updated_at \
         FROM activity_log a \
         WHERE a.properties->>'status' IN ('queued', 'in_progress') \
           AND (a.properties->>'operation' IN ('database-start', 'database_import') \
                OR a.properties->>'type_uuid' = ANY($1)) \
         ORDER BY a.id FOR UPDATE OF a",
    )
    .bind(service_uuids)
    .fetch_all(&mut *tx)
    .await?;
    let failed_at = DateTime::<Utc>::from_naive_utc_and_offset(now, Utc)
        .to_rfc3339_opts(SecondsFormat::Secs, false);
    let mut count = 0u64;
    for (id, properties, description, created_at, updated_at) in rows {
        let Some(properties) = properties else {
            continue;
        };
        let Ok(mut props) = serde_json::from_str::<Value>(&properties) else {
            continue;
        };
        if !props.is_object() {
            continue;
        }
        let operation = props
            .get("operation")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let status = props
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let is_import = operation == "database_import";
        if !activity_owner_matches(&props, host) {
            continue;
        }
        // No heartbeat timestamp means we cannot prove the job stopped; leave it alone.
        let Some(last_progress) = updated_at.or(created_at) else {
            continue;
        };
        let stale_after = if is_import {
            IMPORT_STALE_AFTER_SECONDS
        } else if status == "queued" {
            QUEUED_STALE_AFTER_SECONDS
        } else {
            IN_PROGRESS_STALE_AFTER_SECONDS
        };
        if last_progress > now - Duration::seconds(stale_after) {
            continue;
        }
        let message = if is_import {
            format!("{INTERRUPTED_ACTIVITY_MESSAGE} {IMPORT_PARTLY_RESTORED_MESSAGE}")
        } else {
            INTERRUPTED_ACTIVITY_MESSAGE.to_owned()
        };
        if let Some(map) = props.as_object_mut() {
            map.insert("status".into(), json!("error"));
            map.insert("error".into(), Value::String(message.clone()));
            map.insert("failed_at".into(), Value::String(failed_at.clone()));
            if map.get("exitCode").is_none_or(Value::is_null) {
                map.insert("exitCode".into(), json!(1));
            }
        }
        let timestamp = Utc::now().timestamp_nanos_opt().unwrap_or_default();
        let description = append_activity_output(&description, &message, timestamp);
        sqlx::query(
            "UPDATE activity_log SET properties = $2::jsonb, description = $3, updated_at = $4 \
             WHERE id = $1",
        )
        .bind(id)
        .bind(props.to_string())
        .bind(description)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        count += 1;
    }
    tx.commit().await?;
    Ok(count)
}

/// Whether an activity may belong to `host`. A recorded owner (even an empty one) must match
/// exactly; only rows with no owner field rely on the heartbeat check instead.
fn activity_owner_matches(props: &Value, host: &str) -> bool {
    for key in ["worker_host", "host"] {
        if let Some(owner) = props.get(key) {
            let owner = owner.as_str().map(str::trim).unwrap_or_default();
            return !owner.is_empty() && owner == host;
        }
    }
    true
}

/// Append the interruption message to an activity log. A valid JSON array keeps its entries and
/// ordering. Any other existing text (non-JSON or a non-array JSON value) is preserved verbatim
/// and the message is appended after it, so no description is ever lost.
fn append_activity_output(description: &str, message: &str, timestamp: i64) -> String {
    let entry = |order: i64| {
        json!({
            "type": "stderr",
            "output": format!("\n{message}\n"),
            "timestamp": timestamp,
            "batch": 1,
            "order": order,
        })
    };
    match serde_json::from_str::<Value>(description) {
        Ok(Value::Array(mut entries)) => {
            let last_order = entries
                .iter()
                .filter_map(|e| e.get("order").and_then(Value::as_i64))
                .max()
                .unwrap_or(0);
            entries.push(entry(last_order + 1));
            serde_json::to_string(&entries)
                .unwrap_or_else(|_| format!("{description}\n{message}\n"))
        }
        _ if description.trim().is_empty() => {
            serde_json::to_string(&[entry(1)]).unwrap_or_else(|_| format!("\n{message}\n"))
        }
        _ => format!("{description}\n{message}\n"),
    }
}

fn is_unique_violation(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(e) if e.is_unique_violation())
}

fn is_missing_table(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(e) if e.code().as_deref() == Some("42P01"))
}
