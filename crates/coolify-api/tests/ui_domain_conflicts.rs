//! `checkDomainUsage()` on the UI domain forms: only the team of the actor counts. The instance
//! settings check every team and show the resources of other teams as "another resource"
//! (`hiddenDomainConflict`), without name or link. The grant check itself has a unit test in
//! `ui_settings.rs`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::Harness;
use serde_json::{Value, json};

/// Acme: an application to edit in `proj`, and an application and a service in `p-two` that use
/// domains. Other: an application and a service with their own domains.
const FIXTURE: &str = r#"
UPDATE instance_settings SET is_dns_validation_enabled = false;
INSERT INTO private_keys (id, uuid, name, private_key, team_id) VALUES (900, 'pk', 'k', 'x', 1);
INSERT INTO servers (id, uuid, name, ip, port, team_id, private_key_id) VALUES (900, 'srv-a', 'alpha', '10.0.0.1', 22, 1, 900);
INSERT INTO standalone_dockers (id, name, uuid, network, server_id) VALUES (910, 'coolify', 'dest-a', 'coolify', 900);
INSERT INTO projects (id, uuid, name, team_id, created_at, updated_at) VALUES
  (800, 'proj', 'Web', 1, now(), now()),
  (801, 'p-two', 'Two', 1, now(), now()),
  (802, 'p-other', 'Elsewhere', 2, now(), now());
INSERT INTO environments (id, uuid, name, project_id, created_at, updated_at) VALUES
  (810, 'env', 'production', 800, now(), now()),
  (811, 'env-two', 'production', 801, now(), now()),
  (812, 'env-other', 'production', 802, now(), now());
INSERT INTO applications (id, uuid, name, fqdn, environment_id, build_pack, git_branch, git_repository, destination_type, destination_id) VALUES
  (820, 'app-a', 'shop', NULL, 810, 'dockerfile', 'main', 'r', 'App\Models\StandaloneDocker', 910),
  (821, 'app-b', 'inside-app', 'https://inside.example.com', 811, 'dockerfile', 'main', 'r', 'App\Models\StandaloneDocker', 910),
  (822, 'app-c', 'outside-app', 'https://outside.example.com', 812, 'dockerfile', 'main', 'r', 'App\Models\StandaloneDocker', 910);
INSERT INTO application_settings (application_id, is_container_label_readonly_enabled) VALUES (820, true);
INSERT INTO services (id, uuid, name, environment_id, docker_compose_raw, created_at, updated_at) VALUES
  (850, 'svc-two', 'inside-stack', 811, 'services: {}', now(), now()),
  (851, 'svc-other', 'outside-stack', 812, 'services: {}', now(), now());
INSERT INTO service_applications (id, uuid, name, fqdn, service_id, created_at, updated_at) VALUES
  (860, 'sa-two', 'web', 'https://inside-svc.example.com', 850, now(), now()),
  (861, 'sa-other', 'web', 'https://outside-svc.example.com', 851, now(), now());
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

    async fn post(&self, path: &str, body: Value) -> Value {
        let r = self
            .h
            .request(
                "POST",
                path,
                &[("cookie", &self.cookie), ("x-csrf-token", &self.csrf)],
                Some(body),
            )
            .await;
        assert_eq!(r.status, 200, "{path}: {}", r.body);
        r.json()
    }

    /// Adds `host` to `app-a` and returns the answer.
    async fn add_domain(&self, host: &str) -> Value {
        self.post(
            "/ui/resources/application/app-a/domains/add",
            json!({"scheme": "https", "host": host, "port": "", "path": ""}),
        )
        .await
    }
}

fn names(conflicts: &Value) -> Vec<String> {
    conflicts
        .as_array()
        .unwrap_or_else(|| panic!("no conflicts: {conflicts}"))
        .iter()
        .map(|c| c["resource_name"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn domains_of_other_teams_are_not_conflicts() {
    let h = Harness::with_extra_sql(FIXTURE).await;
    let alice = Ui::login(&h, "alice@example.test").await;
    for host in ["outside.example.com", "outside-svc.example.com"] {
        let v = alice.add_domain(host).await;
        assert!(v.get("domain_conflicts").is_none(), "{host}: {v}");
        assert!(!v.to_string().contains("outside-"), "{host}: {v}");
    }
    h.finish().await;
}

#[tokio::test]
async fn readable_resources_of_the_team_are_named() {
    let h = Harness::with_extra_sql(FIXTURE).await;
    let alice = Ui::login(&h, "alice@example.test").await;
    let v = alice.add_domain("inside.example.com").await;
    assert_eq!(names(&v["domain_conflicts"]), vec!["inside-app"]);
    assert_eq!(
        v["domain_conflicts"][0]["resource_link"],
        json!("/project/p-two/environment/env-two/application/app-b")
    );
    let v = alice.add_domain("inside-svc.example.com").await;
    assert_eq!(names(&v["domain_conflicts"]), vec!["inside-stack"]);
    h.finish().await;
}

#[tokio::test]
async fn instance_settings_hide_resources_of_other_teams() {
    let h = Harness::with_extra_sql(FIXTURE).await;
    let root = Ui::login(&h, "root@example.test").await;
    let v = root
        .post(
            "/ui/settings/general",
            json!({"action": "submit", "values": {"fqdn": "https://outside.example.com", "instance_timezone": "UTC"}}),
        )
        .await;
    assert_eq!(names(&v["conflicts"]), vec!["another resource"], "{v}");
    assert_eq!(v["conflicts"][0]["resource_link"], Value::Null);
    assert!(!v.to_string().contains("outside-app"), "{v}");
    h.finish().await;
}
