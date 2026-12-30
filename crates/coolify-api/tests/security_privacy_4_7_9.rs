//! Non-regression tests for the security divergences of `docs/KNOWN_LIMITATIONS.md#security`:
//! log drain secrets never reach a member's browser page, and database storage responses do not
//! carry the database relation (its server and proxy configuration) or file content for tokens
//! without `read:sensitive`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::Harness;
use coolify_compat::Encrypter;
use serde_json::{Value, json};

const FIXTURE: &str = r#"
INSERT INTO private_keys (id, uuid, name, private_key, team_id) VALUES
  (900, 'pk', 'k', 'x', 1),
  (901, 'pk-other', 'k', 'x', 2);
INSERT INTO servers (id, uuid, name, ip, port, team_id, private_key_id, proxy) VALUES
  (900, 'srv-a', 'alpha', '203.0.113.9', 22, 1, 900,
   '{"type":"TRAEFIK","status":"running","last_saved_proxy_configuration":{"api":true},"marker":"PROXY-CONFIG-SHOULD-NOT-LEAK"}'),
  (901, 'srv-other', 'theirs', '203.0.113.10', 22, 2, 901, '{}');
INSERT INTO server_settings (server_id, is_reachable, is_usable) VALUES
  (900, true, true), (901, true, false);
INSERT INTO projects (id, uuid, name, team_id, created_at, updated_at) VALUES
  (800, 'proj', 'Web', 1, now(), now());
INSERT INTO environments (id, uuid, name, project_id, created_at, updated_at) VALUES
  (810, 'env', 'production', 800, now(), now());
INSERT INTO standalone_dockers (id, name, uuid, network, server_id) VALUES
  (910, 'coolify', 'dest-a', 'coolify', 900);
INSERT INTO standalone_postgresqls
  (id, uuid, name, postgres_password, environment_id, destination_type, destination_id)
  VALUES (840, 'pg-a', 'main-db', 'DB-SUPER-SECRET-PASSWORD', 810,
          'App\Models\StandaloneDocker', 910);
"#;

const NEW_RELIC_KEY: &str = "nr-license-SECRET-123";
const AXIOM_KEY: &str = "axiom-api-SECRET-456";
const CUSTOM_CONFIG: &str =
    "[INPUT]\n    Name forward\n    Listen 0.0.0.0\n    Port 24224\n[OUTPUT]\n    Name stdout";
const CUSTOM_PARSER: &str = "[PARSER]\n    Name json\n    Format json";

struct Ui<'a> {
    h: &'a Harness,
    cookie: String,
    csrf: String,
}

impl Ui<'_> {
    async fn login<'a>(h: &'a Harness, email: &str) -> Ui<'a> {
        let (cookie, csrf) = h.ui_login(email).await;
        Ui { h, cookie, csrf }
    }

    async fn send(&self, method: &str, path: &str, body: Option<Value>) -> common::Resp {
        self.h
            .request(
                method,
                path,
                &[("cookie", &self.cookie), ("x-csrf-token", &self.csrf)],
                body,
            )
            .await
    }

    async fn get(&self, path: &str) -> Value {
        let r = self.send("GET", path, None).await;
        assert_eq!(r.status, 200, "{path}: {}", r.body);
        r.json()
    }
}

fn drain_body() -> Value {
    json!({
        "is_logdrain_newrelic_enabled": true,
        "logdrain_newrelic_license_key": NEW_RELIC_KEY,
        "logdrain_newrelic_base_uri": "https://log-api.newrelic.com/log/v1",
        "is_logdrain_axiom_enabled": true,
        "logdrain_axiom_dataset_name": "coolify_logs",
        "logdrain_axiom_api_key": AXIOM_KEY,
        "logdrain_axiom_domain": "us-east-1.aws.edge.axiom.co",
        "is_logdrain_custom_enabled": true,
        // The API trims the final newline on input, not the indentation inside the config.
        "logdrain_custom_config": format!("{CUSTOM_CONFIG}\n"),
        "logdrain_custom_config_parser": format!("{CUSTOM_PARSER}\n"),
        "is_logdrain_cloudwatch_enabled": false,
        "logdrain_cloudwatch_region": null,
        "logdrain_cloudwatch_group": null,
        "logdrain_cloudwatch_stream_prefix": null,
    })
}

fn assert_no_log_drain_secrets(text: &str, context: &str) {
    for secret in [NEW_RELIC_KEY, AXIOM_KEY, "Name forward", "Name json"] {
        assert!(
            !text.contains(secret),
            "{context} leaked log drain secret {secret:?}: {text}"
        );
    }
}

/// `docs/KNOWN_LIMITATIONS.md#security`: log drain secrets are not sent to members' browsers.
/// The page keeps the form binding (empty strings), while the API omits the fields for a token
/// without `read:sensitive`; the team admin sees the real values.
#[tokio::test]
async fn log_drain_secrets_are_hidden_from_members_and_non_sensitive_tokens() {
    let h = Harness::with_extra_sql(FIXTURE).await;

    let saved = h
        .call(
            "PATCH",
            "/api/v1/servers/srv-a/log-drains",
            Some("acme_owner_root"),
            Some(drain_body()),
        )
        .await;
    assert_eq!(saved.status, 200, "{}", saved.body);
    assert!(saved.body.contains(NEW_RELIC_KEY), "{}", saved.body);

    // Member's browser page state: every secret field is blank and never present in the body.
    let bob = Ui::login(&h, "bob@example.test").await;
    let r = bob
        .send("GET", "/ui/server-page/srv-a/log-drains", None)
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_no_log_drain_secrets(&r.body, "member UI page");
    let v = r.json();
    for key in [
        "logdrain_newrelic_license_key",
        "logdrain_axiom_api_key",
        "logdrain_custom_config",
        "logdrain_custom_config_parser",
    ] {
        assert_eq!(v[key], "", "member page {key}: {v}");
    }
    // Non-secret drain settings still reach the member's form.
    assert_eq!(
        v["logdrain_newrelic_base_uri"],
        "https://log-api.newrelic.com/log/v1"
    );
    assert_eq!(v["logdrain_axiom_dataset_name"], "coolify_logs");
    assert_eq!(v["is_logdrain_newrelic_enabled"], true);

    // Admin's page still shows the values (and decrypts the custom config).
    let alice = Ui::login(&h, "alice@example.test").await;
    let admin = alice.get("/ui/server-page/srv-a/log-drains").await;
    assert_eq!(admin["logdrain_newrelic_license_key"], NEW_RELIC_KEY);
    assert_eq!(admin["logdrain_axiom_api_key"], AXIOM_KEY);
    assert_eq!(admin["logdrain_custom_config"], CUSTOM_CONFIG);
    assert_eq!(admin["logdrain_custom_config_parser"], CUSTOM_PARSER);

    // API GET: a read token without read:sensitive omits the secret fields entirely; a member
    // token does too. A sensitive token of the owner gets them.
    for token in ["acme_owner_read", "acme_member_read"] {
        let r = h.get("/api/v1/servers/srv-a/log-drains", token).await;
        assert_eq!(r.status, 200, "{token}: {}", r.body);
        assert_no_log_drain_secrets(&r.body, token);
        let v = r.json();
        for key in [
            "logdrain_newrelic_license_key",
            "logdrain_axiom_api_key",
            "logdrain_custom_config",
            "logdrain_custom_config_parser",
        ] {
            assert!(v.get(key).is_none(), "{token} got {key}: {v}");
        }
    }
    let sensitive = h
        .get("/api/v1/servers/srv-a/log-drains", "acme_owner_sensitive")
        .await;
    assert_eq!(sensitive.status, 200, "{}", sensitive.body);
    let v = sensitive.json();
    assert_eq!(v["logdrain_newrelic_license_key"], NEW_RELIC_KEY);
    assert_eq!(v["logdrain_axiom_api_key"], AXIOM_KEY);
    assert_eq!(v["logdrain_custom_config"], CUSTOM_CONFIG);
    assert_eq!(v["logdrain_custom_config_parser"], CUSTOM_PARSER);

    // Another team cannot read the server at all.
    h.get("/api/v1/servers/srv-a/log-drains", "carol_root")
        .await
        .assert(404, r#"{"message":"Server not found."}"#);
    h.finish().await;
}

fn assert_no_storage_database_relation(text: &str, context: &str) {
    for secret in [
        "DB-SUPER-SECRET-PASSWORD",
        "203.0.113.9",
        "PROXY-CONFIG-SHOULD-NOT-LEAK",
        "last_saved_proxy_configuration",
        "sentinel_token",
    ] {
        assert!(
            !text.contains(secret),
            "{context} leaked database/server/proxy data {secret:?}: {text}"
        );
    }
}

fn assert_no_relation_keys(v: &Value, context: &str) {
    let obj = v
        .as_object()
        .unwrap_or_else(|| panic!("{context} is not an object: {v}"));
    for key in [
        "resource",
        "database",
        "server",
        "destination",
        "proxy",
        "environment",
        "project",
    ] {
        assert!(
            !obj.contains_key(key),
            "{context} carries relation {key:?}: {v}"
        );
    }
}

/// `docs/KNOWN_LIMITATIONS.md#security`: database storage responses leave out the database
/// relation upstream serializes (with its server and saved proxy configuration), also for tokens
/// without `read:sensitive`. File content stays masked unless the token may read database secrets.
#[tokio::test]
async fn database_storage_responses_do_not_leak_the_database_relation_or_content() {
    let h = Harness::with_extra_sql(FIXTURE).await;
    let enc = Encrypter::new(common::APP_KEY).unwrap();
    let encrypted = enc.encrypt_string("FILE-SECRET-CONTENT");
    sqlx::query(
        "INSERT INTO local_file_volumes \
           (uuid, fs_path, mount_path, content, resource_type, resource_id, is_directory, is_host_file) \
         VALUES ('file-1', '/data/coolify/databases/pg-a/.env', '/app/.env', $1, \
                 'App\\Models\\StandalonePostgresql', 840, false, false)",
    )
    .bind(encrypted)
    .execute(h.tdb.db.pool())
    .await
    .unwrap();

    // POST and PATCH need write, not read:sensitive.
    let created = h
        .call(
            "POST",
            "/api/v1/databases/pg-a/storages",
            Some("acme_owner_write"),
            Some(json!({"type": "persistent", "name": "data", "mount_path": "/var/lib/data"})),
        )
        .await;
    assert_eq!(created.status, 201, "{}", created.body);
    assert_no_storage_database_relation(&created.body, "POST storage");
    let storage = created.json();
    assert_no_relation_keys(&storage, "POST storage");
    assert_eq!(storage["mount_path"], "/var/lib/data");
    assert_eq!(
        storage["resource_type"],
        "App\\Models\\StandalonePostgresql"
    );
    let uuid = storage["uuid"].as_str().unwrap().to_owned();

    let updated = h
        .call(
            "PATCH",
            "/api/v1/databases/pg-a/storages",
            Some("acme_owner_write"),
            Some(json!({
                "type": "persistent",
                "uuid": uuid,
                "mount_path": "/var/lib/data2",
            })),
        )
        .await;
    assert_eq!(updated.status, 200, "{}", updated.body);
    assert_no_storage_database_relation(&updated.body, "PATCH storage");
    let patched = updated.json();
    assert_no_relation_keys(&patched, "PATCH storage");
    assert_eq!(patched["mount_path"], "/var/lib/data2");

    // PATCHing a file storage without read:sensitive leaves `content` out.
    let file_patch = h
        .call(
            "PATCH",
            "/api/v1/databases/pg-a/storages",
            Some("acme_owner_write"),
            Some(json!({
                "type": "file",
                "uuid": "file-1",
                "mount_path": "/app/.env2",
            })),
        )
        .await;
    assert_eq!(file_patch.status, 200, "{}", file_patch.body);
    assert_no_storage_database_relation(&file_patch.body, "PATCH file storage");
    assert!(
        !file_patch.body.contains("FILE-SECRET-CONTENT"),
        "{}",
        file_patch.body
    );
    let file = file_patch.json();
    assert_no_relation_keys(&file, "PATCH file storage");
    assert!(file.get("content").is_none(), "{file}");

    // GET list for a member read token: no relation and no file content.
    let list = h
        .get("/api/v1/databases/pg-a/storages", "acme_member_read")
        .await;
    assert_eq!(list.status, 200, "{}", list.body);
    assert_no_storage_database_relation(&list.body, "GET storages");
    assert!(!list.body.contains("FILE-SECRET-CONTENT"), "{}", list.body);
    let v = list.json();
    assert_eq!(v["persistent_storages"].as_array().unwrap().len(), 1);
    assert_eq!(v["file_storages"].as_array().unwrap().len(), 1);
    assert_no_relation_keys(&v["persistent_storages"][0], "GET persistent storage");
    assert_no_relation_keys(&v["file_storages"][0], "GET file storage");
    assert!(v["file_storages"][0].get("content").is_none(), "{v}");

    // A sensitive token still sees the file content, without the database relation.
    let sensitive = h
        .get("/api/v1/databases/pg-a/storages", "acme_owner_sensitive")
        .await;
    assert_eq!(sensitive.status, 200, "{}", sensitive.body);
    assert_no_storage_database_relation(&sensitive.body, "GET storages sensitive");
    let v = sensitive.json();
    assert_eq!(v["file_storages"][0]["content"], "FILE-SECRET-CONTENT");
    assert_no_relation_keys(&v["file_storages"][0], "GET file storage sensitive");

    // Another team sees no database.
    h.get("/api/v1/databases/pg-a/storages", "carol_root")
        .await
        .assert(404, r#"{"message":"Database not found."}"#);
    h.finish().await;
}
