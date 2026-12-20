//! `database_import` transport failures (SSH exit 124/255): the remote restore is stopped,
//! helper containers and temporary files are cleaned up, and the activity is marked failed with
//! upstream's stop reason and message.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use common::Harness;
use coolify_remote::{Remote, RemoteConfig};
use serde_json::{Value, json};

const ROOT: Option<&str> = Some("acme_owner_root");
const W: Option<&str> = Some("acme_owner_write");

/// Records each script it receives. Server-source imports read the backup size and magic, then
/// stream the restore. A timeout also makes the first cleanup fail to exercise its retry.
const FAKE_SSH: &str = r#"#!/bin/sh
script=$(cat)
dir=$(dirname "$0")
n=$(ls "$dir" | grep -c '^script')
printf '%s' "$script" > "$dir/script$n"
if printf '%s' "$script" | grep -Fq 'status=$?'; then
  if [ -f "$dir/timeout" ]; then exit 124; fi
  echo 'Connection to the server was lost' >&2
  exit 255
fi
case "$script" in
  *"Stopping the database import processes"*)
    if [ -f "$dir/timeout" ] && [ ! -f "$dir/retried" ]; then
      touch "$dir/retried"
      exit 1
    fi ;;
  *"stat -c %s"*) echo 12 ;;
  *"head -c 6"*) echo "53454c45" ;;
  *) echo "ok" ;;
esac
"#;

struct Fixture {
    h: Harness,
    dir: std::path::PathBuf,
    _tmp: tempfile::TempDir,
}

async fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let bin = root.join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::fs::write(bin.join("ssh"), FAKE_SSH).unwrap();
    std::fs::set_permissions(bin.join("ssh"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut cfg = RemoteConfig::new(root.join("data"));
    cfg.ssh_binary = bin.join("ssh");
    let h = Harness::with_remote(Remote::new(cfg).unwrap()).await;

    let pem = coolify_compat::sshkey::generate(coolify_compat::sshkey::KeyKind::Ed25519).unwrap();
    let key = h
        .call(
            "POST",
            "/api/v1/security/keys",
            W,
            Some(json!({"name": "key", "private_key": pem})),
        )
        .await
        .json()["uuid"]
        .as_str()
        .unwrap()
        .to_owned();
    let server = h
        .call(
            "POST",
            "/api/v1/servers",
            W,
            Some(json!({"name": "srv", "ip": "203.0.113.50", "private_key_uuid": key})),
        )
        .await
        .json()["uuid"]
        .as_str()
        .unwrap()
        .to_owned();
    sqlx::query(
        "UPDATE server_settings SET is_reachable = true, is_usable = true, docker_version = '29.1.3' \
         WHERE server_id = (SELECT id FROM servers WHERE uuid = $1)",
    )
    .bind(&server)
    .execute(h.tdb.db.pool())
    .await
    .unwrap();
    Fixture {
        h,
        dir: bin,
        _tmp: tmp,
    }
}

fn scripts(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("script"))
        .collect();
    names.sort_by_key(|e| {
        e.file_name()
            .to_string_lossy()
            .trim_start_matches("script")
            .parse::<u32>()
            .unwrap_or(0)
    });
    names
        .iter()
        .map(|e| std::fs::read_to_string(e.path()).unwrap())
        .collect()
}

#[tokio::test]
async fn transport_failure_stops_restore_and_cleans_up() {
    check_cleanup(255, "The connection to the server was lost.", 1).await;
}

#[tokio::test]
async fn timeout_retries_cleanup_before_marking_the_import_failed() {
    check_cleanup(124, "The import timed out.", 2).await;
}

async fn check_cleanup(code: i32, reason: &str, attempts: usize) {
    let f = fixture().await;
    if code == 124 {
        std::fs::write(f.dir.join("timeout"), "").unwrap();
    }
    let h = &f.h;
    let project = h
        .call("POST", "/api/v1/projects", W, Some(json!({"name": "Shop"})))
        .await
        .json()["uuid"]
        .as_str()
        .unwrap()
        .to_owned();
    let server = sqlx::query_scalar::<_, String>("SELECT uuid FROM servers WHERE name = 'srv'")
        .fetch_one(h.tdb.db.pool())
        .await
        .unwrap();
    let r = h
        .call(
            "POST",
            "/api/v1/databases/postgresql",
            ROOT,
            Some(json!({
                "server_uuid": server,
                "project_uuid": project,
                "environment_name": "production",
                "name": "orders",
            })),
        )
        .await;
    assert_eq!(r.status, 201, "{}", r.body);
    let uuid = r.json()["uuid"].as_str().unwrap().to_owned();
    sqlx::query("UPDATE standalone_postgresqls SET status = 'running:healthy' WHERE uuid = $1")
        .bind(&uuid)
        .execute(h.tdb.db.pool())
        .await
        .unwrap();

    let path = format!("/data/coolify/backups/databases/stack-1/orders-{uuid}/dump.sql");
    let r = h
        .call(
            "POST",
            &format!("/api/v1/databases/{uuid}/imports"),
            ROOT,
            Some(json!({"source": "server", "path": path})),
        )
        .await;
    assert_eq!(r.status, 202, "{}", r.body);
    let id = r.json()["id"].as_i64().unwrap();

    let mut props = Value::Null;
    for _ in 0..400 {
        let raw: Option<String> =
            sqlx::query_scalar("SELECT properties::text FROM activity_log WHERE id = $1")
                .bind(id)
                .fetch_optional(h.tdb.db.pool())
                .await
                .unwrap();
        props = serde_json::from_str(&raw.unwrap_or_default()).unwrap_or(Value::Null);
        if props["status"] == "error" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(props["status"], "error", "{props}");
    assert_eq!(props["exitCode"], code, "{props}");
    assert_eq!(props["stop_reason"], reason, "{props}");
    assert!(
        props["stop_requested_at"]
            .as_str()
            .is_some_and(|s| !s.is_empty()),
        "{props}"
    );
    assert_eq!(
        props["error"],
        format!("{reason} The import was stopped. The database may be partly restored.")
    );
    let operation = props["operation_uuid"].as_str().unwrap();

    let all = scripts(&f.dir);
    let cleanups: Vec<_> = all
        .iter()
        .filter(|s| s.contains("Stopping the database import processes"))
        .collect();
    assert_eq!(cleanups.len(), attempts);
    let cleanup = cleanups[attempts - 1];
    assert!(
        cleanup.contains("op=") && cleanup.contains(&format!("/tmp/restore_{operation}")),
        "{cleanup}"
    );
    assert!(
        cleanup.contains(&format!("docker exec '{uuid}' sh -c")),
        "{cleanup}"
    );
    assert!(
        cleanup.contains(&format!(
            "docker exec '{uuid}' rm -f '/tmp/restore_{operation}' 2>/dev/null || true"
        )),
        "{cleanup}"
    );
    assert!(
        cleanup.contains(&format!(
            "docker exec '{uuid}' rm -f '/tmp/restore_{operation}.sh' 2>/dev/null || true"
        )),
        "{cleanup}"
    );
    let host_cleanup = format!("rm -f '/tmp/restore_{operation}.sh' 2>/dev/null || true");
    assert!(
        cleanup.lines().any(|line| line.trim() == host_cleanup),
        "{cleanup}"
    );
    f.h.finish().await;
}
