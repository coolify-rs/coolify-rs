//! Onboarding (`Boarding\Index`) model mutation audits: the changed attributes of created
//! records, the server metadata and proxy updates, and the team's finished boarding flag.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::os::unix::fs::PermissionsExt as _;

use common::Harness;
use coolify_compat::Encrypter;
use coolify_compat::sshkey::{KeyKind, generate, inspect};
use coolify_remote::{Remote, RemoteConfig};
use serde_json::{Value, json};

const FAKE_SSH: &str = r#"#!/bin/sh
script=$(cat)
case "$script" in
  *"ls /"*) echo bin ;;
  *"docker version|head"*) echo 27.5.1 ;;
  *"command -v "*) echo /usr/bin/tool ;;
  *"docker inspect"*) echo '{"State":{"Status":"running"}}' ;;
  *) : ;;
esac
"#;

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

    async fn action(&self, action: &str, values: Value) -> common::Resp {
        self.h
            .request(
                "POST",
                "/ui/onboarding",
                &[("cookie", &self.cookie), ("x-csrf-token", &self.csrf)],
                Some(json!({"action": action, "values": values})),
            )
            .await
    }
}

/// The latest audit event's decrypted `changes`, by event name.
async fn latest_changes(h: &Harness, event: &str) -> Value {
    let raw: Option<String> = sqlx::query_scalar(
        "SELECT changes FROM audit_events WHERE event = $1 ORDER BY id DESC LIMIT 1",
    )
    .bind(event)
    .fetch_optional(h.tdb.db.pool())
    .await
    .unwrap()
    .flatten();
    let raw = raw.unwrap_or_else(|| panic!("no changes for {event}"));
    serde_json::from_str(
        &Encrypter::new(common::APP_KEY)
            .unwrap()
            .decrypt_string(&raw)
            .unwrap(),
    )
    .unwrap()
}

fn keys(value: &Value) -> Vec<String> {
    value.as_object().unwrap().keys().cloned().collect()
}

#[tokio::test]
async fn created_records_record_their_changes_and_private_keys_never_do() {
    let h = Harness::new().await;
    let alice = Ui::login(&h, "alice@example.test").await;
    let pem = generate(KeyKind::Ed25519).unwrap();
    let fingerprint = inspect(&pem).unwrap().fingerprint;

    let r = alice
        .action(
            "savePrivateKey",
            json!({
                "privateKeyName": "<b>Backup</b> key",
                "privateKeyDescription": "<i>Used</i> for backups",
                "privateKey": pem,
            }),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let created = r.json()["created_private_key"].as_i64().unwrap();
    let changes = latest_changes(&h, "ui.private_key.created").await;
    assert_eq!(keys(&changes), vec!["name", "description", "fingerprint"]);
    assert_eq!(changes["name"], json!({"old": null, "new": "Backup key"}));
    assert_eq!(
        changes["description"],
        json!({"old": null, "new": "Used for backups"})
    );
    assert_eq!(
        changes["fingerprint"],
        json!({"old": null, "new": fingerprint})
    );
    assert!(!changes.to_string().contains("PRIVATE KEY"));

    let r = alice
        .action(
            "saveServer",
            json!({
                "remoteServerName": "Web 1",
                "remoteServerDescription": "Primary",
                "remoteServerHost": "203.0.113.50",
                "remoteServerPort": 2222,
                "remoteServerUser": "deploy",
                "privateKeyId": created,
            }),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let server_changes = latest_changes(&h, "ui.server.created").await;
    assert_eq!(
        keys(&server_changes),
        vec!["name", "ip", "port", "user", "description"]
    );
    assert_eq!(server_changes["name"]["new"], "Web 1");
    assert_eq!(server_changes["ip"]["new"], "203.0.113.50");
    assert_eq!(server_changes["port"]["new"], 2222);
    assert_eq!(server_changes["user"]["new"], "deploy");
    assert_eq!(server_changes["description"]["new"], "Primary");
    for field in ["name", "ip", "port", "user", "description"] {
        assert_eq!(server_changes[field]["old"], Value::Null);
    }

    let rows: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT resource_name, changes FROM audit_events \
         WHERE event = 'ui.shared_environment_variable.created' ORDER BY id",
    )
    .fetch_all(h.tdb.db.pool())
    .await
    .unwrap();
    assert_eq!(rows.len(), 2);
    for (i, expected) in ["COOLIFY_SERVER_UUID", "COOLIFY_SERVER_NAME"]
        .into_iter()
        .enumerate()
    {
        assert_eq!(rows[i].0, expected);
        let raw = rows[i].1.as_deref().unwrap();
        let changes: Value = serde_json::from_str(
            &Encrypter::new(common::APP_KEY)
                .unwrap()
                .decrypt_string(raw)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(keys(&changes), vec!["key", "type", "is_literal"]);
        assert_eq!(changes["key"], json!({"old": null, "new": expected}));
        assert_eq!(changes["type"], json!({"old": null, "new": "server"}));
        assert_eq!(changes["is_literal"], json!({"old": null, "new": true}));
    }

    let r = alice.action("createNewProject", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(
        latest_changes(&h, "ui.project.created").await,
        json!({"name": {"old": null, "new": "My first project"}})
    );
    assert_eq!(
        latest_changes(&h, "ui.environment.created").await,
        json!({"name": {"old": null, "new": "production"}})
    );

    sqlx::query("UPDATE teams SET show_boarding = true WHERE id = 1")
        .execute(h.tdb.db.pool())
        .await
        .unwrap();
    let r = alice.action("skipBoarding", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let team = latest_changes(&h, "ui.team.updated").await;
    assert_eq!(team["show_boarding"], json!({"old": true, "new": false}));
    h.finish().await;
}

#[tokio::test]
async fn validating_a_server_audits_metadata_the_running_proxy_and_the_selected_proxy() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let ssh = root.join("fake-ssh");
    std::fs::write(&ssh, FAKE_SSH).unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = RemoteConfig::new(root.join("data"));
    cfg.ssh_binary = ssh;
    let h = Harness::with_remote(Remote::new(cfg).unwrap()).await;
    let alice = Ui::login(&h, "alice@example.test").await;
    let pem = generate(KeyKind::Ed25519).unwrap();

    let r = alice
        .action(
            "savePrivateKey",
            json!({
                "privateKeyName": "Onboarding key",
                "privateKeyDescription": "Created by test",
                "privateKey": pem,
            }),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let key = r.json()["created_private_key"].as_i64().unwrap();
    let r = alice
        .action(
            "saveServer",
            json!({
                "remoteServerName": "Remote 1",
                "remoteServerDescription": null,
                "remoteServerHost": "203.0.113.60",
                "remoteServerPort": 22,
                "remoteServerUser": "root",
                "privateKeyId": key,
            }),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let server = r.json()["selected_server"].as_i64().unwrap();

    let r = alice
        .action("validateServer", json!({"serverId": server}))
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["state"], "create-project", "{}", r.body);

    let rows: Vec<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT metadata::text, changes FROM audit_events \
         WHERE event = 'ui.server.updated' ORDER BY id",
    )
    .fetch_all(h.tdb.db.pool())
    .await
    .unwrap();
    let enc = Encrypter::new(common::APP_KEY).unwrap();
    let updates: Vec<(Value, Value)> = rows
        .into_iter()
        .map(|(meta, changes)| {
            let meta: Value = serde_json::from_str(meta.as_deref().unwrap_or("null")).unwrap();
            let changes: Value =
                serde_json::from_str(&enc.decrypt_string(changes.as_deref().unwrap()).unwrap())
                    .unwrap();
            (meta, changes)
        })
        .collect();
    assert_eq!(updates.len(), 3, "{updates:?}");
    // 1. gatherServerMetadata: old null, new collected metadata object.
    assert_eq!(updates[0].0["changed_fields"], json!(["server_metadata"]));
    assert_eq!(updates[0].1["server_metadata"]["old"], Value::Null);
    let metadata = &updates[0].1["server_metadata"]["new"];
    assert!(metadata["collected_at"].is_string(), "{metadata}");
    assert_eq!(metadata["os"], "Unknown");
    // 2. CheckProxy saves the running proxy status before the proxy is selected.
    assert_eq!(updates[1].0["changed_fields"], json!(["proxy"]));
    assert_eq!(updates[1].1["proxy"]["old"], Value::Null);
    assert_eq!(updates[1].1["proxy"]["new"]["status"], "running");
    assert_eq!(updates[1].1["proxy"]["new"]["redirect_enabled"], true);
    // 3. selectProxy(TRAEFIK) updates that proxy and records the old proxy it replaced.
    assert_eq!(updates[2].0["changed_fields"], json!(["proxy"]));
    assert_eq!(updates[2].1["proxy"]["old"]["status"], "running");
    assert_eq!(
        updates[2].1["proxy"]["new"],
        json!({
            "redirect_enabled": true,
            "status": "exited",
            "type": "TRAEFIK",
            "last_saved_settings": null,
            "last_applied_settings": null,
        })
    );
    h.finish().await;
}
