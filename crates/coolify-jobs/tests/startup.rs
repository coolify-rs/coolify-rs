//! Regression tests for the startup tasks of `app:init`: environment names, `cleanup:names`,
//! and the recovery of executions left behind by a stopped process.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use chrono::NaiveDateTime;
use coolify_db::testing::TestDb;
use coolify_jobs::Jobs;

const SEED: &str = r#"
INSERT INTO instance_settings (id) VALUES (0);
INSERT INTO teams (id, name, personal_team) VALUES (1, 'bad<team>', false);
INSERT INTO private_keys (id, uuid, name, private_key, team_id) VALUES (1, 'key', 'bad<key>', 'x', 1);
INSERT INTO servers (id, uuid, name, ip, team_id, private_key_id) VALUES (1, 'srv', 'bad<server>', '10.0.0.1', 1, 1);
INSERT INTO standalone_dockers (id, uuid, name, network, server_id, created_at, updated_at)
  VALUES (1, 'd1', 'd', 'coolify', 1, now(), now());
INSERT INTO projects (id, uuid, name, team_id) VALUES (1, 'p-uuid', 'Bad<Proj>  ✓', 1);
INSERT INTO environments (id, uuid, name, project_id) VALUES (1, 'e1', 'Prod/US', 1);
INSERT INTO applications (id, uuid, name, environment_id, build_pack, git_branch, git_repository, destination_type, destination_id)
  VALUES (1, 'app-uuid', 'bad<app>', 1, 'dockerimage', 'main', 'r', 'x', 1);
INSERT INTO applications (id, uuid, name, environment_id, build_pack, git_branch, git_repository, destination_type, destination_id, deleted_at)
  VALUES (2, 'app-deleted', 'bad<deleted>', 1, 'dockerimage', 'main', 'r', 'x', 1, now());
INSERT INTO services (id, uuid, name, environment_id, docker_compose_raw)
  VALUES (1, 'svc-uuid', 'bad<svc>', 1, 'services: {}');
INSERT INTO standalone_postgresqls (id, uuid, name, postgres_password, destination_type, destination_id)
  VALUES (1, 'pg-uuid', 'bad<pg>', 'x', 'x', 1);
INSERT INTO standalone_mysqls (id, uuid, name, mysql_root_password, mysql_password, destination_type, destination_id)
  VALUES (1, 'mysql-uuid', 'bad<mysql>', 'x', 'x', 'x', 1);
INSERT INTO standalone_redis (id, uuid, name, destination_type, destination_id)
  VALUES (1, 'redis-uuid', 'bad<redis>', 'x', 1);
INSERT INTO standalone_mongodbs (id, uuid, name, mongo_initdb_root_password, destination_type, destination_id)
  VALUES (1, 'mongo-uuid', 'bad<mongo>', 'x', 'x', 1);
INSERT INTO standalone_mariadbs (id, uuid, name, mariadb_root_password, mariadb_password, destination_type, destination_id)
  VALUES (1, 'mariadb-uuid', 'bad<mariadb>', 'x', 'x', 'x', 1);
INSERT INTO standalone_keydbs (id, uuid, name, keydb_password, destination_type, destination_id)
  VALUES (1, 'keydb-uuid', 'bad<keydb>', 'x', 'x', 1);
INSERT INTO standalone_dragonflies (id, uuid, name, dragonfly_password, destination_type, destination_id)
  VALUES (1, 'dragonfly-uuid', 'bad<dragonfly>', 'x', 'x', 1);
INSERT INTO standalone_clickhouses (id, uuid, name, clickhouse_admin_password, destination_type, destination_id)
  VALUES (1, 'clickhouse-uuid', 'bad<clickhouse>', 'x', 'x', 1);
INSERT INTO standalone_sqlites (id, uuid, name, image, destination_type, destination_id)
  VALUES (1, 'sqlite-uuid', 'bad<sqlite>', 'x', 'x', 1);
INSERT INTO s3_storages (id, uuid, name, key, secret, team_id)
  VALUES (1, 's3-uuid', 'bad<s3>', 'k', 's', 1);
INSERT INTO tags (id, uuid, name, team_id) VALUES (1, 'tag-uuid', 'bad<tag>', 1);
INSERT INTO scheduled_tasks (id, uuid, name, command, frequency, team_id)
  VALUES (1, 'task-uuid', 'bad<task>', 'echo x', '* * * * *', 1);
"#;

fn now() -> NaiveDateTime {
    chrono::Utc::now().naive_utc()
}

fn jobs_for(db: &coolify_db::Db, dir: &tempfile::TempDir) -> Jobs {
    let remote =
        coolify_remote::Remote::new(coolify_remote::RemoteConfig::new(dir.path())).unwrap();
    Jobs::new(db.clone(), remote, None)
}

async fn name(db: &coolify_db::Db, table: &str, id: i64) -> String {
    let sql = format!("SELECT name FROM {table} WHERE id = $1");
    sqlx::query_scalar(&sql)
        .bind(id)
        .fetch_one(db.pool())
        .await
        .unwrap()
}

/// `replaceSlashInEnvironmentName` then `cleanup:names`, both idempotent and soft-delete aware.
#[tokio::test]
async fn startup_fixes_environment_names_and_cleans_names_idempotently() {
    let tdb = TestDb::new(SEED).await;
    let dir = tempfile::tempdir().unwrap();
    let jobs = jobs_for(&tdb.db, &dir);

    assert_eq!(jobs.fix_environment_names().await, 1);
    assert_eq!(name(&tdb.db, "environments", 1).await, "Prod-US");
    assert_eq!(
        jobs.fix_environment_names().await,
        0,
        "second pass changes nothing"
    );

    let first = jobs.cleanup_names().await;
    assert_eq!(first.cleaned, 18, "{first:?}");
    assert_eq!(first.skipped, 0, "{first:?}");
    for (table, expected) in [
        ("projects", "BadProj"),
        ("environments", "Prod-US"),
        ("applications", "badapp"),
        ("services", "badsvc"),
        ("servers", "badserver"),
        ("teams", "badteam"),
        ("standalone_postgresqls", "badpg"),
        ("standalone_mysqls", "badmysql"),
        ("standalone_redis", "badredis"),
        ("standalone_mongodbs", "badmongo"),
        ("standalone_mariadbs", "badmariadb"),
        ("standalone_keydbs", "badkeydb"),
        ("standalone_dragonflies", "baddragonfly"),
        ("standalone_clickhouses", "badclickhouse"),
        ("standalone_sqlites", "badsqlite"),
        ("s3_storages", "bads3"),
        ("tags", "badtag"),
        ("private_keys", "badkey"),
        ("scheduled_tasks", "badtask"),
    ] {
        assert_eq!(name(&tdb.db, table, 1).await, expected, "{table}");
    }
    // `Model::all()` hides soft-deleted rows; cleanup must leave them alone.
    assert_eq!(name(&tdb.db, "applications", 2).await, "bad<deleted>");

    let second = jobs.cleanup_names().await;
    assert_eq!(second.cleaned, 0, "{second:?}");
    assert_eq!(second.skipped, 0, "{second:?}");
    assert_eq!(name(&tdb.db, "applications", 1).await, "badapp");
    tdb.drop_db().await;
}

/// A fixed name that is already taken in the same project must not abort startup or overwrite the
/// existing environment; the same for a sanitized name colliding on a unique index.
#[tokio::test]
async fn startup_name_fixes_skip_unique_conflicts_without_losing_names() {
    let seed = r#"
INSERT INTO instance_settings (id) VALUES (0);
INSERT INTO teams (id, name) VALUES (1, 'team');
INSERT INTO projects (id, uuid, name, team_id) VALUES (1, 'p', 'P', 1);
INSERT INTO environments (id, uuid, name, project_id) VALUES
  (1, 'e1', 'Prod/US', 1),
  (2, 'e2', 'Prod-US', 1),
  (3, 'e3', 'bad<name>', 1),
  (4, 'e4', 'badname', 1);
"#;
    let tdb = TestDb::new(seed).await;
    let dir = tempfile::tempdir().unwrap();
    let jobs = jobs_for(&tdb.db, &dir);

    assert_eq!(jobs.fix_environment_names().await, 0);
    assert_eq!(name(&tdb.db, "environments", 1).await, "Prod/US");
    assert_eq!(name(&tdb.db, "environments", 2).await, "Prod-US");

    let report = jobs.cleanup_names().await;
    assert_eq!(report.cleaned, 1, "{report:?}");
    assert_eq!(report.skipped, 1, "{report:?}");
    assert_eq!(name(&tdb.db, "environments", 3).await, "bad<name>");
    assert_eq!(name(&tdb.db, "environments", 4).await, "badname");
    assert_eq!(name(&tdb.db, "environments", 1).await, "ProdUS");
    tdb.drop_db().await;
}

/// Read-only databases (missing or unknown upstream migrations) are never written to.
#[tokio::test]
async fn startup_writes_respect_the_read_only_schema_guard() {
    use coolify_db::testing::{MIGRATIONS_4_5_3, SCHEMA_4_5_3};
    let seed = r#"
INSERT INTO teams (id, name) VALUES (1, 'team');
INSERT INTO projects (id, uuid, name, team_id) VALUES (1, 'p', 'P', 1);
INSERT INTO environments (id, uuid, name, project_id) VALUES (1, 'e', 'Prod/US', 1);
"#;
    let tdb = TestDb::with_baseline(SCHEMA_4_5_3, MIGRATIONS_4_5_3, seed).await;
    assert!(tdb.db.schema().read_only_reason.is_some());
    let now = now();
    assert!(matches!(
        coolify_db::startup::fix_environment_slashes(&tdb.db, now).await,
        Err(coolify_db::DbError::ReadOnly(_))
    ));
    assert!(matches!(
        coolify_db::startup::cleanup_names(&tdb.db, now).await,
        Err(coolify_db::DbError::ReadOnly(_))
    ));
    assert!(matches!(
        coolify_db::scheduled_tasks::fail_interrupted_executions_for_host(
            &tdb.db,
            "",
            "interrupted",
            now,
        )
        .await,
        Err(coolify_db::DbError::ReadOnly(_))
    ));
    assert!(matches!(
        coolify_db::startup::fail_interrupted_database_backups(&tdb.db, "host", now).await,
        Err(coolify_db::DbError::ReadOnly(_))
    ));
    assert!(matches!(
        coolify_db::startup::fail_interrupted_resource_activities(&tdb.db, now).await,
        Err(coolify_db::DbError::ReadOnly(_))
    ));
    assert_eq!(name(&tdb.db, "environments", 1).await, "Prod/US");
    tdb.drop_db().await;
}

fn deployment_host() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .map(|s| s.trim().to_owned())
        })
        .unwrap_or_default()
}

/// Startup fails only this host's in-progress deployments; other hosts' rows and queued work stay.
#[tokio::test]
async fn startup_fails_only_this_hosts_in_progress_deployments() {
    let tdb = TestDb::new(SEED).await;
    let dir = tempfile::tempdir().unwrap();
    let jobs = jobs_for(&tdb.db, &dir);
    let host = deployment_host();
    assert!(!host.is_empty(), "HOSTNAME or hostname gives this host");
    sqlx::query(
        "INSERT INTO application_deployment_queues \
           (id, application_id, deployment_uuid, status, horizon_job_worker, created_at, updated_at) \
         VALUES (1, '1', 'own', 'in_progress', $1, now(), now()), \
                (2, '1', 'other', 'in_progress', 'other-host', now(), now()), \
                (3, '1', 'queued', 'queued', $1, now(), now()), \
                (4, '1', 'unknown', 'in_progress', NULL, now(), now())",
    )
    .bind(&host)
    .execute(tdb.db.pool())
    .await
    .unwrap();
    assert_eq!(jobs.fail_interrupted_deployments().await, 1);
    let rows: Vec<(String, String, bool)> = sqlx::query_as(
        "SELECT deployment_uuid, status, finished_at IS NOT NULL \
         FROM application_deployment_queues ORDER BY id",
    )
    .fetch_all(tdb.db.pool())
    .await
    .unwrap();
    assert_eq!(rows[0], ("own".to_owned(), "failed".to_owned(), true));
    assert_eq!(
        rows[1],
        ("other".to_owned(), "in_progress".to_owned(), false)
    );
    assert_eq!(rows[2], ("queued".to_owned(), "queued".to_owned(), false));
    assert_eq!(
        rows[3],
        ("unknown".to_owned(), "in_progress".to_owned(), false)
    );
    tdb.drop_db().await;
}

/// Scheduled task executions of this host (and legacy rows without a host) are failed at startup;
/// another host's running execution is left alone.
#[tokio::test]
async fn startup_fails_only_this_hosts_scheduled_task_runs() {
    let tdb = TestDb::new(SEED).await;
    let dir = tempfile::tempdir().unwrap();
    let jobs = jobs_for(&tdb.db, &dir);
    let host = coolify_db::worker_host::worker_host().to_owned();
    for (uuid, worker) in [
        ("own", Some(host.as_str())),
        ("legacy", None),
        ("other", Some("other-host")),
    ] {
        sqlx::query(
            "INSERT INTO scheduled_task_executions \
               (uuid, scheduled_task_id, status, message, started_at, created_at, updated_at, worker_host) \
             VALUES ($1, 1, 'running', NULL, now(), now(), now(), $2)",
        )
        .bind(uuid)
        .bind(worker)
        .execute(tdb.db.pool())
        .await
        .unwrap();
    }
    // A worker without an identity must not fall back to the unscoped legacy update.
    for unknown in ["", "  "] {
        assert_eq!(
            coolify_db::scheduled_tasks::fail_interrupted_executions_for_host(
                &tdb.db,
                unknown,
                "interrupted",
                now(),
            )
            .await
            .unwrap(),
            0
        );
    }
    let running: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM scheduled_task_executions WHERE status = 'running'",
    )
    .fetch_one(tdb.db.pool())
    .await
    .unwrap();
    assert_eq!(running, 3);
    jobs.fail_interrupted_scheduled_tasks().await;
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT uuid, status FROM scheduled_task_executions ORDER BY uuid")
            .fetch_all(tdb.db.pool())
            .await
            .unwrap();
    assert_eq!(
        rows,
        vec![
            ("legacy".to_owned(), "failed".to_owned()),
            ("other".to_owned(), "running".to_owned()),
            ("own".to_owned(), "failed".to_owned()),
        ]
    );
    tdb.drop_db().await;
}

/// Running database backup executions of this host (and legacy rows) become failed with upstream's
/// message; another host's running execution keeps running.
#[tokio::test]
async fn startup_fails_only_this_hosts_database_backup_runs() {
    let tdb = TestDb::new(SEED).await;
    let dir = tempfile::tempdir().unwrap();
    let jobs = jobs_for(&tdb.db, &dir);
    let host = coolify_db::worker_host::worker_host().to_owned();
    sqlx::query(
        "INSERT INTO scheduled_database_backups (id, uuid, team_id, frequency, enabled, database_id, database_type) \
         VALUES (90, 'b90', 1, '0 0 * * *', true, 1, 'x')",
    )
    .execute(tdb.db.pool())
    .await
    .unwrap();
    for (id, uuid, status, worker) in [
        (1, "own", "running", Some(host.as_str())),
        (2, "legacy", "running", None),
        (3, "other", "running", Some("other-host")),
        (4, "done", "success", Some(host.as_str())),
    ] {
        sqlx::query(
            "INSERT INTO scheduled_database_backup_executions \
               (id, uuid, scheduled_database_backup_id, status, worker_host, created_at, updated_at) \
             VALUES ($1, $2, 90, $3, $4, now(), now())",
        )
        .bind(id)
        .bind(uuid)
        .bind(status)
        .bind(worker)
        .execute(tdb.db.pool())
        .await
        .unwrap();
    }
    assert_eq!(jobs.fail_interrupted_database_backups().await, 2);
    let rows: Vec<(String, String, Option<String>, bool)> = sqlx::query_as(
        "SELECT uuid, status, message, finished_at IS NOT NULL \
         FROM scheduled_database_backup_executions ORDER BY id",
    )
    .fetch_all(tdb.db.pool())
    .await
    .unwrap();
    assert_eq!(rows[0].0, "own");
    assert_eq!(rows[0].1, "failed");
    assert_eq!(
        rows[0].2.as_deref(),
        Some(coolify_db::startup::INTERRUPTED_EXECUTION_MESSAGE)
    );
    assert!(rows[0].3);
    assert_eq!(rows[1].0, "legacy");
    assert_eq!(rows[1].1, "failed");
    assert_eq!(
        rows[2],
        (
            "other".to_owned(),
            "running".to_owned(),
            None::<String>,
            false
        )
    );
    assert_eq!(rows[3].0, "done");
    assert_eq!(rows[3].1, "success");
    assert!(!rows[3].3);
    tdb.drop_db().await;
}

/// `ResourceStartActivity::failInterrupted`: stale database starts, imports and service starts
/// are failed with their log entry. Fresh rows, an active or silent import, another host's row,
/// unrelated and finished activities stay untouched.
#[tokio::test]
async fn startup_fails_only_stale_interrupted_resource_activities() {
    let tdb = TestDb::new(SEED).await;
    let dir = tempfile::tempdir().unwrap();
    let jobs = jobs_for(&tdb.db, &dir);
    sqlx::query(
        "INSERT INTO services (id, uuid, name, environment_id, docker_compose_raw, deleted_at) \
         VALUES (2, 'deleted-svc', 'bad<svc2>', 1, 'services: {}', now())",
    )
    .execute(tdb.db.pool())
    .await
    .unwrap();
    sqlx::raw_sql(
        r#"
INSERT INTO activity_log (id, description, properties, created_at, updated_at) VALUES
  (1, '[]', '{"status":"in_progress","operation":"database-start","type_uuid":"pg-uuid","team_id":1}'::jsonb, now() - interval '2 hours', now() - interval '2 hours'),
  (2, '[{"type":"stdout","output":"x","timestamp":1,"batch":1,"order":4}]', '{"status":"queued","operation":"database_import","type_uuid":"pg-uuid","operation_uuid":"op","team_id":1}'::jsonb, now() - interval '3 hours', now() - interval '3 hours'),
  (3, '[]', '{"status":"in_progress","type_uuid":"svc-uuid","team_id":1}'::jsonb, now() - interval '2 hours', now() - interval '2 hours'),
  (4, '[]', '{"status":"in_progress","type_uuid":"app-uuid","operation":"restart","team_id":1}'::jsonb, now() - interval '3 hours', now() - interval '3 hours'),
  (5, '[]', '{"status":"finished","operation":"database-start","type_uuid":"pg-uuid","team_id":1}'::jsonb, now() - interval '3 hours', now() - interval '3 hours'),
  (6, '[]', '{"status":"in_progress","operation":"other","type_uuid":"deleted-svc","team_id":1}'::jsonb, now() - interval '3 hours', now() - interval '3 hours'),
  (7, '[]', '{"status":"in_progress","operation":"database-start","type_uuid":"pg-uuid","team_id":1}'::jsonb, now(), now()),
  (8, '[]', '{"status":"queued","operation":"database_import","type_uuid":"pg-uuid","operation_uuid":"op2","team_id":1}'::jsonb, now(), now()),
  (9, '[]', '{"status":"in_progress","operation":"database_import","type_uuid":"pg-uuid","operation_uuid":"op3","team_id":1}'::jsonb, now() - interval '30 minutes', now() - interval '30 minutes'),
  (10, '[]', '{"status":"in_progress","operation":"database-start","type_uuid":"pg-uuid","team_id":1,"worker_host":"other-host"}'::jsonb, now() - interval '3 hours', now() - interval '3 hours'),
  (11, '[]', '{"status":"queued","operation":"database-start","type_uuid":"pg-uuid","team_id":1}'::jsonb, now() - interval '20 minutes', now() - interval '20 minutes');
"#,
    )
    .execute(tdb.db.pool())
    .await
    .unwrap();
    assert_eq!(jobs.fail_interrupted_resource_activities().await, 4);

    let row1: (String, String, Option<String>, Option<i64>, bool) = sqlx::query_as(
        "SELECT properties->>'status', properties->>'error', properties->>'failed_at', \
                (properties->>'exitCode')::bigint, properties ? 'failed_at' \
         FROM activity_log WHERE id = 1",
    )
    .fetch_one(tdb.db.pool())
    .await
    .unwrap();
    assert_eq!(row1.0, "error");
    assert_eq!(row1.1, "Interrupted by a Coolify restart.");
    assert!(row1.2.is_some_and(|v| v.ends_with("+00:00")));
    assert_eq!(row1.3, Some(1));

    let description1: String =
        sqlx::query_scalar("SELECT description FROM activity_log WHERE id = 1")
            .fetch_one(tdb.db.pool())
            .await
            .unwrap();
    let entries: Vec<serde_json::Value> = serde_json::from_str(&description1).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["type"], "stderr");
    assert_eq!(
        entries[0]["output"],
        "\nInterrupted by a Coolify restart.\n"
    );
    assert_eq!(entries[0]["order"].as_i64(), Some(1));

    let row2: (String, String, Option<String>, bool) = sqlx::query_as(
        "SELECT properties->>'status', properties->>'error', properties->>'stop_requested_at', \
                properties ? 'stop_requested_at' \
         FROM activity_log WHERE id = 2",
    )
    .fetch_one(tdb.db.pool())
    .await
    .unwrap();
    assert_eq!(row2.0, "error");
    assert!(
        row2.1.starts_with("Interrupted by a Coolify restart."),
        "{}",
        row2.1
    );
    assert!(row2.1.contains("The database may be partly restored."));
    assert!(row2.2.is_none() && !row2.3);
    let description2: String =
        sqlx::query_scalar("SELECT description FROM activity_log WHERE id = 2")
            .fetch_one(tdb.db.pool())
            .await
            .unwrap();
    let entries2: Vec<serde_json::Value> = serde_json::from_str(&description2).unwrap();
    assert_eq!(entries2.len(), 2);
    assert_eq!(entries2[1]["order"].as_i64(), Some(5));

    let row3: (String, String) = sqlx::query_as(
        "SELECT properties->>'status', properties->>'error' FROM activity_log WHERE id = 3",
    )
    .fetch_one(tdb.db.pool())
    .await
    .unwrap();
    assert_eq!(
        row3,
        (
            "error".to_owned(),
            "Interrupted by a Coolify restart.".to_owned()
        )
    );

    let untouched: Vec<(i64, String)> = sqlx::query_as(
        "SELECT id, properties->>'status' FROM activity_log \
         WHERE id IN (4, 5, 6, 7, 8, 9, 10) ORDER BY id",
    )
    .fetch_all(tdb.db.pool())
    .await
    .unwrap();
    assert_eq!(
        untouched,
        vec![
            (4, "in_progress".to_owned()),
            (5, "finished".to_owned()),
            (6, "in_progress".to_owned()),
            (7, "in_progress".to_owned()),
            (8, "queued".to_owned()),
            (9, "in_progress".to_owned()),
            (10, "in_progress".to_owned()),
        ]
    );
    // The fresh/silent import activity still blocks a second import of the same database.
    assert!(
        coolify_db::databases::live_operation(&tdb.db, "pg-uuid")
            .await
            .unwrap()
    );
    tdb.drop_db().await;
}

/// Without a hostname startup cannot tell which activity belongs to this instance, so it leaves
/// every row alone. A row owned by the current host is still failed once the host is known.
#[tokio::test]
async fn startup_resource_activity_recovery_abstains_without_a_hostname() {
    let tdb = TestDb::new(SEED).await;
    sqlx::raw_sql(
        r#"
INSERT INTO activity_log (id, description, properties, created_at, updated_at) VALUES
  (1, '[]', '{"status":"in_progress","operation":"database-start","type_uuid":"pg-uuid","team_id":1}'::jsonb, now() - interval '2 hours', now() - interval '2 hours'),
  (2, '[]', '{"status":"in_progress","operation":"database-start","type_uuid":"pg-uuid","team_id":1,"worker_host":"other-host"}'::jsonb, now() - interval '2 hours', now() - interval '2 hours'),
  (3, '[]', '{"status":"in_progress","operation":"database-start","type_uuid":"pg-uuid","team_id":1,"worker_host":"this-host"}'::jsonb, now() - interval '2 hours', now() - interval '2 hours');
"#,
    )
    .execute(tdb.db.pool())
    .await
    .unwrap();
    let now = now();
    assert_eq!(
        coolify_db::startup::fail_interrupted_resource_activities_for_host(&tdb.db, "", now)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        coolify_db::startup::fail_interrupted_resource_activities_for_host(
            &tdb.db,
            "this-host",
            now
        )
        .await
        .unwrap(),
        2
    );
    let rows: Vec<(i64, String)> =
        sqlx::query_as("SELECT id, properties->>'status' FROM activity_log ORDER BY id")
            .fetch_all(tdb.db.pool())
            .await
            .unwrap();
    assert_eq!(
        rows,
        vec![
            (1, "error".to_owned()),
            (2, "in_progress".to_owned()),
            (3, "error".to_owned()),
        ]
    );
    tdb.drop_db().await;
}

/// Non-JSON and non-array descriptions keep their original text when the interruption message is
/// appended.
#[tokio::test]
async fn startup_resource_activity_failure_preserves_non_json_descriptions() {
    let tdb = TestDb::new(SEED).await;
    sqlx::raw_sql(
        r#"
INSERT INTO activity_log (id, description, properties, created_at, updated_at) VALUES
  (1, 'plain legacy log', '{"status":"in_progress","operation":"database-start","type_uuid":"pg-uuid","team_id":1}'::jsonb, now() - interval '2 hours', now() - interval '2 hours'),
  (2, '{"kind":"object"}', '{"status":"in_progress","operation":"database-start","type_uuid":"pg-uuid","team_id":1}'::jsonb, now() - interval '2 hours', now() - interval '2 hours');
"#,
    )
    .execute(tdb.db.pool())
    .await
    .unwrap();
    assert_eq!(
        coolify_db::startup::fail_interrupted_resource_activities_for_host(
            &tdb.db,
            "this-host",
            now()
        )
        .await
        .unwrap(),
        2
    );
    let descriptions: Vec<String> =
        sqlx::query_scalar("SELECT description FROM activity_log ORDER BY id")
            .fetch_all(tdb.db.pool())
            .await
            .unwrap();
    assert!(
        descriptions[0].starts_with("plain legacy log"),
        "{}",
        descriptions[0]
    );
    assert!(descriptions[0].contains("Interrupted by a Coolify restart."));
    assert!(
        descriptions[1].starts_with("{\"kind\":\"object\"}"),
        "{}",
        descriptions[1]
    );
    assert!(descriptions[1].contains("Interrupted by a Coolify restart."));
    tdb.drop_db().await;
}

/// Startup cleanup skips a missing optional table and leaves NULL names alone instead of failing
/// the whole pass.
#[tokio::test]
async fn startup_cleanup_skips_missing_tables_and_null_names() {
    let tdb = TestDb::new(SEED).await;
    sqlx::raw_sql(
        r#"
ALTER TABLE tags ALTER COLUMN name DROP NOT NULL;
INSERT INTO tags (id, uuid, name, team_id) VALUES (2, 'tag-null', NULL, 1);
DROP TABLE standalone_sqlites CASCADE;
"#,
    )
    .execute(tdb.db.pool())
    .await
    .unwrap();
    let report = coolify_db::startup::cleanup_names(&tdb.db, now())
        .await
        .unwrap();
    assert_eq!(report.processed, 19, "{report:?}");
    assert_eq!(report.cleaned, 18, "{report:?}");
    assert_eq!(report.skipped, 0, "{report:?}");
    let null_name: Option<String> = sqlx::query_scalar("SELECT name FROM tags WHERE id = 2")
        .fetch_one(tdb.db.pool())
        .await
        .unwrap();
    assert!(null_name.is_none());
    assert_eq!(name(&tdb.db, "tags", 1).await, "badtag");
    tdb.drop_db().await;
}

/// The environment slash fix tolerates a NULL name and still fixes the other rows.
#[tokio::test]
async fn startup_environment_name_fix_tolerates_null_names() {
    let seed = r#"
INSERT INTO instance_settings (id) VALUES (0);
INSERT INTO teams (id, name) VALUES (1, 'team');
INSERT INTO projects (id, uuid, name, team_id) VALUES (1, 'p', 'P', 1);
"#;
    let tdb = TestDb::new(seed).await;
    sqlx::raw_sql(
        r#"
ALTER TABLE environments ALTER COLUMN name DROP NOT NULL;
INSERT INTO environments (id, uuid, name, project_id) VALUES
  (1, 'e1', NULL, 1),
  (2, 'e2', 'Prod/US', 1);
"#,
    )
    .execute(tdb.db.pool())
    .await
    .unwrap();
    assert_eq!(
        coolify_db::startup::fix_environment_slashes(&tdb.db, now())
            .await
            .unwrap(),
        1
    );
    let names: Vec<(i64, Option<String>)> =
        sqlx::query_as("SELECT id, name FROM environments ORDER BY id")
            .fetch_all(tdb.db.pool())
            .await
            .unwrap();
    assert_eq!(names[0], (1, None));
    assert_eq!(names[1], (2, Some("Prod-US".to_owned())));
    tdb.drop_db().await;
}

/// Database backups abstain when the hostname is empty instead of failing every host's rows.
#[tokio::test]
async fn startup_backup_recovery_abstains_without_a_hostname() {
    let tdb = TestDb::new(SEED).await;
    sqlx::raw_sql(
        r#"
INSERT INTO scheduled_database_backups (id, uuid, team_id, frequency, enabled, database_id, database_type)
  VALUES (90, 'b90', 1, '0 0 * * *', true, 1, 'x');
INSERT INTO scheduled_database_backup_executions
  (id, uuid, scheduled_database_backup_id, status, worker_host, created_at, updated_at) VALUES
  (1, 'legacy', 90, 'running', NULL, now(), now()),
  (2, 'other', 90, 'running', 'other-host', now(), now());
"#,
    )
    .execute(tdb.db.pool())
    .await
    .unwrap();
    assert_eq!(
        coolify_db::startup::fail_interrupted_database_backups(&tdb.db, "", now())
            .await
            .unwrap(),
        0
    );
    let statuses: Vec<String> =
        sqlx::query_scalar("SELECT status FROM scheduled_database_backup_executions ORDER BY id")
            .fetch_all(tdb.db.pool())
            .await
            .unwrap();
    assert_eq!(statuses, vec!["running".to_owned(), "running".to_owned()]);
    tdb.drop_db().await;
}
