//! Validating a server from the UI installs missing prerequisites and Docker, as upstream's
//! Livewire `ValidateAndInstall` does, instead of stopping at "install them manually".

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use common::Harness;
use coolify_remote::{Remote, RemoteConfig};
use serde_json::json;

const W: Option<&str> = Some("acme_owner_write");

/// A scripted server: `jq` exists once the prerequisite installer ran and Docker exists once the
/// Docker installer ran. Every script is appended to `calls.log`.
const FAKE_INSTALL_SSH: &str = r#"#!/bin/sh
user=""; prev=""
for a in "$@"; do [ "$prev" = "-l" ] && user="$a"; prev="$a"; done
script=$(cat)
dir=$(dirname "$0")
printf '%s\n---\n' "$script" >> "$dir/calls.log"
case "$script" in
  *"echo 'Installing Prerequisites"*) [ "$user" = never ] || touch "$dir/jq-installed"; exit 0 ;;
  *"echo 'Installing Docker Engine"*) touch "$dir/docker-installed"; exit 0 ;;
  *"ls /"*) echo bin ;;
  *"cat /etc/os-release"*) printf 'ID=ubuntu\nID_LIKE=debian\n' ;;
  "command -v jq") [ -f "$dir/jq-installed" ] && echo /usr/bin/jq || exit 1 ;;
  "command -v docker") [ -f "$dir/docker-installed" ] && echo /usr/bin/docker || exit 1 ;;
  *"command -v "*) echo /usr/bin/tool ;;
  "docker version") [ -f "$dir/docker-installed" ] || exit 1; echo "Client: 27" ;;
  *"docker version --format json"*)
    [ -f "$dir/docker-installed" ] || exit 1
    echo '{"Server":{"Version":"27.5.1"}}' ;;
  *"docker compose version --short"*)
    [ -f "$dir/docker-installed" ] || exit 1
    echo v2.30.0 ;;
  *"docker compose version"*)
    [ -f "$dir/docker-installed" ] || exit 1
    echo "Docker Compose version v2.30.0" ;;
  *"docker version|head -2"*) [ -f "$dir/docker-installed" ] || exit 1; echo 27.5.1 ;;
  *) echo ok ;;
esac
"#;

/// A server whose Docker binary is already installed. Its daemon is healthy for `root`, stopped
/// for `stopped` and unreachable over SSH for `transport`.
const FAKE_DOCKER_SSH: &str = r#"#!/bin/sh
user=""; prev=""
for a in "$@"; do [ "$prev" = "-l" ] && user="$a"; prev="$a"; done
script=$(cat)
dir=$(dirname "$0")
printf '%s\n---\n' "$script" >> "$dir/calls.log"
case "$script" in
  *"ls /"*) echo bin ;;
  *"cat /etc/os-release"*) printf 'ID=ubuntu\nID_LIKE=debian\n' ;;
  *"command -v jq"*) echo /usr/bin/jq ;;
  *"command -v git"*) echo /usr/bin/git ;;
  *"command -v curl"*) echo /usr/bin/curl ;;
  *"command -v docker"*) echo /usr/bin/docker ;;
  *"Installing Docker Engine"*) echo "unexpected Docker install" >&2; exit 99 ;;
  *"Installing Prerequisites"*) echo "unexpected prerequisites install" >&2; exit 99 ;;
  "docker version"|"sudo docker version")
    if [ "$user" = stopped ]; then
      echo "Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?" >&2
      exit 1
    fi
    if [ "$user" = transport ]; then
      echo "Connection reset by peer" >&2
      exit 255
    fi
    echo "Client: 27" ;;
  *"docker version --format json"*)
    if [ "$user" = stopped ]; then
      echo "Cannot connect to the Docker daemon" >&2
      exit 1
    fi
    echo '{"Server":{"Version":"27.5.1"}}' ;;
  *"docker compose version --short"*) echo v2.30.0 ;;
  *"docker compose version"*) echo "Docker Compose version v2.30.0" ;;
  *"docker version|head -2"*) echo 27.5.1 ;;
  *) echo ok ;;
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

    async fn send(
        &self,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
    ) -> common::Resp {
        self.h
            .request(
                method,
                path,
                &[("cookie", &self.cookie), ("x-csrf-token", &self.csrf)],
                body,
            )
            .await
    }
}

fn remote_with(script: &str) -> (tempfile::TempDir, std::path::PathBuf, Remote) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let bin = root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    let path = bin.join("ssh");
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = RemoteConfig::new(root.join("data"));
    cfg.ssh_binary = path;
    (dir, bin, Remote::new(cfg).unwrap())
}

async fn add_key(h: &Harness, pem: &str) -> String {
    let r = h
        .call(
            "POST",
            "/api/v1/security/keys",
            W,
            Some(json!({"name": "key", "private_key": pem})),
        )
        .await;
    assert_eq!(r.status, 201, "{}", r.body);
    r.json()["uuid"].as_str().unwrap().to_string()
}

async fn add_server(h: &Harness, key: &str, ip: &str, user: &str) -> (i64, String) {
    let r = h
        .call(
            "POST",
            "/api/v1/servers",
            W,
            Some(json!({"name": user, "ip": ip, "private_key_uuid": key, "user": user})),
        )
        .await;
    assert_eq!(r.status, 201, "{}", r.body);
    let uuid = r.json()["uuid"].as_str().unwrap().to_string();
    let id: i64 = sqlx::query_scalar("SELECT id FROM servers WHERE uuid = $1")
        .bind(&uuid)
        .fetch_one(h.tdb.db.pool())
        .await
        .unwrap();
    (id, uuid)
}

async fn wait_validation(ui: &Ui<'_>, uuid: &str) -> serde_json::Value {
    for _ in 0..300 {
        let r = ui
            .send("GET", &format!("/ui/servers/{uuid}/validation"), None)
            .await;
        assert_eq!(r.status, 200, "{}", r.body);
        let v = r.json();
        if v["progress"]["running"] == false {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("validation did not finish");
}

async fn make_functional(h: &Harness, id: i64) {
    sqlx::query(
        "UPDATE server_settings SET is_reachable = true, is_usable = true, force_disabled = false WHERE server_id = $1",
    )
    .bind(id)
    .execute(h.tdb.db.pool())
    .await
    .unwrap();
}

async fn outcome(
    h: &Harness,
    id: i64,
) -> (Option<String>, bool, bool, Option<String>, Option<String>) {
    sqlx::query_as(
        "SELECT s.validation_logs, ss.is_reachable, ss.is_usable, ss.docker_version, ss.compose_version \
         FROM servers s JOIN server_settings ss ON ss.server_id = s.id WHERE s.id = $1",
    )
    .bind(id)
    .fetch_one(h.tdb.db.pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn the_server_page_installs_missing_prerequisites_and_docker() {
    let (_dir, bin, remote) = remote_with(FAKE_INSTALL_SSH);
    let h = Harness::with_remote(remote).await;
    let pem = coolify_compat::sshkey::generate(coolify_compat::sshkey::KeyKind::Ed25519).unwrap();
    let key = add_key(&h, &pem).await;
    let (id, uuid) = add_server(&h, &key, "203.0.113.21", "root").await;
    let alice = Ui::login(&h, "alice@example.test").await;
    let r = alice
        .send("POST", &format!("/ui/servers/{uuid}/validation"), None)
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["started"], true);
    let v = wait_validation(&alice, &uuid).await;
    assert_eq!(v["progress"]["error"], serde_json::Value::Null, "{v}");
    assert_eq!(
        outcome(&h, id).await,
        (
            None,
            true,
            true,
            Some("27.5.1".into()),
            Some("2.30.0".into())
        )
    );
    let calls = std::fs::read_to_string(bin.join("calls.log")).unwrap();
    assert!(calls.contains("apt install -y jq"), "{calls}");
    assert!(calls.contains("Installing Docker Engine"), "{calls}");
    assert!(bin.join("jq-installed").exists());
    assert!(bin.join("docker-installed").exists());
    h.finish().await;
}

#[tokio::test]
async fn the_server_page_stops_after_three_prerequisite_install_attempts() {
    let (_dir, bin, remote) = remote_with(FAKE_INSTALL_SSH);
    let h = Harness::with_remote(remote).await;
    let pem = coolify_compat::sshkey::generate(coolify_compat::sshkey::KeyKind::Ed25519).unwrap();
    let key = add_key(&h, &pem).await;
    let (id, uuid) = add_server(&h, &key, "203.0.113.22", "never").await;
    let alice = Ui::login(&h, "alice@example.test").await;
    let r = alice
        .send("POST", &format!("/ui/servers/{uuid}/validation"), None)
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let _ = wait_validation(&alice, &uuid).await;
    let message = "Prerequisites (jq) could not be installed. Please install them manually before continuing.";
    assert_eq!(
        outcome(&h, id).await,
        (Some(message.into()), true, false, None, None)
    );
    let calls = std::fs::read_to_string(bin.join("calls.log")).unwrap();
    assert_eq!(
        calls.matches("Installing Prerequisites").count(),
        3,
        "{calls}"
    );
    h.finish().await;
}

#[tokio::test]
async fn revalidating_a_functional_server_requires_confirmation_before_any_mutation() {
    let (_dir, bin, remote) = remote_with(FAKE_DOCKER_SSH);
    let h = Harness::with_remote(remote).await;
    let pem = coolify_compat::sshkey::generate(coolify_compat::sshkey::KeyKind::Ed25519).unwrap();
    let key = add_key(&h, &pem).await;
    let (id, uuid) = add_server(&h, &key, "203.0.113.31", "root").await;
    make_functional(&h, id).await;
    sqlx::query("UPDATE servers SET validation_logs = 'keep me' WHERE id = $1")
        .bind(id)
        .execute(h.tdb.db.pool())
        .await
        .unwrap();
    let alice = Ui::login(&h, "alice@example.test").await;

    let path = format!("/ui/servers/{uuid}/validation");
    let r = alice.send("POST", &path, None).await;
    assert_eq!(r.status, 409, "{}", r.body);
    let refused = r.json();
    assert_eq!(refused["requires_confirmation"], true, "{refused}");
    for invalid in [
        json!({"confirm": false}),
        json!({"confirm": "true"}),
        json!({"confirmed": true}),
    ] {
        let r = alice.send("POST", &path, Some(invalid)).await;
        assert_eq!(r.status, 409, "{}", r.body);
    }
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("Docker Engine will restart"),
        "{refused}"
    );
    assert!(h.state.jobs.as_ref().unwrap().progress(id).is_none());
    assert!(
        !bin.join("calls.log").exists(),
        "no SSH command may run on refusal"
    );
    let (logs, reachable, usable, _, _) = outcome(&h, id).await;
    assert_eq!(
        (logs.as_deref(), reachable, usable),
        (Some("keep me"), true, true)
    );

    let r = alice
        .send("POST", &path, Some(json!({"confirm": true})))
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["started"], true);
    let v = wait_validation(&alice, &uuid).await;
    assert_eq!(v["progress"]["error"], serde_json::Value::Null, "{v}");
    assert_eq!(
        outcome(&h, id).await,
        (
            None,
            true,
            true,
            Some("27.5.1".into()),
            Some("2.30.0".into())
        )
    );
    let calls = std::fs::read_to_string(bin.join("calls.log")).unwrap();
    assert!(!calls.contains("Installing Docker Engine"), "{calls}");
    assert!(!calls.contains("Installing Prerequisites"), "{calls}");
    h.finish().await;
}

#[tokio::test]
async fn a_stopped_docker_daemon_is_not_reinstalled_and_marks_the_server_unusable() {
    let (_dir, bin, remote) = remote_with(FAKE_DOCKER_SSH);
    let h = Harness::with_remote(remote).await;
    let pem = coolify_compat::sshkey::generate(coolify_compat::sshkey::KeyKind::Ed25519).unwrap();
    let key = add_key(&h, &pem).await;
    let (id, uuid) = add_server(&h, &key, "203.0.113.32", "stopped").await;
    let alice = Ui::login(&h, "alice@example.test").await;
    let r = alice
        .send("POST", &format!("/ui/servers/{uuid}/validation"), None)
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = wait_validation(&alice, &uuid).await;
    let error = v["progress"]["error"].as_str().unwrap_or_default();
    assert!(error.contains("Docker daemon"), "{v}");
    let (logs, reachable, usable, docker, compose) = outcome(&h, id).await;
    assert!(logs.unwrap_or_default().contains("Docker daemon"));
    assert_eq!(
        (reachable, usable, docker, compose),
        (true, false, None, None)
    );
    let calls = std::fs::read_to_string(bin.join("calls.log")).unwrap();
    assert!(calls.contains("docker compose version"), "{calls}");
    assert!(!calls.contains("Installing Docker Engine"), "{calls}");
    h.finish().await;
}

#[tokio::test]
async fn a_transport_error_while_checking_docker_is_not_treated_as_missing() {
    let (_dir, bin, remote) = remote_with(FAKE_DOCKER_SSH);
    let h = Harness::with_remote(remote).await;
    let pem = coolify_compat::sshkey::generate(coolify_compat::sshkey::KeyKind::Ed25519).unwrap();
    let key = add_key(&h, &pem).await;
    let (id, uuid) = add_server(&h, &key, "203.0.113.33", "transport").await;
    let alice = Ui::login(&h, "alice@example.test").await;
    let r = alice
        .send("POST", &format!("/ui/servers/{uuid}/validation"), None)
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = wait_validation(&alice, &uuid).await;
    let error = v["progress"]["error"].as_str().unwrap_or_default();
    assert!(error.contains("Could not check Docker Engine"), "{v}");
    let (logs, reachable, usable, _, _) = outcome(&h, id).await;
    let logs = logs.unwrap_or_default();
    assert!(logs.contains("Connection reset by peer"), "{logs}");
    assert_eq!((reachable, usable), (true, false));
    let calls = std::fs::read_to_string(bin.join("calls.log")).unwrap();
    assert!(!calls.contains("Installing Docker Engine"), "{calls}");
    h.finish().await;
}

async fn api_install_and_wait(h: &Harness, id: i64, uuid: &str) {
    h.call(
        "POST",
        &format!("/api/v1/servers/{uuid}/validate"),
        Some("acme_owner_root"),
        Some(json!({"install": true})),
    )
    .await
    .assert(201, r#"{"message":"Validation and installation started."}"#);
    // Installation rechecks the server in a new job after 30 seconds. On success it
    // saves metadata *after* clearing is_validating, so wait for that final write.
    for _ in 0..600 {
        let finished: bool = sqlx::query_scalar(
            "SELECT NOT is_validating AND (validation_logs IS NOT NULL OR \
             server_metadata->>'collected_at' IS NOT NULL) FROM servers WHERE id = $1",
        )
        .bind(id)
        .fetch_one(h.tdb.db.pool())
        .await
        .unwrap();
        if finished {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("installation did not finish: {:?}", outcome(h, id).await);
}

#[tokio::test]
async fn api_install_checks_again_after_installing_missing_docker() {
    let (_dir, bin, remote) = remote_with(FAKE_INSTALL_SSH);
    std::fs::write(bin.join("jq-installed"), "").unwrap();
    let h = Harness::with_remote(remote).await;
    let pem = coolify_compat::sshkey::generate(coolify_compat::sshkey::KeyKind::Ed25519).unwrap();
    let key = add_key(&h, &pem).await;
    let (id, uuid) = add_server(&h, &key, "203.0.113.36", "root").await;
    api_install_and_wait(&h, id, &uuid).await;
    assert_eq!(
        outcome(&h, id).await,
        (
            None,
            true,
            true,
            Some("27.5.1".into()),
            Some("2.30.0".into())
        )
    );
    let calls = std::fs::read_to_string(bin.join("calls.log")).unwrap();
    assert_eq!(calls.matches("Installing Docker Engine").count(), 1);
    assert!(!calls.contains("Installing Prerequisites"));
    h.finish().await;
}

#[tokio::test]
async fn api_install_does_not_reinstall_a_stopped_docker_daemon() {
    let (_dir, bin, remote) = remote_with(FAKE_DOCKER_SSH);
    let h = Harness::with_remote(remote).await;
    let pem = coolify_compat::sshkey::generate(coolify_compat::sshkey::KeyKind::Ed25519).unwrap();
    let key = add_key(&h, &pem).await;
    let (id, uuid) = add_server(&h, &key, "203.0.113.37", "stopped").await;
    make_functional(&h, id).await;
    api_install_and_wait(&h, id, &uuid).await;
    let (logs, reachable, usable, _, _) = outcome(&h, id).await;
    assert!(logs.unwrap_or_default().contains("Docker daemon"));
    assert_eq!((reachable, usable), (true, false));
    let calls = std::fs::read_to_string(bin.join("calls.log")).unwrap();
    assert!(!calls.contains("Installing Docker Engine"));
    h.finish().await;
}

#[tokio::test]
async fn onboarding_installs_missing_prerequisites_and_continues() {
    let (_dir, bin, remote) = remote_with(FAKE_INSTALL_SSH);
    let h = Harness::with_remote(remote).await;
    let pem = coolify_compat::sshkey::generate(coolify_compat::sshkey::KeyKind::Ed25519).unwrap();
    let key = add_key(&h, &pem).await;
    let (id, _uuid) = add_server(&h, &key, "203.0.113.23", "root").await;
    let alice = Ui::login(&h, "alice@example.test").await;
    let r = alice
        .send(
            "POST",
            "/ui/onboarding",
            Some(json!({"action": "validateServer", "values": {"serverId": id}})),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["state"], "create-project", "{}", r.body);
    let calls = std::fs::read_to_string(bin.join("calls.log")).unwrap();
    assert!(calls.contains("apt install -y jq"), "{calls}");
    assert!(calls.contains("Installing Docker Engine"), "{calls}");
    assert_eq!(
        calls.matches("Installing Docker Engine").count(),
        1,
        "{calls}"
    );
    assert_eq!(
        calls.matches("Installing Prerequisites").count(),
        1,
        "{calls}"
    );
    let (logs, reachable, usable, _, _) = outcome(&h, id).await;
    assert_eq!((logs, reachable, usable), (None, true, true));
    h.finish().await;
}

#[tokio::test]
async fn onboarding_does_not_install_on_an_already_functional_server() {
    let (_dir, bin, remote) = remote_with(FAKE_INSTALL_SSH);
    let h = Harness::with_remote(remote).await;
    let pem = coolify_compat::sshkey::generate(coolify_compat::sshkey::KeyKind::Ed25519).unwrap();
    let key = add_key(&h, &pem).await;
    let (id, _uuid) = add_server(&h, &key, "203.0.113.38", "root").await;
    make_functional(&h, id).await;
    let alice = Ui::login(&h, "alice@example.test").await;
    for with_jq in [false, true] {
        if with_jq {
            std::fs::write(bin.join("jq-installed"), "").unwrap();
        }
        let r = alice
            .send(
                "POST",
                "/ui/onboarding",
                Some(json!({"action": "validateServer", "values": {"serverId": id}})),
            )
            .await;
        assert_eq!(r.status, 200, "{}", r.body);
        assert_eq!(r.json()["state"], "validate-server", "{}", r.body);
        assert_eq!(r.json()["requires_confirmation"], true);
        assert!(!bin.join("jq-installed").exists() || with_jq);
        assert!(!bin.join("docker-installed").exists());
        let (_, reachable, usable, _, _) = outcome(&h, id).await;
        assert!(reachable && usable);
    }
    let calls = std::fs::read_to_string(bin.join("calls.log")).unwrap();
    assert!(!calls.contains("Installing "));
    h.finish().await;
}

#[tokio::test]
async fn onboarding_validation_sequence_installs_only_once() {
    let (_dir, bin, remote) = remote_with(FAKE_INSTALL_SSH);
    let h = Harness::with_remote(remote).await;
    let pem = coolify_compat::sshkey::generate(coolify_compat::sshkey::KeyKind::Ed25519).unwrap();
    let key = add_key(&h, &pem).await;
    let (id, uuid) = add_server(&h, &key, "203.0.113.35", "root").await;
    let alice = Ui::login(&h, "alice@example.test").await;
    let r = alice
        .send("POST", &format!("/ui/servers/{uuid}/validation"), None)
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["started"], true);
    let v = wait_validation(&alice, &uuid).await;
    assert_eq!(v["progress"]["error"], serde_json::Value::Null, "{v}");
    let r = alice
        .send(
            "POST",
            "/ui/onboarding",
            Some(json!({"action": "validateServer", "values": {"serverId": id}})),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["state"], "create-project", "{}", r.body);
    let calls = std::fs::read_to_string(bin.join("calls.log")).unwrap();
    assert_eq!(
        calls.matches("Installing Prerequisites").count(),
        1,
        "{calls}"
    );
    assert_eq!(
        calls.matches("Installing Docker Engine").count(),
        1,
        "{calls}"
    );
    h.finish().await;
}

#[tokio::test]
async fn onboarding_does_not_reinstall_a_stopped_docker_daemon() {
    let (_dir, bin, remote) = remote_with(FAKE_DOCKER_SSH);
    let h = Harness::with_remote(remote).await;
    let pem = coolify_compat::sshkey::generate(coolify_compat::sshkey::KeyKind::Ed25519).unwrap();
    let key = add_key(&h, &pem).await;
    let (id, _uuid) = add_server(&h, &key, "203.0.113.34", "stopped").await;
    let alice = Ui::login(&h, "alice@example.test").await;
    let r = alice
        .send(
            "POST",
            "/ui/onboarding",
            Some(json!({"action": "validateServer", "values": {"serverId": id}})),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let body = r.json();
    assert_eq!(body["state"], "validate-server", "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap_or_default()
            .contains("Docker daemon"),
        "{body}"
    );
    let (_, reachable, usable, _, _) = outcome(&h, id).await;
    assert_eq!((reachable, usable), (true, false));
    let calls = std::fs::read_to_string(bin.join("calls.log")).unwrap();
    assert!(!calls.contains("Installing Docker Engine"), "{calls}");
    h.finish().await;
}

#[tokio::test]
async fn transfer_finish_s3_step_reports_a_missing_storage_as_unchecked() {
    let h = Harness::new().await;
    sqlx::raw_sql(
        "INSERT INTO private_keys (id, uuid, name, private_key, team_id) VALUES (1, 'k', 'k', 'x', 1); \
         INSERT INTO servers (id, uuid, name, ip, team_id, private_key_id) \
           VALUES (1, 'srv', 'web', '10.0.0.1', 1, 1); \
         INSERT INTO server_settings (server_id, is_reachable, is_usable) VALUES (1, true, true);",
    )
    .execute(h.tdb.db.pool())
    .await
    .unwrap();
    let metadata = json!({
        "transfer": {"finish": {
            "started_at": "2026-01-01T00:00:00+00:00",
            "items": [{
                "key": "s3_storage:missing",
                "type": "s3_storage",
                "subject": "missing",
                "label": "S3 storage Backups works from this instance",
                "status": "pending",
            }],
        }},
    });
    sqlx::query("UPDATE servers SET server_metadata = $1::json WHERE id = 1")
        .bind(metadata.to_string())
        .execute(h.tdb.db.pool())
        .await
        .unwrap();
    let alice = Ui::login(&h, "alice@example.test").await;
    let r = alice
        .send(
            "POST",
            "/ui/server-page/srv/transfer-finish/check",
            Some(json!({"key": "s3_storage:missing"})),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = r.json();
    assert_eq!(v["status"], "unchecked", "{v}");
    assert_eq!(
        v["message"],
        "The S3 storage does not exist on this instance anymore."
    );

    // A row can move teams while the transfer checklist is still open. Only a
    // storage owned by the server's team may reach the connection check.
    sqlx::query(
        "INSERT INTO s3_storages (id, uuid, name, key, secret, team_id) \
         VALUES (1, 'missing', 'Backups', '', '', 1)",
    )
    .execute(h.tdb.db.pool())
    .await
    .unwrap();
    let path = "/ui/server-page/srv/transfer-finish/check";
    let request = json!({"key": "s3_storage:missing"});
    let own = alice.send("POST", path, Some(request.clone())).await;
    assert_eq!(own.status, 200, "{}", own.body);
    assert_eq!(own.json()["status"], "action");
    assert_eq!(own.json()["error"], "Remote execution is not configured.");

    sqlx::query("UPDATE s3_storages SET team_id = 2 WHERE id = 1")
        .execute(h.tdb.db.pool())
        .await
        .unwrap();
    let moved = alice.send("POST", path, Some(request)).await;
    h.finish().await;
    assert_eq!(moved.status, 200, "{}", moved.body);
    let moved = moved.json();
    assert_eq!(moved["status"], v["status"]);
    assert_eq!(moved["message"], v["message"]);
    assert!(moved["error"].is_null());
}
