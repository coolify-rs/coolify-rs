//! Web UI read models and writes that the REST API has no endpoint for
//! (`/ui/dashboard`, `/ui/projects/{uuid}`, `/ui/keys*`, `/ui/team*`).

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::Harness;
use serde_json::{Value, json};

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

async fn exec(h: &Harness, sql: &str) {
    sqlx::raw_sql(sql).execute(h.tdb.db.pool()).await.unwrap();
}

#[tokio::test]
async fn dashboard_and_project_counts() {
    let h = Harness::new().await;
    let alice = Ui::login(&h, "alice@example.test").await;
    let r = alice
        .send("POST", "/ui/api/v1/projects", Some(json!({"name": "Web"})))
        .await;
    assert_eq!(r.status, 201, "{}", r.body);
    let uuid = r.json()["uuid"].as_str().unwrap().to_string();
    // One live and one trashed service in the production environment.
    exec(
        &h,
        &format!(
            "INSERT INTO services (uuid, name, environment_id, docker_compose_raw) \
             SELECT 's1', 'one', e.id, '' FROM environments e JOIN projects p ON p.id = e.project_id WHERE p.uuid = '{uuid}'"
        ),
    )
    .await;
    exec(
        &h,
        &format!(
            "INSERT INTO services (uuid, name, environment_id, docker_compose_raw, deleted_at) \
             SELECT 's2', 'gone', e.id, '', now() FROM environments e JOIN projects p ON p.id = e.project_id WHERE p.uuid = '{uuid}'"
        ),
    )
    .await;

    let d = alice.get("/ui/dashboard").await;
    let p = d["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["uuid"] == uuid.as_str())
        .unwrap();
    assert_eq!(p["resources"], 1);
    assert_eq!(p["environments"][0]["name"], "production");
    assert_eq!(d["servers"], json!([]));
    assert_eq!(d["private_keys"], 0);
    assert_eq!(d["can_create"], true);

    let page = alice.get(&format!("/ui/projects/{uuid}")).await;
    assert_eq!(page["project"]["name"], "Web");
    assert_eq!(page["environments"][0]["resources"], 1);
    assert!(
        page["projects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|x| x["uuid"] == uuid.as_str())
    );

    // A member reads but cannot create; another team cannot see the project.
    let bob = Ui::login(&h, "bob@example.test").await;
    assert_eq!(bob.get("/ui/dashboard").await["can_create"], false);
    let carol = Ui::login(&h, "carol@example.test").await;
    carol
        .send("GET", &format!("/ui/projects/{uuid}"), None)
        .await
        .assert(404, r#"{"message":"Project not found."}"#);
    // No session, no data.
    assert_eq!(
        h.request("GET", "/ui/dashboard", &[], None).await.status,
        401
    );
    h.finish().await;
}

#[tokio::test]
async fn server_status_labels() {
    let h = Harness::new().await;
    exec(
        &h,
        "INSERT INTO private_keys (id, uuid, name, private_key, team_id) VALUES (900, 'pk', 'k', 'x', 1)",
    )
    .await;
    exec(
        &h,
        "INSERT INTO servers (id, uuid, name, ip, team_id, private_key_id, proxy) VALUES \
         (900, 'a', 'alpha', '10.0.0.1', 1, 900, '{\"type\":\"TRAEFIK\",\"status\":\"exited\"}'), \
         (901, 'b', 'beta', '10.0.0.2', 1, 900, '{}')",
    )
    .await;
    exec(
        &h,
        "INSERT INTO server_settings (server_id, is_reachable, is_usable) VALUES (900, true, true), (901, true, false)",
    )
    .await;
    let alice = Ui::login(&h, "alice@example.test").await;
    let d = alice.get("/ui/dashboard").await;
    let statuses: Vec<(String, String)> = d["servers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["status"].as_str().unwrap().to_string(),
                s["status_type"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    assert_eq!(
        statuses,
        [
            ("Attention required".into(), "warning".into()),
            ("Not ready".into(), "warning".into())
        ]
    );
    assert_eq!(d["private_keys"], 1);
    h.finish().await;
}

#[tokio::test]
async fn keys_generate_list_and_cleanup() {
    let h = Harness::new().await;
    let alice = Ui::login(&h, "alice@example.test").await;
    for kind in ["ed25519", "rsa"] {
        let r = alice
            .send("POST", "/ui/keys/generate", Some(json!({"type": kind})))
            .await;
        assert_eq!(r.status, 201, "{}", r.body);
    }
    alice
        .send("POST", "/ui/keys/generate", Some(json!({"type": "dsa"})))
        .await
        .assert(
            400,
            r#"{"message":"Invalid request.","error":"Invalid private key type."}"#,
        );
    let list = alice.get("/ui/keys").await;
    let keys = list["keys"].as_array().unwrap();
    assert_eq!(keys.len(), 2);
    assert!(
        keys.iter()
            .all(|k| k["description"] == "Created by Coolify")
    );
    assert!(keys.iter().all(|k| k["in_use"] == false));

    // The generated keys are real: the REST API derives their public keys.
    let uuid = keys[0]["uuid"].as_str().unwrap();
    let key = alice.get(&format!("/ui/api/v1/security/keys/{uuid}")).await;
    assert!(key["public_key"].as_str().unwrap().starts_with("ssh-"));

    // A server uses one key; cleanup deletes only the other.
    exec(
        &h,
        &format!(
            "INSERT INTO servers (uuid, name, ip, team_id, private_key_id) \
             SELECT 'srv', 'srv', '10.0.0.9', 1, id FROM private_keys WHERE uuid = '{uuid}'"
        ),
    )
    .await;
    let r = alice
        .send("POST", "/ui/keys/cleanup", Some(json!({})))
        .await;
    r.assert(200, r#"{"deleted":1}"#);
    let left = alice.get("/ui/keys").await;
    assert_eq!(left["keys"].as_array().unwrap().len(), 1);
    assert_eq!(left["keys"][0]["in_use"], true);

    // Inspect derives the public key of a pasted key, or null.
    let pem = coolify_compat::sshkey::generate(coolify_compat::sshkey::KeyKind::Ed25519).unwrap();
    let r = alice
        .send(
            "POST",
            "/ui/keys/inspect",
            Some(json!({"private_key": pem})),
        )
        .await
        .json();
    assert!(
        r["public_key"]
            .as_str()
            .unwrap()
            .starts_with("ssh-ed25519 ")
    );
    let r = alice
        .send(
            "POST",
            "/ui/keys/inspect",
            Some(json!({"private_key": "nope"})),
        )
        .await;
    // v4.7.5 `Create::validatePrivateKey()` shows `PrivateKey::validationError()` in the form.
    r.assert(
        200,
        r#"{"public_key":null,"error":"The private key is invalid. Paste an unencrypted private key, not a public key or a certificate."}"#,
    );

    // Members cannot generate or clean up.
    let bob = Ui::login(&h, "bob@example.test").await;
    assert_eq!(
        bob.send("POST", "/ui/keys/generate", Some(json!({"type": "rsa"})))
            .await
            .status,
        403
    );
    assert_eq!(
        bob.send("POST", "/ui/keys/cleanup", Some(json!({})))
            .await
            .status,
        403
    );
    h.finish().await;
}

#[tokio::test]
async fn team_settings_update() {
    let h = Harness::new().await;
    let alice = Ui::login(&h, "alice@example.test").await;
    let team = alice.get("/ui/team").await;
    assert_eq!(team["team"]["name"], "Acme");
    assert_eq!(team["team"]["is_mcp_server_enabled"], true);
    assert_eq!(team["members"].as_array().unwrap().len(), 2);
    assert_eq!(team["members"][0]["two_factor"], false);

    let body = |name: &str, twofa: bool| {
        json!({
            "name": name,
            "description": "Docs team",
            "is_mcp_server_enabled": false,
            "is_build_server_fallback_enabled": false,
            "is_two_factor_required": twofa,
        })
    };
    alice
        .send("PATCH", "/ui/team", Some(body("", false)))
        .await
        .assert(
            422,
            r#"{"message":"Validation failed.","errors":{"name":["The Name field is required."]}}"#,
        );
    // Requiring 2FA needs it on the acting account first.
    alice.send("PATCH", "/ui/team", Some(body("Acme", true))).await.assert(
        422,
        r#"{"message":"Enable two-factor authentication on your profile before you require it for the team."}"#,
    );
    let r = alice
        .send("PATCH", "/ui/team", Some(body("Acme Inc", false)))
        .await;
    r.assert(200, r#"{"message":"Team updated."}"#);
    let team = alice.get("/ui/team").await;
    assert_eq!(team["team"]["name"], "Acme Inc");
    assert_eq!(team["team"]["description"], "Docs team");
    assert_eq!(team["team"]["is_build_server_fallback_enabled"], false);
    // The session reflects the new name.
    let info = alice.get("/ui/session").await;
    assert_eq!(info["current_team"]["name"], "Acme Inc");

    let bob = Ui::login(&h, "bob@example.test").await;
    assert_eq!(
        bob.send("PATCH", "/ui/team", Some(body("Mine", false)))
            .await
            .status,
        403
    );
    // Members do not see others' 2FA state.
    assert_eq!(
        bob.get("/ui/team").await["members"][0]["two_factor"],
        Value::Null
    );
    h.finish().await;
}

#[tokio::test]
async fn member_roles_and_removal() {
    let h = Harness::new().await;
    let bob = Ui::login(&h, "bob@example.test").await;
    bob.send(
        "POST",
        "/ui/team/members/1/role",
        Some(json!({"role": "member"})),
    )
    .await
    .assert(
        403,
        r#"{"message":"You are not authorized to perform this action.","error":"Unauthorized"}"#,
    );

    let alice = Ui::login(&h, "alice@example.test").await;
    let r = alice
        .send(
            "POST",
            "/ui/team/members/2/role",
            Some(json!({"role": "admin"})),
        )
        .await;
    r.assert(200, r#"{"message":"Member updated."}"#);
    let role: String =
        sqlx::query_scalar("SELECT role FROM team_user WHERE team_id = 1 AND user_id = 2")
            .fetch_one(h.tdb.db.pool())
            .await
            .unwrap();
    assert_eq!(role, "admin");
    // A promotion keeps the member's tokens for this team (4.5.3); a demotion revokes them
    // (tests/permissions_4_5_3.rs).
    let tokens: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM personal_access_tokens WHERE tokenable_id = 2 AND team_id = '1'",
    )
    .fetch_one(h.tdb.db.pool())
    .await
    .unwrap();
    assert_eq!(tokens, 2);

    // An admin cannot act on an owner.
    let bob = Ui::login(&h, "bob@example.test").await;
    bob.send("DELETE", "/ui/team/members/1", None).await.assert(
        403,
        r#"{"message":"You are not authorized to perform this action."}"#,
    );
    // Removal detaches the member and clears their stored team.
    exec(&h, "UPDATE users SET current_team_id = 1 WHERE id = 2").await;
    alice
        .send("DELETE", "/ui/team/members/2", None)
        .await
        .assert(200, r#"{"message":"Member removed."}"#);
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM team_user WHERE team_id = 1 AND user_id = 2")
            .fetch_one(h.tdb.db.pool())
            .await
            .unwrap();
    assert_eq!(left, 0);
    let current: Option<i64> = sqlx::query_scalar("SELECT current_team_id FROM users WHERE id = 2")
        .fetch_one(h.tdb.db.pool())
        .await
        .unwrap();
    assert_eq!(current, None);
    alice
        .send("DELETE", "/ui/team/members/2", None)
        .await
        .assert(404, r#"{"message":"Member not found."}"#);
    h.finish().await;
}

#[tokio::test]
async fn servers_form_create_list_and_delete() {
    let h = Harness::new().await;
    let alice = Ui::login(&h, "alice@example.test").await;
    let r = alice
        .send(
            "POST",
            "/ui/keys/generate",
            Some(json!({"type": "ed25519"})),
        )
        .await;
    assert_eq!(r.status, 201, "{}", r.body);
    let form = alice.get("/ui/servers/form").await;
    let key_id = form["keys"][0]["id"].as_i64().unwrap();
    assert_eq!(form["name"].as_str().unwrap().split('-').count(), 3);

    // Livewire ByIp messages.
    let r = alice
        .send("POST", "/ui/servers", Some(json!({"name": "web", "ip": "", "user": "", "port": 0, "server_role": "x", "private_key_id": key_id})))
        .await;
    assert_eq!(
        r.json()["errors"],
        json!({
            "ip": ["The IP Address/Domain is required."],
            "user": ["The User field is required."],
            "port": ["The Port field must be between 1 and 65535."],
            "server_role": ["The selected Server Role is invalid."]
        })
    );
    let body = json!({"name": "web", "ip": "10.9.9.9", "user": "root", "port": 22, "server_role": "both", "private_key_id": key_id});
    let r = alice.send("POST", "/ui/servers", Some(body.clone())).await;
    assert_eq!(r.status, 201, "{}", r.body);
    let uuid = r.json()["uuid"].as_str().unwrap().to_string();
    alice.send("POST", "/ui/servers", Some(body)).await.assert(
        422,
        r#"{"message":"A server with this IP\/Domain already exists."}"#,
    );
    // ByIp sets the proxy status before the type, and saves the default role
    // without touching the settings row.
    let (proxy, role_updated): (String, bool) = sqlx::query_as(
        "SELECT s.proxy::text, ss.updated_at > ss.created_at FROM servers s JOIN server_settings ss ON ss.server_id = s.id WHERE s.uuid = $1",
    )
    .bind(&uuid)
    .fetch_one(h.tdb.db.pool())
    .await
    .unwrap();
    assert_eq!(
        proxy,
        r#"{"redirect_enabled":true,"status":"exited","type":"TRAEFIK"}"#
    );
    assert!(!role_updated);

    let list = alice.get("/ui/servers").await;
    let s = &list["servers"][0];
    assert_eq!(s["status"], "Validation required");
    assert_eq!(s["functional"], false);
    assert_eq!(list["confirm"], json!({"text": true, "password": true}));

    // Deleting from the UI asks for the account password.
    alice
        .send(
            "POST",
            &format!("/ui/servers/{uuid}/delete"),
            Some(json!({"password": "nope"})),
        )
        .await
        .assert(422, r#"{"message":"The provided password is incorrect."}"#);
    let bob = Ui::login(&h, "bob@example.test").await;
    assert_eq!(
        bob.send(
            "POST",
            &format!("/ui/servers/{uuid}/delete"),
            Some(json!({"password": common::PASSWORD}))
        )
        .await
        .status,
        403
    );
    alice
        .send(
            "POST",
            &format!("/ui/servers/{uuid}/delete"),
            Some(json!({"password": common::PASSWORD})),
        )
        .await
        .assert(200, r#"{"message":"Server deleted."}"#);
    assert_eq!(alice.get("/ui/servers").await["servers"], json!([]));
    h.finish().await;
}

/// `ActiveDeployments`: the five newest unfinished and the five newest finished deployments of
/// the team's applications, deleted ones included; the finished list reads at most five per app.
#[tokio::test]
async fn dashboard_recent_deployments() {
    let h = Harness::new().await;
    let alice = Ui::login(&h, "alice@example.test").await;
    let r = alice
        .send(
            "POST",
            "/ui/api/v1/projects",
            Some(json!({"name": "Deploys"})),
        )
        .await;
    assert_eq!(r.status, 201, "{}", r.body);
    let uuid = r.json()["uuid"].as_str().unwrap().to_string();
    exec(
        &h,
        &format!(
            "INSERT INTO applications (id, uuid, name, environment_id, build_pack, git_branch, git_repository, \
                                       destination_type, destination_id, deleted_at) \
             SELECT v.id, v.uuid, v.name, e.id, 'dockerfile', 'main', 'r', 'App\\Models\\StandaloneDocker', 0, v.deleted \
               FROM environments e JOIN projects p ON p.id = e.project_id, \
                    (VALUES (901, 'app-a', 'a', NULL::timestamp), (902, 'app-b', 'b', now()::timestamp)) v(id, uuid, name, deleted) \
              WHERE p.uuid = '{uuid}'"
        ),
    )
    .await;
    // App a: eight finished (ids 1..8) and one in progress; deleted app b: two finished, newest.
    exec(
        &h,
        "INSERT INTO application_deployment_queues (id, application_id, deployment_uuid, status, application_name) \
         SELECT i, '901', 'd' || i, 'finished', 'a' FROM generate_series(1, 8) i; \
         INSERT INTO application_deployment_queues (id, application_id, deployment_uuid, status, application_name) VALUES \
           (9, '901', 'd9', 'in_progress', 'a'), (10, '902', 'd10', 'failed', 'b'), (11, '902', 'd11', 'finished', 'b'), \
           (12, '999', 'd12', 'finished', 'elsewhere')",
    )
    .await;
    let v = alice.get("/ui/layout/recent-deployments").await;
    let ids = |k: &str| -> Vec<i64> {
        v[k].as_array()
            .unwrap()
            .iter()
            .map(|d| d["id"].as_i64().unwrap())
            .collect()
    };
    assert_eq!(ids("active"), vec![9]);
    assert_eq!(ids("recent"), vec![11, 10, 8, 7, 6]);
    assert_eq!(v["recent"][0]["application_uuid"], "app-b");
    assert_eq!(v["recent"][0]["project"], "Deploys");
    h.finish().await;
}

/// Cloud tokens, cloud-init scripts and integration tokens pages return 403 for a member
/// (matching upstream `CloudProviderTokenPolicy`, `CloudInitScriptPolicy`, `IntegrationTokenPolicy`).
#[tokio::test]
async fn member_gets_403_on_security_token_and_script_pages() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("index.html"),
        "<!doctype html><html></html>",
    )
    .unwrap();
    let h = Harness::with_ui(dir.path().to_path_buf()).await;
    let alice = Ui::login(&h, "alice@example.test").await;
    let bob = Ui::login(&h, "bob@example.test").await;

    for path in [
        "/security/cloud-tokens",
        "/security/cloud-tokens/tok-uuid",
        "/security/cloud-init-scripts",
        "/security/cloud-init-scripts/scr-uuid",
        "/security/integration-tokens",
    ] {
        assert_eq!(
            alice.send("GET", path, None).await.status,
            200,
            "owner should access {path}"
        );
        assert_eq!(
            bob.send("GET", path, None).await.status,
            403,
            "member should get 403 on {path}"
        );
        assert_eq!(
            h.request("GET", path, &[], None).await.status,
            302,
            "guest should be redirected on {path}"
        );
    }

    for api_path in [
        "/ui/security/cloud-tokens",
        "/ui/security/cloud-init-scripts",
        "/ui/security/integration-tokens",
    ] {
        assert_eq!(
            bob.send("GET", api_path, None).await.status,
            403,
            "member should get 403 on {api_path}"
        );
    }

    h.finish().await;
}

/// `livewire/server/index.blade.php` + `ServerSetting::patchStatus()`:
/// `/ui/servers` returns patch status badges for admins (`viewSecurity`) and hides them from members.
#[tokio::test]
async fn servers_list_includes_patch_badges_for_admins_only() {
    let h = Harness::new().await;
    exec(
        &h,
        "INSERT INTO private_keys (id, uuid, name, private_key, team_id) VALUES (910, 'pk-p', 'k', 'x', 1)",
    )
    .await;
    exec(
        &h,
        "INSERT INTO servers (id, uuid, name, ip, team_id, private_key_id, proxy) VALUES \
         (910, 'p-sec', 'a-sec', '10.1.0.1', 1, 910, '{}'), \
         (911, 'p-upd', 'b-upd', '10.1.0.2', 1, 910, '{}'), \
         (912, 'p-ok', 'c-ok', '10.1.0.3', 1, 910, '{}'), \
         (913, 'p-err', 'd-err', '10.1.0.4', 1, 910, '{}'), \
         (914, 'p-none', 'e-none', '10.1.0.5', 1, 910, '{}')",
    )
    .await;
    exec(
        &h,
        r#"INSERT INTO server_settings (server_id, is_reachable, is_usable, patch_checked_at, patch_check_result, patch_check_error) VALUES
         (910, true, true, '2026-04-01 12:00:00', '{"total_updates":8,"security_updates":5,"reboot_required":true}', NULL),
         (911, true, true, '2026-04-01 12:00:00', '{"total_updates":1,"security_updates":0,"reboot_required":false}', NULL),
         (912, true, true, '2026-04-01 12:00:00', '{"total_updates":0,"security_updates":0,"reboot_required":false}', NULL),
         (913, true, true, '2026-04-01 12:00:00', '{"total_updates":2,"security_updates":1,"reboot_required":true}', 'apt failed'),
         (914, true, true, NULL, NULL, NULL)"#,
    )
    .await;

    let alice = Ui::login(&h, "alice@example.test").await;
    let list = alice.get("/ui/servers").await;
    let by_uuid = |uuid: &str| {
        list["servers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["uuid"] == uuid)
            .unwrap()
            .clone()
    };

    let sec = by_uuid("p-sec");
    assert_eq!(
        sec["patch_badges"],
        json!([
            {"label": "5 security updates", "type": "error"},
            {"label": "Reboot required", "type": "warning"}
        ])
    );
    assert_eq!(
        sec["patch_status"],
        json!({"failed": false, "updates": 8, "security": 5, "reboot_required": true})
    );
    assert!(sec["patch_checked_at"].as_str().is_some());

    assert_eq!(
        by_uuid("p-upd")["patch_badges"],
        json!([{"label": "1 update", "type": "warning"}])
    );
    assert_eq!(
        by_uuid("p-ok")["patch_badges"],
        json!([{"label": "Up to date", "type": "success"}])
    );
    let err = by_uuid("p-err");
    assert_eq!(
        err["patch_badges"],
        json!([{"label": "Patch check failed", "type": "error"}])
    );
    assert_eq!(
        err["patch_status"],
        json!({"failed": true, "updates": 0, "security": 0, "reboot_required": false})
    );
    let none = by_uuid("p-none");
    assert_eq!(none["patch_badges"], json!([]));
    assert!(none["patch_status"].is_null());
    assert!(none["patch_checked_at"].is_null());

    // Members cannot viewSecurity, so patch status is omitted.
    let bob = Ui::login(&h, "bob@example.test").await;
    let bob_list = bob.get("/ui/servers").await;
    for s in bob_list["servers"].as_array().unwrap() {
        assert_eq!(s["patch_badges"], json!([]));
        assert!(s["patch_status"].is_null());
        assert!(s["patch_checked_at"].is_null());
    }

    h.finish().await;
}

/// `Server\Charts::pollData()` & `Project\Shared\Metrics::pollData()`:
/// live refreshes (`poll=1`) are throttled on the server (and refused when `live=0`),
/// while loading a range (no `poll=1`) is never limited.
#[tokio::test]
async fn metrics_live_refresh_is_throttled_on_server() {
    let h = Harness::new().await;
    exec(
        &h,
        "INSERT INTO private_keys (id, uuid, name, private_key, team_id) VALUES (920, 'pk-m', 'k', 'x', 1)",
    )
    .await;
    exec(
        &h,
        "INSERT INTO servers (id, uuid, name, ip, team_id, private_key_id, proxy) VALUES \
         (920, 'srv-m', 'metrics-srv', '10.2.0.1', 1, 920, '{}')",
    )
    .await;
    exec(
        &h,
        "INSERT INTO server_settings (server_id, is_reachable, is_usable, is_metrics_enabled) VALUES (920, true, true, false)",
    )
    .await;

    let alice = Ui::login(&h, "alice@example.test").await;
    // Paused live poll is ignored on the server.
    let paused = alice
        .get("/ui/server-page/srv-m/metrics/data?interval=5&poll=1&live=0")
        .await;
    assert_eq!(paused["throttled"], json!(true));

    // First live poll is allowed; immediate second live poll is throttled.
    let first = alice
        .get("/ui/server-page/srv-m/metrics/data?interval=5&poll=1")
        .await;
    assert!(first.get("throttled").is_none());
    let second = alice
        .get("/ui/server-page/srv-m/metrics/data?interval=5&poll=1")
        .await;
    assert_eq!(second["throttled"], json!(true));

    // Loading a range (without poll=1) is not throttled.
    let range = alice
        .get("/ui/server-page/srv-m/metrics/data?interval=720")
        .await;
    assert!(range.get("throttled").is_none());

    h.finish().await;
}

/// Failed OIDC discovery on `/auth/oidc/redirect` answers a styled 500 error page
/// instead of a bare JSON 500.
#[tokio::test]
async fn oidc_discovery_failure_renders_styled_500_page() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("index.html"),
        "<!doctype html><html><head><title>coolify-rs</title></head><body></body></html>",
    )
    .unwrap();
    let h = Harness::with_ui(dir.path().to_path_buf()).await;
    let secret = coolify_compat::Encrypter::new(common::APP_KEY)
        .unwrap()
        .encrypt_string("oidc-secret");
    exec(
        &h,
        &format!(
            "INSERT INTO oauth_settings (provider, enabled, client_id, client_secret, base_url, created_at, updated_at) \
             VALUES ('oidc', true, 'cid', '{secret}', 'http://insecure.invalid', now(), now()) \
             ON CONFLICT (provider) DO UPDATE SET enabled = true, client_id = 'cid', client_secret = '{secret}', base_url = 'http://insecure.invalid'"
        ),
    )
    .await;

    let res = h.request("GET", "/auth/oidc/redirect", &[], None).await;
    assert_eq!(res.status, 500);
    assert!(
        res.body
            .contains(r#"<meta name="coolify-error-code" content="500">"#),
        "expected SPA shell tagged for 500 error page, got: {}",
        res.body
    );
    assert!(res.csp.is_some());
    h.finish().await;

    // Without ui_dir, still answers a styled HTML 500 error page (not bare JSON).
    let h2 = Harness::new().await;
    exec(
        &h2,
        &format!(
            "INSERT INTO oauth_settings (provider, enabled, client_id, client_secret, base_url, created_at, updated_at) \
             VALUES ('oidc', true, 'cid', '{secret}', 'http://insecure.invalid', now(), now()) \
             ON CONFLICT (provider) DO UPDATE SET enabled = true, client_id = 'cid', client_secret = '{secret}', base_url = 'http://insecure.invalid'"
        ),
    )
    .await;
    let res2 = h2.request("GET", "/auth/oidc/redirect", &[], None).await;
    assert_eq!(res2.status, 500);
    assert!(
        res2.body.contains("Wait, this is not cool..."),
        "expected styled HTML 500 page, got: {}",
        res2.body
    );
    h2.finish().await;
}

/// Server page exposes linked cloud provider status and guards provider refresh / power-on endpoints.
#[tokio::test]
async fn server_cloud_provider_status_and_power_controls() {
    let h = Harness::new().await;
    let enc = coolify_compat::Encrypter::new(common::APP_KEY)
        .unwrap()
        .encrypt_string("tok-secret");
    exec(
        &h,
        &format!(
            "INSERT INTO private_keys (id, uuid, name, private_key, team_id) VALUES (930, 'pk-c', 'k', 'x', 1); \
             INSERT INTO cloud_provider_tokens (id, uuid, team_id, provider, token, name, created_at, updated_at) \
             VALUES (930, 'cpt-h', 1, 'hetzner', '{enc}', 'Hetzner Prod', now(), now()); \
             INSERT INTO servers (id, uuid, name, ip, team_id, private_key_id, proxy, cloud_provider_token_id, hetzner_server_id, hetzner_server_status) \
             VALUES (930, 'srv-h', 'hetzner-node', '10.3.0.1', 1, 930, '{{}}', 930, 555, 'off'), \
                    (931, 'srv-plain', 'plain-node', '10.3.0.2', 1, 930, '{{}}', NULL, NULL, NULL); \
             INSERT INTO server_settings (server_id, is_reachable, is_usable) VALUES (930, false, false), (931, true, true)"
        ),
    )
    .await;

    let alice = Ui::login(&h, "alice@example.test").await;
    let list = alice.get("/ui/servers").await;
    let linked = list["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["uuid"] == "srv-h")
        .unwrap();
    assert_eq!(linked["hetzner_server_status"], "off");
    assert_eq!(linked["has_cloud_provider_token"], true);

    let plain = list["servers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["uuid"] == "srv-plain")
        .unwrap();
    assert_eq!(plain["has_cloud_provider_token"], false);

    // A non-admin member cannot trigger power-on.
    let bob = Ui::login(&h, "bob@example.test").await;
    let denied = bob
        .send(
            "POST",
            "/ui/server-page/srv-h/provider/start",
            Some(json!({})),
        )
        .await;
    assert_eq!(denied.status, 422);
    assert_eq!(denied.json()["message"], "This action is unauthorized.");

    // Refreshing provider status only needs server `view` (team member), not update.
    let bob_status = bob
        .send(
            "POST",
            "/ui/server-page/srv-plain/provider/status",
            Some(json!({})),
        )
        .await;
    assert_eq!(bob_status.status, 422);
    assert_eq!(
        bob_status.json()["message"],
        "This server is not associated with a cloud provider or token."
    );
    // Refresh details needs update, so a non-admin member is still refused.
    let bob_details = bob
        .send("POST", "/ui/server-page/srv-plain/details", Some(json!({})))
        .await;
    assert_eq!(bob_details.status, 422);
    assert_eq!(
        bob_details.json()["message"],
        "This action is unauthorized."
    );

    // Unlinked server returns clear error on refresh or power-on.
    let unlinked_status = alice
        .send(
            "POST",
            "/ui/server-page/srv-plain/provider/status",
            Some(json!({})),
        )
        .await;
    assert_eq!(unlinked_status.status, 422);
    let unlinked_start = alice
        .send(
            "POST",
            "/ui/server-page/srv-plain/provider/start",
            Some(json!({})),
        )
        .await;
    assert_eq!(unlinked_start.status, 422);

    h.finish().await;
}

/// `RemembersCanvasView`: a remembered canvas cookie redirects on the server before serving the
/// list page, while `?view=table` keeps the list view.
#[tokio::test]
async fn remembered_canvas_view_redirects_on_server() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("index.html"),
        "<!doctype html><html></html>",
    )
    .unwrap();
    let h = Harness::with_ui(dir.path().to_path_buf()).await;
    let alice = Ui::login(&h, "alice@example.test").await;

    // Without the cookie, /projects renders normally.
    assert_eq!(alice.send("GET", "/projects", None).await.status, 200);

    // With Alice's (user_id=1) canvas cookie, /projects redirects with 302 on the server.
    let combined = format!("{}; coolify_1_projects_view=canvas", alice.cookie);
    let redirected = h
        .request("GET", "/projects", &[("cookie", &combined)], None)
        .await;
    assert_eq!(redirected.status, 302);

    // Explicit ?view=table suppresses the canvas redirect and remembers the list view in a cookie.
    let list_again = h
        .request(
            "GET",
            "/projects?view=table",
            &[("cookie", &combined)],
            None,
        )
        .await;
    assert_eq!(list_again.status, 200);
    assert!(
        list_again
            .set_cookie
            .as_deref()
            .is_some_and(|c| c.contains("coolify_1_projects_view=table")),
        "expected Set-Cookie remembering list view, got: {:?}",
        list_again.set_cookie
    );

    h.finish().await;
}

async fn grant_fixture() -> Harness {
    let h = Harness::new().await;
    let enc = coolify_compat::Encrypter::new(common::APP_KEY).unwrap();
    let env_val = enc.encrypt_serialized("top-secret-env");
    let shared_val = enc.encrypt_string("proj-secret-val");
    exec(
        &h,
        &format!(
            "INSERT INTO private_keys (id, uuid, name, private_key, team_id) VALUES (940, 'pk-g', 'k', 'x', 1); \
             INSERT INTO servers (id, uuid, name, ip, team_id, private_key_id, proxy) \
             VALUES (940, 'srv-g', 'node-g', '10.4.0.1', 1, 940, '{{\"type\":\"TRAEFIK\"}}'); \
             INSERT INTO server_settings (server_id, is_reachable, is_usable) VALUES (940, true, true); \
             INSERT INTO standalone_dockers (id, uuid, name, network, server_id) VALUES (940, 'dst-g', 'd', 'coolify', 940); \
             INSERT INTO projects (id, uuid, name, team_id) VALUES (940, 'prj-g', 'Granted', 1), (941, 'prj-hidden', 'Restricted', 1); \
             INSERT INTO environments (id, uuid, name, project_id) VALUES (940, 'env-g', 'production', 940), (941, 'env-hidden', 'staging', 940), (942, 'env-other', 'production', 941); \
             INSERT INTO applications (id, uuid, name, fqdn, git_repository, git_branch, build_pack, ports_exposes, status, destination_id, destination_type, environment_id, created_at, updated_at) \
             VALUES (940, 'app-g', 'App Granted', 'https://app-g.example.test', 'https://github.com/o/r', 'main', 'nixpacks', '3000', 'running:healthy', 940, 'App\\Models\\StandaloneDocker', 940, now(), now()); \
             INSERT INTO application_settings (application_id) VALUES (940); \
             INSERT INTO services (id, uuid, name, environment_id, server_id, destination_id, destination_type, docker_compose_raw, created_at, updated_at) \
             VALUES (940, 'svc-g', 'Svc Granted', 940, 940, 940, 'App\\Models\\StandaloneDocker', 'services:\n  web:\n    image: nginx\n', now(), now()); \
             INSERT INTO standalone_postgresqls (id, uuid, name, image, status, environment_id, destination_id, destination_type, postgres_user, postgres_password, postgres_db, created_at, updated_at) \
             VALUES (940, 'db-g', 'Db Granted', 'postgres:16', 'running:healthy', 940, 940, 'App\\Models\\StandaloneDocker', 'postgres', '{shared_val}', 'app', now(), now()); \
             INSERT INTO environment_variables (id, uuid, key, value, resourceable_type, resourceable_id, is_preview, created_at, updated_at) \
             VALUES (940, 'ev-g', 'SECRET_KEY', '{env_val}', 'App\\Models\\Application', 940, false, now(), now()); \
             INSERT INTO shared_environment_variables (id, key, value, type, team_id, project_id, created_at, updated_at) \
             VALUES (940, 'SHARED_PROJ_KEY', '{shared_val}', 'project', 1, 940, now(), now()); \
             INSERT INTO shared_environment_variables (id, key, value, type, team_id, created_at, updated_at) \
             VALUES (941, 'SHARED_TEAM_KEY', '{shared_val}', 'team', 1, now(), now())"
        ),
    )
    .await;
    h
}

async fn grant_project(h: &Harness, levels: &[&str]) {
    sqlx::query("UPDATE team_user SET access = $1 WHERE team_id = 1 AND user_id = 2")
        .bind(json!([{"scope":"project", "uuid":"prj-g", "levels": levels}]))
        .execute(h.tdb.db.pool())
        .await
        .unwrap();
}

// A 501 here means the request reached the job dispatcher. This harness has no remote.
#[tokio::test]
async fn preview_deploy_only_cannot_create_or_retag() {
    let h = grant_fixture().await;
    grant_project(&h, &["deploy"]).await;
    exec(&h, "UPDATE applications SET build_pack='dockerimage' WHERE id=940;
        INSERT INTO application_previews (uuid, application_id, pull_request_id, pull_request_html_url, docker_registry_image_tag)
        VALUES ('existing',940,1,'','stable')").await;
    let bob = Ui::login(&h, "bob@example.test").await;
    let path = "/ui/resources/application/app-g/previews/deploy";
    let mut statuses = Vec::new();
    for (pr, tag) in [(1, "stable"), (1, "changed"), (2, "new")] {
        statuses.push(
            bob.send("POST", path, Some(json!({"pull_request_id":pr,"tag":tag})))
                .await
                .status,
        );
    }
    assert_eq!(statuses, [501, 403, 403]);
    let tags: Vec<String> = sqlx::query_scalar(
        "SELECT docker_registry_image_tag FROM application_previews WHERE application_id=940",
    )
    .fetch_all(h.tdb.db.pool())
    .await
    .unwrap();
    assert_eq!(tags, ["stable"]);
    grant_project(&h, &["write"]).await;
    for pr in [1, 2] {
        assert_eq!(
            bob.send(
                "POST",
                path,
                Some(json!({"pull_request_id":pr,"tag":"changed"}))
            )
            .await
            .status,
            501
        );
    }
    let changed: i64 = sqlx::query_scalar("SELECT count(*) FROM application_previews WHERE application_id=940 AND docker_registry_image_tag='changed'").fetch_one(h.tdb.db.pool()).await.unwrap();
    assert_eq!(changed, 2);
    h.finish().await;
}

#[tokio::test]
async fn gpu_refresh_requires_admin_for_every_server() {
    let h = grant_fixture().await;
    grant_project(&h, &["write"]).await;
    let bob = Ui::login(&h, "bob@example.test").await;
    let alice = Ui::login(&h, "alice@example.test").await;
    let path = "/ui/resources/application/app-g/gpus/refresh";
    let advanced = "/ui/resources/application/app-g/advanced";
    assert_eq!(bob.get(advanced).await["can_refresh_gpus"], false);
    assert_eq!(alice.get(advanced).await["can_refresh_gpus"], true);
    let member = bob.send("POST", path, None).await.status;
    assert_eq!(alice.send("POST", path, None).await.status, 501);
    exec(&h, r#"INSERT INTO servers (id,uuid,name,ip,team_id,private_key_id,proxy) VALUES (941,'other-node','other','10.4.0.2',2,940,'{}');
        INSERT INTO standalone_dockers (id,uuid,name,network,server_id) VALUES (941,'dst-other','d','coolify',941);
        INSERT INTO additional_destinations (application_id,server_id,standalone_docker_id) VALUES (940,941,941)"#).await;
    assert_eq!(
        [member, alice.send("POST", path, None).await.status],
        [403, 403]
    );
    h.finish().await;
}

#[tokio::test]
async fn backup_history_cleanup_needs_delete_not_write() {
    let h = grant_fixture().await;
    exec(&h,r#"INSERT INTO local_persistent_volumes (id,uuid,name,mount_path,resource_type,resource_id) VALUES (940,'vol-g','data','/data','App\Models\Application',940);
        INSERT INTO scheduled_volume_backups (uuid,backupable_type,backupable_id,team_id,frequency) VALUES ('backup-g','App\Models\LocalPersistentVolume',940,1,'daily')"#).await;
    let bob = Ui::login(&h, "bob@example.test").await;
    for (level, expected) in [("write", 403), ("delete", 200)] {
        grant_project(&h, &[level]).await;
        let mut statuses = Vec::new();
        for base in [
            "/ui/databases/db-g/backup-executions",
            "/ui/volume-backups/application/app-g/backup-g/executions",
        ] {
            for action in ["cleanup-failed", "cleanup-deleted"] {
                statuses.push(
                    bob.send(
                        "POST",
                        &format!("{base}/{action}"),
                        Some(json!({"password":common::PASSWORD})),
                    )
                    .await
                    .status,
                );
            }
        }
        assert_eq!(statuses, [expected; 4], "{level}");
        let history = bob
            .get("/ui/volume-backups/application/app-g/backup-g/executions")
            .await;
        assert_eq!(history["can_delete"], level == "delete");
    }
    h.finish().await;
}

#[tokio::test]
async fn service_part_restart_requires_write() {
    let h = grant_fixture().await;
    exec(
        &h,
        "INSERT INTO service_applications (uuid,name,service_id) VALUES ('part-g','web',940)",
    )
    .await;
    grant_project(&h, &["deploy"]).await;
    let bob = Ui::login(&h, "bob@example.test").await;
    let path = "/ui/services/svc-g/resources/part-g/restart";
    assert_eq!(bob.send("POST", path, None).await.status, 403);
    grant_project(&h, &["write"]).await;
    assert_eq!(bob.send("POST", path, None).await.status, 501);
    h.finish().await;
}

#[tokio::test]
async fn scheduled_task_deletion_requires_write_and_delete() {
    let h = grant_fixture().await;
    exec(&h,"INSERT INTO scheduled_tasks (uuid,name,command,frequency,application_id,team_id) VALUES ('task-g','nightly','true','0 0 * * *',940,1)").await;
    let bob = Ui::login(&h, "bob@example.test").await;
    let base = "/ui/resources/application/app-g/scheduled-tasks";
    for levels in [&["write"][..], &["delete"], &["write", "delete"]] {
        grant_project(&h, levels).await;
        let allowed = levels.len() == 2;
        let tasks = bob.get(base).await;
        let result = bob.send("DELETE", &format!("{base}/task-g"), None).await;
        assert_eq!(result.status, if allowed { 200 } else { 403 }, "{levels:?}");
        assert_eq!(tasks["can_delete"], allowed);
    }
    h.finish().await;
}

/// Member access grants work on service pages, resource environment variables, storages,
/// scheduled tasks, previews, database backups, project/environment shared variables, and
/// `/ui/session` reports project/environment shared-variable nav visibility accurately.
#[tokio::test]
async fn member_access_grants_apply_across_resource_pages_and_shared_var_nav() {
    let h = grant_fixture().await;

    // 1. Resource-only read:sensitive grant on app-g: can read env values, cannot mutate envs,
    //    and /ui/session hides both project and environment shared-variable nav entries.
    exec(
        &h,
        r#"UPDATE team_user SET access = '[{"scope":"resource","uuid":"app-g","levels":["read:sensitive"]}]' WHERE team_id = 1 AND user_id = 2"#,
    )
    .await;
    let bob = Ui::login(&h, "bob@example.test").await;
    let sess = bob.get("/ui/session").await;
    assert_eq!(sess["current_team"]["covers_whole_team"], false);
    assert_eq!(sess["current_team"]["can_read_project_variables"], false);
    assert_eq!(
        sess["current_team"]["can_read_environment_variables"],
        false
    );

    // The operations picker must not disclose other projects or sibling environments.
    let ops = bob.get("/ui/resources/application/app-g/operations").await;
    assert_eq!(
        ops["projects"],
        json!([{"id": 940, "name": "Granted", "environments": [
            {"id": 940, "name": "production", "project_id": 940}
        ]}])
    );

    let envs = bob.get("/ui/resources/application/app-g/envs").await;
    assert_eq!(envs["can_manage"], false);
    assert_eq!(envs["can_view_sensitive"], true);
    let val = bob.get("/ui/resources/application/app-g/envs/940").await;
    assert_eq!(val["value"], "top-secret-env");
    let add_denied = bob
        .send(
            "POST",
            "/ui/resources/application/app-g/envs",
            Some(json!({"key": "NEW_KEY", "value": "v"})),
        )
        .await;
    assert_eq!(add_denied.status, 403);
    // A resource grant exposes no shared-variable keys beyond the resource itself.
    let available = bob
        .get("/ui/resources/application/app-g/envs/available")
        .await;
    for scope in ["team", "project", "environment", "server"] {
        assert!(
            available[scope].as_array().unwrap().is_empty(),
            "{scope}: {available}"
        );
    }
    // Project and environment shared-variable lists stay empty for a resource-only grant.
    let owners_projects = bob
        .get("/ui/shared-variables/owners?kind=shared-projects")
        .await;
    assert!(
        !owners_projects["projects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["uuid"] == "prj-g"),
        "project without project access must not be listed: {owners_projects}"
    );
    let owners_envs = bob
        .get("/ui/shared-variables/owners?kind=shared-environments")
        .await;
    assert!(
        !owners_envs["projects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["uuid"] == "prj-g"),
        "environment without environment access must not be listed: {owners_envs}"
    );

    // Parent navigation does not imply access to siblings in the same environment.
    for path in [
        "/ui/resources/service/svc-g/operations",
        "/ui/services/svc-g",
        "/ui/databases/db-g/backups",
        "/ui/projects/prj-g/environments/env-hidden/clone",
        "/ui/projects/prj-hidden/environments/env-other/clone",
    ] {
        let response = bob.send("GET", path, None).await;
        assert_eq!(response.status, 404, "{path}");
    }
    let clone = bob.get("/ui/projects/prj-g/environments/env-g/clone").await;
    assert_eq!(clone["can_update"], false);
    assert_eq!(clone["applications"][0]["name"], "App Granted");
    assert_eq!(clone["services"], json!([]));
    assert_eq!(clone["databases"], json!([]));

    exec(
        &h,
        r#"UPDATE team_user SET access = '[{"scope":"resource","uuid":"svc-g","levels":["read"]}]' WHERE team_id = 1 AND user_id = 2"#,
    )
    .await;
    assert_eq!(
        bob.send("GET", "/ui/resources/application/app-g/storages", None)
            .await
            .status,
        404
    );
    assert_eq!(
        bob.send("GET", "/ui/resources/service/svc-g/operations", None)
            .await
            .status,
        200
    );
    assert_eq!(
        bob.send(
            "POST",
            "/ui/services/svc-g/network",
            Some(json!({"connect_to_docker_network": true}))
        )
        .await
        .status,
        403
    );

    // 2. Project-level write grant on prj-g: member can manage service settings, resource envs,
    //    storages, scheduled tasks, previews settings, database backups, and project shared vars,
    //    but STILL cannot edit team shared vars or access terminal/files, and cannot delete
    //    without a delete grant.
    exec(
        &h,
        r#"UPDATE team_user SET access = '[{"scope":"project","uuid":"prj-g","levels":["write"]}]' WHERE team_id = 1 AND user_id = 2"#,
    )
    .await;
    let sess2 = bob.get("/ui/session").await;
    assert_eq!(sess2["current_team"]["can_read_project_variables"], true);
    assert_eq!(
        sess2["current_team"]["can_read_environment_variables"],
        true
    );
    // Shared-variable owner lists are reachable for a restricted member (not team-wide).
    let owners = bob
        .get("/ui/shared-variables/owners?kind=shared-projects")
        .await;
    assert!(
        owners["projects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["uuid"] == "prj-g" && p["variables"] == 1),
        "project with project access must be listed: {owners}"
    );
    // Project variables are available as references, team variables stay hidden.
    let available = bob
        .get("/ui/resources/application/app-g/envs/available")
        .await;
    assert!(
        available["project"]
            .as_array()
            .unwrap()
            .iter()
            .any(|k| k == "SHARED_PROJ_KEY"),
        "{available}"
    );
    assert!(
        !available["team"]
            .as_array()
            .unwrap()
            .iter()
            .any(|k| k == "SHARED_TEAM_KEY"),
        "{available}"
    );
    // Clone page needs write on the project itself.
    assert_eq!(
        bob.get("/ui/projects/prj-g/environments/env-g/clone").await["can_update"],
        true
    );

    // Service page reports write/deploy grants, keeps terminal admin-only, and allows network toggle.
    let svc_page = bob.get("/ui/services/svc-g").await;
    assert_eq!(svc_page["can_update"], true);
    assert_eq!(svc_page["can_deploy"], true);
    assert_eq!(svc_page["can_delete"], false);
    assert_eq!(svc_page["can_access_terminal"], false);
    assert_eq!(
        bob.send(
            "POST",
            "/ui/services/svc-g/network",
            Some(json!({"connect_to_docker_network": true})),
        )
        .await
        .status,
        200
    );
    // File browser remains admin-only.
    assert_eq!(
        bob.send(
            "POST",
            "/ui/resources/service/svc-g/files/load",
            Some(json!({}))
        )
        .await
        .status,
        403
    );

    // Application envs, storages, scheduled tasks, previews settings, and database backups allow write.
    assert_eq!(
        bob.send(
            "POST",
            "/ui/resources/application/app-g/envs",
            Some(json!({"key": "GRANTED_KEY", "value": "ok"})),
        )
        .await
        .status,
        200
    );
    let stor = bob.get("/ui/resources/application/app-g/storages").await;
    assert_eq!(stor["can_update"], true);
    assert_eq!(
        bob.send(
            "POST",
            "/ui/resources/application/app-g/storages/volume",
            Some(json!({"name": "data", "mount_path": "/data"})),
        )
        .await
        .status,
        200
    );
    let tasks = bob
        .get("/ui/resources/application/app-g/scheduled-tasks")
        .await;
    assert_eq!(tasks["can_update"], true);
    assert_eq!(
        bob.send(
            "POST",
            "/ui/resources/application/app-g/scheduled-tasks",
            Some(json!({"name": "Nightly", "command": "echo hi", "frequency": "0 0 * * *", "timeout": 300})),
        )
        .await
        .status,
        200
    );
    let prev = bob.get("/ui/resources/application/app-g/previews").await;
    assert_eq!(prev["can_update"], true);
    assert_eq!(prev["can_deploy"], true);
    assert_eq!(prev["can_delete"], false);
    assert_eq!(
        bob.send(
            "POST",
            "/ui/resources/application/app-g/previews/settings",
            Some(json!({"enabled": true, "public_enabled": false})),
        )
        .await
        .status,
        200
    );
    let backups = bob.get("/ui/databases/db-g/backups").await;
    assert_eq!(backups["can_manage"], true);
    assert_eq!(
        bob.send(
            "POST",
            "/ui/databases/db-g/backups",
            Some(json!({"frequency": "0 0 * * *"})),
        )
        .await
        .status,
        200
    );
    assert_eq!(
        bob.send(
            "POST",
            "/ui/databases/db-g/healthcheck",
            Some(json!({
                "health_check_interval": 5,
                "health_check_timeout": 5,
                "health_check_retries": 3,
                "health_check_start_period": 5,
                "health_check_enabled": true
            })),
        )
        .await
        .status,
        200
    );

    // Project shared variables allow read + write; team shared variables stay forbidden.
    let proj_sv = bob
        .get("/ui/shared-variables/scope?kind=project&uuid=prj-g")
        .await;
    assert_eq!(proj_sv["can_update"], true);
    assert_eq!(proj_sv["can_view_sensitive"], true);
    assert_eq!(
        bob.get("/ui/shared-variables/variable/940").await["value"],
        "proj-secret-val"
    );
    assert_eq!(
        bob.send(
            "POST",
            "/ui/shared-variables/scope/add?kind=project&uuid=prj-g",
            Some(json!({"key": "PROJ_ADDED", "value": "123"})),
        )
        .await
        .status,
        200
    );
    assert_eq!(
        bob.send("GET", "/ui/shared-variables/variable/941", None)
            .await
            .status,
        403
    );

    h.finish().await;
}

/// Environment read grants show the environment shared-variable nav entry and list page,
/// hide the project one, keep server pages behind team-wide access, and keep cloning gated
/// on project write.
#[tokio::test]
async fn environment_grant_controls_shared_variable_nav_and_owners() {
    let h = Harness::new().await;
    exec(
        &h,
        "INSERT INTO projects (id, uuid, name, team_id) VALUES (980, 'prj-980', 'Env Only', 1); \
         INSERT INTO environments (id, uuid, name, project_id) \
         VALUES (980, 'env-980', 'production', 980), (981, 'env-981', 'staging', 980); \
         UPDATE team_user SET access = '[{\"scope\":\"environment\",\"uuid\":\"env-980\",\"levels\":[\"read\"]}]' \
         WHERE team_id = 1 AND user_id = 2",
    )
    .await;

    let bob = Ui::login(&h, "bob@example.test").await;
    let sess = bob.get("/ui/session").await;
    assert_eq!(sess["current_team"]["covers_whole_team"], false);
    assert_eq!(sess["current_team"]["can_read_project_variables"], false);
    assert_eq!(sess["current_team"]["can_read_environment_variables"], true);

    // Projects list excludes the project without project-level read access.
    let owners_projects = bob
        .get("/ui/shared-variables/owners?kind=shared-projects")
        .await;
    assert!(
        !owners_projects["projects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["uuid"] == "prj-980"),
        "{owners_projects}"
    );

    // Environments list includes only the granted environment.
    let owners_envs = bob
        .get("/ui/shared-variables/owners?kind=shared-environments")
        .await;
    let project = owners_envs["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["uuid"] == "prj-980")
        .expect("project with granted environment");
    assert!(project.get("variables").is_none());
    let envs = project["environments"].as_array().unwrap();
    assert_eq!(envs.len(), 1, "{owners_envs}");
    assert_eq!(envs[0]["uuid"], "env-980");

    // The project scope is forbidden; the environment scope is readable but not writable.
    assert_eq!(
        bob.send(
            "GET",
            "/ui/shared-variables/scope?kind=project&uuid=prj-980",
            None
        )
        .await
        .status,
        403
    );
    let env_scope = bob
        .get("/ui/shared-variables/scope?kind=environment&uuid=prj-980&env=env-980")
        .await;
    assert_eq!(env_scope["found"], true);
    assert_eq!(env_scope["can_update"], false);
    assert_eq!(env_scope["can_view_sensitive"], false);

    // Team-level pages still require team-wide access.
    assert_eq!(
        bob.send("GET", "/ui/shared-variables/overview", None)
            .await
            .status,
        403
    );
    assert_eq!(
        bob.send("GET", "/ui/server-page/any/details", None)
            .await
            .status,
        403
    );

    // An environment grant does not allow cloning a project environment: project write is needed.
    let clone = bob
        .get("/ui/projects/prj-980/environments/env-980/clone")
        .await;
    assert_eq!(clone["can_update"], false);

    h.finish().await;
}

/// `/ui/applications/{uuid}/state` returns the pending `configuration_diff` for the "Changes pending"
/// popover/modal and redacts environment variables, commands, and sensitive configuration for
/// members without `read:sensitive`.
#[tokio::test]
async fn application_state_returns_configuration_diff_and_redacts_secrets_for_members() {
    let h = Harness::new().await;
    let enc = coolify_compat::Encrypter::new(common::APP_KEY).unwrap();
    let initial_env = enc.encrypt_serialized("old-secret");
    exec(
        &h,
        &format!(
            "INSERT INTO private_keys (id, uuid, name, private_key, team_id) VALUES (950, 'pk-cfg', 'k', 'x', 1); \
             INSERT INTO servers (id, uuid, name, ip, team_id, private_key_id, proxy) \
             VALUES (950, 'srv-cfg', 'node-cfg', '10.5.0.1', 1, 950, '{{\"type\":\"TRAEFIK\"}}'); \
             INSERT INTO server_settings (server_id, is_reachable, is_usable) VALUES (950, true, true); \
             INSERT INTO standalone_dockers (id, uuid, name, network, server_id) VALUES (950, 'dst-cfg', 'd', 'coolify', 950); \
             INSERT INTO projects (id, uuid, name, team_id) VALUES (950, 'prj-cfg', 'Cfg', 1); \
             INSERT INTO environments (id, uuid, name, project_id) VALUES (950, 'env-cfg', 'production', 950); \
             INSERT INTO applications (id, uuid, name, fqdn, git_repository, git_branch, build_pack, ports_exposes, limits_memory, build_command, status, destination_id, destination_type, environment_id, created_at, updated_at) \
             VALUES (950, 'app-cfg', 'App Cfg', 'https://cfg.example.test', 'https://github.com/o/r', 'main', 'nixpacks', '3000', '256m', 'npm run build', 'running:healthy', 950, 'App\\Models\\StandaloneDocker', 950, now(), now()); \
             INSERT INTO application_settings (application_id) VALUES (950); \
             INSERT INTO environment_variables (id, uuid, key, value, resourceable_type, resourceable_id, is_preview, created_at, updated_at) \
             VALUES (950, 'ev-cfg', 'API_TOKEN', '{initial_env}', 'App\\Models\\Application', 950, false, now(), now()); \
             INSERT INTO application_deployment_queues (id, application_id, deployment_uuid, status, pull_request_id, created_at, updated_at) \
             VALUES (950, '950', 'dep-cfg', 'finished', 0, now(), now())"
        ),
    )
    .await;

    // Record the deployed snapshot and config_hash.
    coolify_jobs::applications::snapshot::mark_applied(&h.tdb.db, &enc, 950, 950, 0)
        .await
        .unwrap();

    // Change a public setting (limits_memory), a build command, and an environment variable.
    let updated_env = enc.encrypt_serialized("new-super-secret");
    exec(
        &h,
        &format!(
            "UPDATE applications SET limits_memory = '512m', build_command = 'npm run build -- --prod' WHERE id = 950; \
             UPDATE environment_variables SET value = '{updated_env}' WHERE id = 950"
        ),
    )
    .await;

    // Owner sees full diff values.
    let alice = Ui::login(&h, "alice@example.test").await;
    let owner_state = alice.get("/ui/applications/app-cfg/state").await;
    assert_eq!(owner_state["configuration_changed"], true);
    let diff = &owner_state["configuration_diff"];
    assert_eq!(diff["changed"], true);
    assert!(diff["count"].as_u64().unwrap_or(0) >= 3, "{diff}");
    assert_eq!(diff["requires_build"], true);
    let changes = diff["changes"].as_array().unwrap();
    let mem = changes
        .iter()
        .find(|c| {
            c["key"]
                .as_str()
                .is_some_and(|k| k.ends_with("limits_memory"))
        })
        .expect("limits_memory change");
    assert_eq!(mem["old_display_value"], "256m");
    assert_eq!(mem["new_display_value"], "512m");
    let cmd = changes
        .iter()
        .find(|c| {
            c["key"]
                .as_str()
                .is_some_and(|k| k.ends_with("build_command"))
        })
        .expect("build_command change");
    assert_eq!(cmd["new_display_value"], "npm run build -- --prod");
    let env_change = changes
        .iter()
        .find(|c| c["section"] == "environment")
        .expect("environment change");
    assert_ne!(env_change["new_display_value"], "••••••••");

    // Member without read:sensitive sees limits_memory unmasked, but build_command and env masked.
    let bob = Ui::login(&h, "bob@example.test").await;
    let member_state = bob.get("/ui/applications/app-cfg/state").await;
    let m_changes = member_state["configuration_diff"]["changes"]
        .as_array()
        .unwrap();
    let m_mem = m_changes
        .iter()
        .find(|c| {
            c["key"]
                .as_str()
                .is_some_and(|k| k.ends_with("limits_memory"))
        })
        .unwrap();
    assert_eq!(m_mem["new_display_value"], "512m");
    let m_cmd = m_changes
        .iter()
        .find(|c| {
            c["key"]
                .as_str()
                .is_some_and(|k| k.ends_with("build_command"))
        })
        .unwrap();
    assert_eq!(m_cmd["old_display_value"], "••••••••");
    assert_eq!(m_cmd["new_display_value"], "••••••••");
    assert_eq!(m_cmd["expandable"], false);
    assert!(m_cmd["new_full_value"].is_null());
    let m_env = m_changes
        .iter()
        .find(|c| c["section"] == "environment")
        .unwrap();
    assert_eq!(m_env["old_display_value"], "••••••••");
    assert_eq!(m_env["new_display_value"], "••••••••");
    assert_eq!(m_env["expandable"], false);
    assert!(m_env["new_full_value"].is_null());

    h.finish().await;
}

/// Instance backup executions support cleanup-failed, cleanup-deleted, per-row delete (with
/// password confirmation), S3 replica metadata, and `/download/backup/{id}` for root admins.
#[tokio::test]
async fn instance_backup_execution_actions_and_download() {
    let h = Harness::new().await;
    exec(
        &h,
        "INSERT INTO private_keys (id, uuid, name, private_key, team_id) VALUES (0, 'pk-root', 'k', 'x', 0); \
         INSERT INTO servers (id, uuid, name, ip, team_id, private_key_id, proxy) \
         VALUES (0, 'srv-root', 'localhost', '127.0.0.1', 0, 0, '{\"type\":\"TRAEFIK\"}'); \
         INSERT INTO server_settings (server_id, is_reachable, is_usable) VALUES (0, true, true); \
         INSERT INTO standalone_dockers (id, uuid, name, network, server_id) VALUES (0, 'dst-root', 'coolify', 'coolify', 0); \
         INSERT INTO standalone_postgresqls (id, uuid, name, description, postgres_user, postgres_password, postgres_db, status, destination_type, destination_id, created_at, updated_at) \
         VALUES (0, 'pg-root', 'coolify-db', 'Coolify database', 'coolify', 'unused-test-value', 'coolify', 'running', 'App\\Models\\StandaloneDocker', 0, now(), now()); \
         INSERT INTO s3_storages (id, uuid, name, region, key, secret, bucket, endpoint, team_id, is_usable, created_at, updated_at) \
         VALUES (960, 's3-root', 'Root S3', 'us-east-1', 'k', 's', 'bkt', 'https://s3.example.test', 0, true, now(), now()); \
         INSERT INTO scheduled_database_backups (id, uuid, enabled, save_s3, frequency, database_id, database_type, team_id, created_at, updated_at) \
         VALUES (960, 'bk-root', true, true, '0 0 * * *', 0, 'App\\Models\\StandalonePostgresql', 0, now(), now()); \
         INSERT INTO scheduled_database_backup_executions (id, uuid, status, message, size, filename, scheduled_database_backup_id, database_name, local_storage_deleted, s3_uploaded, s3_storage_deleted, created_at, updated_at) \
         VALUES \
           (960, 'exec-fail', 'failed', 'dump failed', '0', '/backups/fail.dmp', 960, 'coolify', false, false, false, now() - interval '3 minutes', now() - interval '3 minutes'), \
           (961, 'exec-del', 'success', NULL, '128', '/backups/del.dmp', 960, 'coolify', true, false, false, now() - interval '2 minutes', now() - interval '2 minutes'), \
           (962, 'exec-ok', 'success', NULL, '512', '/backups/ok.dmp', 960, 'coolify', false, true, false, now() - interval '1 minute', now() - interval '1 minute'), \
           (963, 'exec-rm', 'success', NULL, '64', '/backups/rm.dmp', 960, 'coolify', true, false, false, now(), now()); \
         INSERT INTO database_backup_s3_replicas (id, execution_id, s3_storage_id, s3_uploaded, s3_storage_deleted, created_at, updated_at) \
         VALUES (960, 962, 960, true, false, now(), now())",
    )
    .await;

    // Non-root admin is forbidden from instance backup execution endpoints and downloads.
    let alice = Ui::login(&h, "alice@example.test").await;
    assert_eq!(
        alice
            .send("GET", "/ui/settings/backup/executions", None)
            .await
            .status,
        403
    );
    assert_eq!(
        alice
            .send(
                "POST",
                "/ui/settings/backup/executions/cleanup-failed",
                Some(json!({})),
            )
            .await
            .status,
        403
    );
    assert_eq!(
        alice
            .send(
                "POST",
                "/ui/settings/backup/executions/cleanup-deleted",
                Some(json!({})),
            )
            .await
            .status,
        403
    );
    assert_eq!(
        alice
            .send(
                "POST",
                "/ui/settings/backup/executions/exec-rm/delete",
                Some(json!({"password": common::PASSWORD, "selected": []})),
            )
            .await
            .status,
        403
    );
    assert_eq!(
        alice.send("GET", "/download/backup/963", None).await.status,
        403
    );

    // Root admin gets enriched execution metadata including S3 replicas and download_url.
    let root = Ui::login(&h, "root@example.test").await;
    let listed = root.get("/ui/settings/backup/executions?skip=0").await;
    assert_eq!(listed["total"], 4);
    assert!(listed["s3_downloads"].is_boolean());
    let rows = listed["executions"].as_array().unwrap();
    let ok_row = rows.iter().find(|r| r["uuid"] == "exec-ok").unwrap();
    assert_eq!(ok_row["download_url"], "/download/backup/962");
    assert_eq!(ok_row["has_live_s3_copies"], true);
    assert_eq!(ok_row["s3_names"], json!(["Root S3"]));
    assert_eq!(ok_row["s3_replicas"][0]["name"], "Root S3");
    assert_eq!(ok_row["s3_replicas"][0]["s3_uploaded"], true);
    let fail_row = rows.iter().find(|r| r["uuid"] == "exec-fail").unwrap();
    assert!(fail_row["download_url"].is_null());

    // Instance backup download route authorizes root admin on database id 0 (returns local-missing 404, not Team not found or 403).
    let dl = root.send("GET", "/download/backup/963", None).await;
    assert_eq!(dl.status, 404, "{}", dl.body);
    assert_eq!(
        dl.json()["message"],
        "Backup not found locally on the server."
    );

    // Delete execution requires valid password confirmation, then deletes the row.
    let bad_pw = root
        .send(
            "POST",
            "/ui/settings/backup/executions/exec-rm/delete",
            Some(json!({"password": "wrong-password", "selected": []})),
        )
        .await;
    assert_eq!(bad_pw.status, 422, "{}", bad_pw.body);
    let del_ok = root
        .send(
            "POST",
            "/ui/settings/backup/executions/exec-rm/delete",
            Some(json!({"password": common::PASSWORD, "selected": []})),
        )
        .await;
    assert_eq!(del_ok.status, 200, "{}", del_ok.body);
    assert_eq!(del_ok.json()["deleted"], true);

    // Clean failed backups removes only status = 'failed'.
    let cf = root
        .send(
            "POST",
            "/ui/settings/backup/executions/cleanup-failed",
            Some(json!({})),
        )
        .await;
    assert_eq!(cf.status, 200, "{}", cf.body);
    assert_eq!(
        root.get("/ui/settings/backup/executions?skip=0").await["total"],
        2
    );

    // Clean deleted entries removes local_storage_deleted = true, then reports none on repeat.
    let cd1 = root
        .send(
            "POST",
            "/ui/settings/backup/executions/cleanup-deleted",
            Some(json!({})),
        )
        .await;
    assert_eq!(cd1.status, 200, "{}", cd1.body);
    assert_eq!(
        root.get("/ui/settings/backup/executions?skip=0").await["total"],
        1
    );
    let cd2 = root
        .send(
            "POST",
            "/ui/settings/backup/executions/cleanup-deleted",
            Some(json!({})),
        )
        .await;
    assert_eq!(cd2.status, 200, "{}", cd2.body);
    assert_eq!(
        cd2.json()["toasts"][0]["message"],
        "No backup entries found that are deleted from local storage."
    );

    h.finish().await;
}

/// Saving Compose domains via the General page runs domain-usage conflict checks (unless
/// `force_save_domains: true`) and rejects invalid domain syntax.
#[tokio::test]
async fn application_general_compose_domains_check_conflicts_unless_forced() {
    let h = Harness::new().await;
    exec(
        &h,
        "INSERT INTO private_keys (id, uuid, name, private_key, team_id) VALUES (970, 'pk-cmp', 'k', 'x', 1); \
         INSERT INTO servers (id, uuid, name, ip, team_id, private_key_id, proxy) \
         VALUES (970, 'srv-cmp', 'node-cmp', '10.6.0.1', 1, 970, '{\"type\":\"TRAEFIK\"}'); \
         INSERT INTO server_settings (server_id, is_reachable, is_usable) VALUES (970, true, true); \
         INSERT INTO standalone_dockers (id, uuid, name, network, server_id) VALUES (970, 'dst-cmp', 'd', 'coolify', 970); \
         INSERT INTO projects (id, uuid, name, team_id) VALUES (970, 'prj-cmp', 'Cmp', 1); \
         INSERT INTO environments (id, uuid, name, project_id) VALUES (970, 'env-cmp', 'production', 970); \
         INSERT INTO applications (id, uuid, name, fqdn, git_repository, git_branch, build_pack, ports_exposes, status, destination_id, destination_type, environment_id, created_at, updated_at) \
         VALUES (970, 'app-owner', 'Existing App', 'https://shared.example.test', 'https://github.com/o/r', 'main', 'nixpacks', '3000', 'running', 970, 'App\\Models\\StandaloneDocker', 970, now(), now()); \
         INSERT INTO application_settings (application_id) VALUES (970); \
         INSERT INTO applications (id, uuid, name, fqdn, git_repository, git_branch, build_pack, base_directory, docker_compose_location, docker_compose_raw, docker_compose_domains, status, destination_id, destination_type, environment_id, created_at, updated_at) \
         VALUES (971, 'app-cmp', 'Compose App', NULL, 'https://github.com/o/r', 'main', 'dockercompose', '/', '/docker-compose.yaml', E'services:\\n  web:\\n    image: nginx\\n', '{\"web\":{\"domain\":\"https://old.example.test\"}}', 'stopped', 970, 'App\\Models\\StandaloneDocker', 970, now(), now()); \
         INSERT INTO application_settings (application_id) VALUES (971)",
    )
    .await;

    let alice = Ui::login(&h, "alice@example.test").await;

    // Invalid domain syntax is rejected with 422 before saving.
    let bad = alice
        .send(
            "PATCH",
            "/ui/applications/app-cmp",
            Some(json!({
                "name": "Compose App",
                "base_directory": "/",
                "build_pack": "dockercompose",
                "static_image": "nginx:alpine",
                "docker_compose_domains": {"web": {"domain": "http://bad host!"}}
            })),
        )
        .await;
    assert_eq!(bad.status, 422, "{}", bad.body);

    // Conflicting domain returns `domain_conflicts` and leaves the stored domains unchanged.
    let conflict = alice
        .send(
            "PATCH",
            "/ui/applications/app-cmp",
            Some(json!({
                "name": "Compose App",
                "base_directory": "/",
                "build_pack": "dockercompose",
                "static_image": "nginx:alpine",
                "docker_compose_domains": {"web": {"domain": "https://shared.example.test"}}
            })),
        )
        .await;
    assert_eq!(conflict.status, 200, "{}", conflict.body);
    let body = conflict.json();
    let conflicts = body["domain_conflicts"]
        .as_array()
        .expect("domain_conflicts array");
    assert_eq!(conflicts.len(), 1, "{body}");
    assert_eq!(conflicts[0]["resource_name"], "Existing App");
    let stored: Option<String> =
        sqlx::query_scalar("SELECT docker_compose_domains FROM applications WHERE id = 971")
            .fetch_one(h.tdb.db.pool())
            .await
            .unwrap();
    assert!(
        stored.as_deref().unwrap_or("").contains("old.example.test"),
        "expected stored compose domains unchanged, got {stored:?}"
    );

    // Retrying with `force_save_domains: true` saves the conflicting domain.
    let forced = alice
        .send(
            "PATCH",
            "/ui/applications/app-cmp",
            Some(json!({
                "name": "Compose App",
                "base_directory": "/",
                "build_pack": "dockercompose",
                "static_image": "nginx:alpine",
                "docker_compose_domains": {"web": {"domain": "https://shared.example.test"}},
                "force_save_domains": true
            })),
        )
        .await;
    assert_eq!(forced.status, 200, "{}", forced.body);
    let forced_body = forced.json();
    assert_eq!(forced_body["message"], "Application settings updated!");
    assert!(forced_body.get("domain_conflicts").is_none());
    let stored_after: Option<String> =
        sqlx::query_scalar("SELECT docker_compose_domains FROM applications WHERE id = 971")
            .fetch_one(h.tdb.db.pool())
            .await
            .unwrap();
    assert!(
        stored_after
            .as_deref()
            .unwrap_or("")
            .contains("shared.example.test"),
        "expected stored compose domains updated, got {stored_after:?}"
    );

    h.finish().await;
}
