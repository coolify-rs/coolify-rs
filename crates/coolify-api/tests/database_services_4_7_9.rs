//! Database and service gaps of the base/services slice:
//! connection URLs carry the SSL parameters in the API and on the database page, and the
//! Service Domains page suggests the www/non-www counterpart of a configured domain.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::Harness;
use serde_json::{Value, json};

const ROOT: Option<&str> = Some("acme_owner_root");

const SERVER_FIXTURE: &str = r#"
INSERT INTO private_keys (id, uuid, name, private_key, team_id) VALUES (900, 'pk', 'k', 'x', 1);
INSERT INTO servers (id, uuid, name, ip, port, team_id, private_key_id) VALUES (900, 'srv-a', 'alpha', '203.0.113.9', 22, 1, 900);
INSERT INTO standalone_dockers (id, name, uuid, network, server_id) VALUES (910, 'coolify', 'dest-a', 'coolify', 900);
INSERT INTO projects (id, uuid, name, team_id, created_at, updated_at) VALUES (800, 'proj', 'Web', 1, now(), now());
INSERT INTO environments (id, uuid, name, project_id, created_at, updated_at) VALUES (810, 'env', 'production', 800, now(), now());
"#;

const SERVICE_FIXTURE: &str = r#"
INSERT INTO projects (id, uuid, name, team_id, created_at, updated_at) VALUES (800, 'proj', 'Web', 1, now(), now());
INSERT INTO environments (id, uuid, name, project_id, created_at, updated_at) VALUES (810, 'env', 'production', 800, now(), now());
INSERT INTO services (id, uuid, name, environment_id, docker_compose_raw, created_at, updated_at) VALUES
  (850, 'svc-1', 'stack', 810, 'services:
  web:
    image: nginx
', now(), now());
INSERT INTO service_applications (id, uuid, name, fqdn, service_id, redirect, created_at, updated_at) VALUES
  (860, 'sa-1', 'web', 'https://example.com', 850, 'both', now(), now()),
  (861, 'sa-2', 'shop', 'https://www.shop.example.com', 850, 'non-www', now(), now()),
  (862, 'sa-3', 'local', 'http://127.0.0.1:3000', 850, 'both', now(), now()),
  (863, 'sa-4', 'blog', 'https://blog.example.com', 850, 'www', now(), now());
"#;

#[tokio::test]
async fn connection_urls_include_ssl_parameters_in_api_and_ui() {
    let h = Harness::with_extra_sql(SERVER_FIXTURE).await;
    let body = json!({
        "server_uuid": "srv-a",
        "project_uuid": "proj",
        "environment_name": "production",
        "name": "orders",
    });
    let r = h
        .call("POST", "/api/v1/databases/postgresql", ROOT, Some(body))
        .await;
    assert_eq!(r.status, 201, "{}", r.body);
    let uuid = r.json()["uuid"].as_str().unwrap().to_owned();

    // Without SSL the URLs stay exactly as before.
    let show = h
        .get(&format!("/api/v1/databases/{uuid}"), "acme_owner_root")
        .await
        .json();
    assert!(
        show["internal_db_url"]
            .as_str()
            .unwrap()
            .ends_with(&format!("@{uuid}:5432/postgres")),
        "{}",
        show["internal_db_url"]
    );
    assert!(show["external_db_url"].is_null());

    // Enable SSL with certificate verification and make the database public.
    sqlx::query(
        "UPDATE standalone_postgresqls SET enable_ssl = true, ssl_mode = 'verify-full', \
         is_public = true, public_port = 15432 WHERE uuid = $1",
    )
    .bind(&uuid)
    .execute(h.tdb.db.pool())
    .await
    .unwrap();

    let show = h
        .get(&format!("/api/v1/databases/{uuid}"), "acme_owner_root")
        .await
        .json();
    let suffix = "?sslmode=verify-full&sslrootcert=/etc/ssl/certs/coolify-ca.crt";
    assert!(
        show["internal_db_url"]
            .as_str()
            .unwrap()
            .ends_with(&format!("@{uuid}:5432/postgres{suffix}")),
        "{}",
        show["internal_db_url"]
    );
    assert!(
        show["external_db_url"]
            .as_str()
            .unwrap()
            .ends_with(&format!("@203.0.113.9:15432/postgres{suffix}")),
        "{}",
        show["external_db_url"]
    );

    // The database page reads the record through the session bridge; it receives the same URLs.
    let (cookie, _) = h.ui_login("alice@example.test").await;
    let ui = h
        .request(
            "GET",
            &format!("/ui/api/v1/databases/{uuid}"),
            &[("cookie", &cookie)],
            None,
        )
        .await;
    assert_eq!(ui.status, 200, "{}", ui.body);
    let record = ui.json();
    assert_eq!(record["internal_db_url"], show["internal_db_url"]);
    assert_eq!(record["external_db_url"], show["external_db_url"]);

    // A mode without a custom CA only appends its sslmode.
    sqlx::query("UPDATE standalone_postgresqls SET ssl_mode = 'require' WHERE uuid = $1")
        .bind(&uuid)
        .execute(h.tdb.db.pool())
        .await
        .unwrap();
    let show = h
        .get(&format!("/api/v1/databases/{uuid}"), "acme_owner_root")
        .await
        .json();
    assert!(
        show["internal_db_url"]
            .as_str()
            .unwrap()
            .ends_with(&format!("@{uuid}:5432/postgres?sslmode=require")),
        "{}",
        show["internal_db_url"]
    );
    h.finish().await;
}

#[tokio::test]
async fn service_domains_suggest_www_and_non_www_counterparts() {
    let h = Harness::with_extra_sql(SERVICE_FIXTURE).await;
    let (cookie, _) = h.ui_login("alice@example.test").await;
    let r = h
        .request(
            "GET",
            "/ui/services/svc-1/domains",
            &[("cookie", &cookie)],
            None,
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = r.json();
    let rows = v["rows"].as_array().unwrap();
    let row = |url: &str| {
        rows.iter()
            .find(|row| row["url"] == url)
            .unwrap_or_else(|| panic!("missing row {url}: {v}"))
    };

    // Configured rows keep the previous shape and are marked as configured.
    let configured = row("https://example.com");
    assert_eq!(configured["is_suggested"], false);
    assert_eq!(configured["suggested_for"], Value::Null);
    assert_eq!(configured["suggestion_label"], Value::Null);
    assert_eq!(configured["needs_force_add"], false);

    // Direction "both": the missing counterpart is a plain pair suggestion.
    let www = row("https://www.example.com");
    assert_eq!(www["service_application_id"], 860);
    assert_eq!(www["is_suggested"], true);
    assert_eq!(www["suggested_for"], "https://example.com");
    assert_eq!(www["suggestion_role"], "pair");
    assert_eq!(www["suggestion_label"], Value::Null);
    assert_eq!(www["dns_status"], "pending");
    assert_eq!(www["dns_message"], "Not configured yet.");
    assert_eq!(www["needs_force_add"], false);
    assert_eq!(
        rows.iter()
            .filter(|row| row["url"] == "https://www.example.com")
            .count(),
        1
    );

    // Direction non-www: the suggested apex is the canonical host.
    let apex = row("https://shop.example.com");
    assert_eq!(apex["service_application_id"], 861);
    assert_eq!(apex["is_suggested"], true);
    assert_eq!(apex["suggested_for"], "https://www.shop.example.com");
    assert_eq!(apex["suggestion_role"], "canonical");
    assert_eq!(apex["suggestion_label"], Value::Null);

    // Direction www: the suggested www host is the canonical host.
    let canonical_www = row("https://www.blog.example.com");
    assert_eq!(canonical_www["service_application_id"], 863);
    assert_eq!(canonical_www["is_suggested"], true);
    assert_eq!(canonical_www["suggested_for"], "https://blog.example.com");
    assert_eq!(canonical_www["suggestion_role"], "canonical");
    assert_eq!(canonical_www["suggestion_label"], Value::Null);

    // IP hosts have no www counterpart.
    assert_eq!(
        rows.iter()
            .filter(|row| row["service_application_id"] == 862)
            .count(),
        1
    );
    h.finish().await;
}
