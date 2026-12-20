//! Regression tests for safe API error and audit fixes
//! (docs/KNOWN_LIMITATIONS.md lines 59-76).

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::os::unix::fs::PermissionsExt;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::Harness;
use coolify_remote::{Remote, RemoteConfig};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const W: Option<&str> = Some("acme_owner_write");
const R: Option<&str> = Some("acme_owner_read");
const DEL: Option<&str> = Some("acme_owner_delete");

async fn raw_request(
    h: &Harness,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> (StatusCode, axum::http::HeaderMap, String) {
    let mut b = Request::builder().method(method).uri(path);
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    let req = match body {
        Some(v) => b
            .header("Content-Type", "application/json")
            .body(Body::from(v.to_string()))
            .unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let res = h.app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let res_headers = res.headers().clone();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        res_headers,
        String::from_utf8(bytes.to_vec()).unwrap(),
    )
}

async fn create_key_and_server(h: &Harness) -> (String, String, String) {
    let pem = coolify_compat::sshkey::generate(coolify_compat::sshkey::KeyKind::Ed25519).unwrap();
    let key = h
        .call(
            "POST",
            "/api/v1/security/keys",
            W,
            Some(json!({"name": "srv key", "private_key": pem})),
        )
        .await;
    assert_eq!(key.status, 201, "{}", key.body);
    let key_uuid = key.json()["uuid"].as_str().unwrap().to_owned();

    let srv = h
        .call(
            "POST",
            "/api/v1/servers",
            W,
            Some(json!({"name": "srv", "ip": "203.0.113.50", "private_key_uuid": key_uuid})),
        )
        .await;
    assert_eq!(srv.status, 201, "{}", srv.body);
    let server_uuid = srv.json()["uuid"].as_str().unwrap().to_owned();

    sqlx::query(
        "UPDATE server_settings SET is_reachable = true, is_usable = true, docker_version = '29.1.3' \
         WHERE server_id = (SELECT id FROM servers WHERE uuid = $1)",
    )
    .bind(&server_uuid)
    .execute(h.tdb.db.pool())
    .await
    .unwrap();

    let proj = h
        .call("POST", "/api/v1/projects", W, Some(json!({"name": "Proj"})))
        .await;
    assert_eq!(proj.status, 201, "{}", proj.body);
    let project_uuid = proj.json()["uuid"].as_str().unwrap().to_owned();
    (key_uuid, server_uuid, project_uuid)
}

/// `DELETE /{applications,databases,services}/{uuid}/envs/bulk` treats `bulk` as an `env_uuid`
/// (answering 404 when no variable has uuid `bulk`), while preserving `delete` ability checks
/// and keeping `PATCH .../envs/bulk` intact.
#[tokio::test]
async fn delete_envs_bulk_treats_bulk_as_env_uuid() {
    let h = Harness::new().await;
    let (_key, server_uuid, project_uuid) = create_key_and_server(&h).await;

    let app_res = h
        .call(
            "POST",
            "/api/v1/applications/public",
            W,
            Some(json!({
                "project_uuid": project_uuid,
                "server_uuid": server_uuid,
                "environment_name": "production",
                "git_repository": "https://example.test/org/repo",
                "git_branch": "main",
                "build_pack": "nixpacks",
                "ports_exposes": "3000",
                "instant_deploy": false
            })),
        )
        .await;
    assert_eq!(app_res.status, 201, "{}", app_res.body);
    let app_uuid = app_res.json()["uuid"].as_str().unwrap().to_owned();

    let db_res = h
        .call(
            "POST",
            "/api/v1/databases/postgresql",
            W,
            Some(json!({
                "server_uuid": server_uuid,
                "project_uuid": project_uuid,
                "environment_name": "production",
                "name": "bulk test db"
            })),
        )
        .await;
    assert_eq!(db_res.status, 201, "{}", db_res.body);
    let db_uuid = db_res.json()["uuid"].as_str().unwrap().to_owned();

    let svc_uuid = "svcbulktest00000000000001";
    sqlx::query(
        "INSERT INTO services (uuid, name, environment_id, server_id, destination_id, destination_type, \
         docker_compose_raw) \
         SELECT $1, 'svc', e.id, s.id, d.id, 'App\\Models\\StandaloneDocker', '' \
         FROM environments e \
         JOIN projects p ON p.id = e.project_id \
         JOIN servers s ON s.uuid = $2 \
         JOIN standalone_dockers d ON d.server_id = s.id \
         WHERE p.uuid = $3 LIMIT 1",
    )
    .bind(svc_uuid)
    .bind(&server_uuid)
    .bind(&project_uuid)
    .execute(h.tdb.db.pool())
    .await
    .unwrap();

    for path in [
        format!("/api/v1/applications/{app_uuid}/envs/bulk"),
        format!("/api/v1/databases/{db_uuid}/envs/bulk"),
        format!("/api/v1/services/{svc_uuid}/envs/bulk"),
    ] {
        // Without `delete` ability, refused with 403.
        let denied = h.call("DELETE", &path, R, None).await;
        assert_eq!(denied.status, 403, "{path}: {}", denied.body);

        // With `delete` ability, treats `bulk` as env_uuid -> 404.
        h.call("DELETE", &path, DEL, None)
            .await
            .assert(404, r#"{"message":"Environment variable not found."}"#);
    }

    // UI bridge routes behave identically.
    let (cookie, csrf) = h.ui_login("alice@example.test").await;
    for path in [
        format!("/ui/api/v1/applications/{app_uuid}/envs/bulk"),
        format!("/ui/api/v1/databases/{db_uuid}/envs/bulk"),
        format!("/ui/api/v1/services/{svc_uuid}/envs/bulk"),
    ] {
        let r = h
            .request(
                "DELETE",
                &path,
                &[("cookie", &cookie), ("x-csrf-token", &csrf)],
                None,
            )
            .await;
        r.assert(404, r#"{"message":"Environment variable not found."}"#);
    }

    // PATCH .../envs/bulk still works as before.
    let patched = h
        .call(
            "PATCH",
            &format!("/api/v1/applications/{app_uuid}/envs/bulk"),
            W,
            Some(json!({"data": [{"key": "APP_ENV", "value": "production"}]})),
        )
        .await;
    assert_eq!(patched.status, 201, "{}", patched.body);

    h.finish().await;
}

/// `POST /api/v1/servers/{uuid}/validate` writes an `api.server.validated` row to `audit_events`.
#[tokio::test]
async fn validate_server_writes_audit_event() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let bin = root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::fs::write(bin.join("ssh"), "#!/bin/sh\ncat >/dev/null\necho ok\n").unwrap();
    std::fs::set_permissions(bin.join("ssh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = RemoteConfig::new(root.join("data"));
    cfg.ssh_binary = bin.join("ssh");
    let h = Harness::with_remote(Remote::new(cfg).unwrap()).await;
    let (_key, server_uuid, _proj) = create_key_and_server(&h).await;

    h.call(
        "POST",
        &format!("/api/v1/servers/{server_uuid}/validate"),
        W,
        Some(json!({"install": false})),
    )
    .await
    .assert(201, r#"{"message":"Validation started."}"#);

    type AuditRow = (
        Option<i64>,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        String,
    );
    let rows = sqlx::query_as::<_, AuditRow>(
        "SELECT team_id, event, source, level, resource_type, resource_uuid, resource_name, metadata::text \
         FROM audit_events WHERE event = 'api.server.validated'",
    )
    .fetch_all(h.tdb.db.pool())
    .await
    .unwrap();
    assert_eq!(rows.len(), 1, "expected one api.server.validated audit row");
    let (team_id, event, source, level, res_type, res_uuid, res_name, meta_text) = &rows[0];
    assert_eq!(*team_id, Some(1));
    assert_eq!(event, "api.server.validated");
    assert_eq!(source, "api");
    assert_eq!(level, "info");
    assert_eq!(res_type.as_deref(), Some("server"));
    assert_eq!(res_uuid.as_deref(), Some(server_uuid.as_str()));
    assert_eq!(res_name.as_deref(), Some("srv"));
    let meta: Value = serde_json::from_str(meta_text).unwrap();
    assert_eq!(meta["team_id"], 1);
    assert_eq!(meta["server_uuid"], server_uuid);
    assert_eq!(meta["server_name"], "srv");
    assert_eq!(meta["install"], false);

    h.finish().await;
}

/// Unauthenticated API requests write `api.auth.unauthenticated` to `audit_events` (including on
/// `/api/v1/disable`) and deduplicate per database and fingerprint.
#[tokio::test]
async fn unauthenticated_api_requests_audit_and_deduplicate_per_db() {
    let h1 = Harness::new().await;
    h1.call("GET", "/api/v1/servers", None, None)
        .await
        .assert(401, r#"{"message":"Unauthenticated."}"#);
    h1.call("GET", "/api/v1/servers", None, None)
        .await
        .assert(401, r#"{"message":"Unauthenticated."}"#);

    let count1: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_events WHERE event = 'api.auth.unauthenticated'",
    )
    .fetch_one(h1.tdb.db.pool())
    .await
    .unwrap();
    assert_eq!(count1, 1);

    // A second isolated database gets its own deduplication namespace, and `/api/v1/disable`
    // records unauthenticated attempts as well.
    let h2 = Harness::new().await;
    h2.call("POST", "/api/v1/disable", None, None)
        .await
        .assert(401, r#"{"message":"Unauthenticated."}"#);
    let count2: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_events WHERE event = 'api.auth.unauthenticated'",
    )
    .fetch_one(h2.tdb.db.pool())
    .await
    .unwrap();
    assert_eq!(count2, 1);

    h1.finish().await;
    h2.finish().await;
}

/// Non-string values on string fields report `string` alongside `min`, `max`, and `regex`
/// failures, matching Laravel's validator.
#[tokio::test]
async fn non_string_values_report_string_and_constraint_errors() {
    let h = Harness::new().await;

    // 12 has string length 2 (< 3) and matches NAME_PATTERN.
    let r = h
        .call("POST", "/api/v1/projects", W, Some(json!({"name": 12})))
        .await;
    assert_eq!(r.status, 422, "{}", r.body);
    assert_eq!(
        r.json()["errors"]["name"],
        json!([
            "The name field must be a string.",
            "The name must be at least 3 characters."
        ])
    );

    // `true` has php string "1" (len 1 < 3) and fails regex (non-string, non-number).
    let r = h
        .call("POST", "/api/v1/projects", W, Some(json!({"name": true})))
        .await;
    assert_eq!(r.status, 422, "{}", r.body);
    assert_eq!(
        r.json()["errors"]["name"],
        json!([
            "The name field must be a string.",
            "The name must be at least 3 characters.",
            "The name may only contain letters (including Unicode), numbers, spaces, and these characters: - _ . / @ & ( ) # , : +"
        ])
    );

    // Doppler integration token with non-string token reports both string and regex format errors.
    let r = h
        .call(
            "POST",
            "/api/v1/security/integration-tokens",
            W,
            Some(json!({
                "provider": "doppler",
                "name": "my-doppler",
                "token": 123,
                "capabilities": ["secrets"]
            })),
        )
        .await;
    assert_eq!(r.status, 422, "{}", r.body);
    assert_eq!(
        r.json()["errors"]["token"],
        json!([
            "The token field must be a string.",
            "The token field format is invalid."
        ])
    );

    h.finish().await;
}

/// Missing `/project/{uuid}/icon` and unknown `/files/download/{token}` return an HTML 404 page
/// for browser/non-JSON clients, and JSON 404 when `Accept: application/json` is sent.
#[tokio::test]
async fn project_icon_and_file_download_404_negotiate_html_and_json() {
    let h = Harness::new().await;
    let (cookie, _csrf) = h.ui_login("alice@example.test").await;

    for path in [
        "/project/missing-project-uuid/icon",
        "/files/download/nonexistent-download-token",
    ] {
        // Default / browser Accept -> HTML 404 page with strict security headers.
        let (status, headers, body) = raw_request(
            &h,
            "GET",
            path,
            &[
                ("cookie", &cookie),
                ("accept", "text/html,application/xhtml+xml,*/*;q=0.8"),
            ],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
        let ctype = headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert!(
            ctype.starts_with("text/html"),
            "{path}: expected text/html, got {ctype}"
        );
        assert_eq!(
            headers
                .get("x-content-type-options")
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        assert!(body.contains("<!DOCTYPE html>"), "{path}: {body}");
        assert!(body.contains("404"), "{path}: {body}");

        // Explicit JSON Accept -> JSON 404.
        let (status, headers, body) = raw_request(
            &h,
            "GET",
            path,
            &[("cookie", &cookie), ("accept", "application/json")],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
        let ctype = headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        assert_eq!(ctype, "application/json", "{path}");
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert!(parsed.get("message").is_some(), "{path}: {body}");
    }

    h.finish().await;
}
