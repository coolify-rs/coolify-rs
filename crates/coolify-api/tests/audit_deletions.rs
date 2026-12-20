//! `Auditable` `deleted` events of the rows that a team or account deletion removes.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{APP_KEY, Harness, PASSWORD};
use coolify_compat::Encrypter;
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
}

type EventRow = (
    String,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

async fn events(h: &Harness, team_id: i64) -> Vec<EventRow> {
    sqlx::query_as(
        "SELECT event, team_id, resource_type, resource_uuid, resource_name, metadata::text, changes \
         FROM audit_events WHERE team_id = $1 ORDER BY id",
    )
    .bind(team_id)
    .fetch_all(h.tdb.db.pool())
    .await
    .unwrap()
}

// Logging in to the team under test writes the first event. Check it explicitly
// so the deletion assertions still see every subsequent event in order.
fn after_login(events: &[EventRow]) -> &[EventRow] {
    let (login, rest) = events.split_first().unwrap();
    assert_eq!(login.0, "auth.user.login_succeeded");
    rest
}

fn changes(row: &EventRow) -> Value {
    let plain = Encrypter::new(APP_KEY)
        .unwrap()
        .decrypt_string(row.6.as_deref().unwrap())
        .unwrap();
    serde_json::from_str(&plain).unwrap()
}

#[tokio::test]
async fn deleting_a_team_audits_its_keys_tags_variables_and_storages_without_secrets() {
    let h = Harness::new().await;
    sqlx::raw_sql(
        "INSERT INTO private_keys (id, uuid, name, description, private_key, is_git_related, team_id, created_at, updated_at, fingerprint) \
           VALUES (950, 'key-uuid', 'Deploy Key', 'prod key', 'PRIVATE-KEY-BODY', true, 1, '2026-01-01 00:00:00', '2026-01-01 00:00:00', 'SHA256:fp'); \
         INSERT INTO tags (id, uuid, name, team_id, created_at, updated_at) \
           VALUES (951, 'tag-uuid', 'nightly', 1, '2026-01-01 00:00:00', '2026-01-01 00:00:00'); \
         INSERT INTO shared_environment_variables (id, key, value, is_shown_once, type, team_id, created_at, updated_at, is_multiline, version, is_literal, comment) \
           VALUES (952, 'SHARED_VAR', 'SHARED-SECRET-VALUE', true, 'team', 1, '2026-01-01 00:00:00', '2026-01-01 00:00:00', false, '4.0.0', true, 'note'); \
         INSERT INTO s3_storages (id, uuid, name, description, region, key, secret, bucket, endpoint, team_id, created_at, updated_at, is_usable, unusable_email_sent, use_path_style_endpoint, type, private_key_id, sftp_host_key, skip_tls_verification) \
           VALUES (953, 'store-uuid', 'Backups', 'nightly backups', 'us-east-1', 'ACCESS-KEY-SECRET', 'STORAGE-SECRET', 'bucket', 'https://s3.example.test', 1, '2026-01-01 00:00:00', '2026-01-01 00:00:00', true, false, true, 's3', NULL, NULL, false);",
    )
    .execute(h.tdb.db.pool())
    .await
    .unwrap();

    let alice = Ui::login(&h, "alice@example.test").await;
    let r = alice.send("POST", "/ui/team/danger", Some(json!({}))).await;
    assert_eq!(r.status, 200, "{}", r.body);

    let rows = events(&h, 1).await;
    let rows = after_login(&rows);
    let names: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(
        names,
        [
            "ui.private_key.deleted",
            "ui.tag.deleted",
            "ui.shared_environment_variable.deleted",
            "ui.s3_storage.deleted",
            "ui.team.deleted",
        ]
    );

    let key = &rows[0];
    assert_eq!(key.2.as_deref(), Some("private_key"));
    assert_eq!(key.3.as_deref(), Some("key-uuid"));
    assert_eq!(key.4.as_deref(), Some("Deploy Key"));
    let metadata: Value = serde_json::from_str(key.5.as_deref().unwrap()).unwrap();
    assert_eq!(
        metadata,
        json!({
            "team_id": 1,
            "private_key_uuid": "key-uuid",
            "private_key_name": "Deploy Key",
            "changed_fields": [],
        })
    );
    let key_changes = changes(key);
    assert_eq!(
        key_changes["name"],
        json!({"old": "Deploy Key", "new": null})
    );
    assert_eq!(
        key_changes["description"],
        json!({"old": "prod key", "new": null})
    );
    assert_eq!(
        key_changes["is_git_related"],
        json!({"old": true, "new": null})
    );
    assert_eq!(
        key_changes["fingerprint"],
        json!({"old": "SHA256:fp", "new": null})
    );
    assert!(key_changes.get("private_key").is_none());
    assert!(key_changes.get("id").is_none());
    assert!(key_changes.get("uuid").is_none());
    assert!(key_changes.get("team_id").is_none());
    assert!(!key.6.as_deref().unwrap().contains("PRIVATE-KEY-BODY"));

    let tag = &rows[1];
    assert_eq!(tag.2.as_deref(), Some("tag"));
    assert_eq!(tag.3.as_deref(), Some("tag-uuid"));
    assert_eq!(tag.4.as_deref(), Some("nightly"));
    assert_eq!(
        changes(tag),
        json!({"name": {"old": "nightly", "new": null}})
    );

    let variable = &rows[2];
    assert_eq!(variable.2.as_deref(), Some("shared_environment_variable"));
    assert_eq!(variable.3, None);
    assert_eq!(variable.4.as_deref(), Some("SHARED_VAR"));
    let metadata: Value = serde_json::from_str(variable.5.as_deref().unwrap()).unwrap();
    assert_eq!(
        metadata,
        json!({
            "team_id": 1,
            "shared_environment_variable_uuid": null,
            "shared_environment_variable_name": "SHARED_VAR",
            "changed_fields": [],
        })
    );
    let variable_changes = changes(variable);
    assert_eq!(
        variable_changes["key"],
        json!({"old": "SHARED_VAR", "new": null})
    );
    assert_eq!(
        variable_changes["is_shown_once"],
        json!({"old": true, "new": null})
    );
    assert_eq!(
        variable_changes["is_multiline"],
        json!({"old": false, "new": null})
    );
    assert_eq!(
        variable_changes["version"],
        json!({"old": "4.0.0", "new": null})
    );
    assert_eq!(
        variable_changes["is_literal"],
        json!({"old": true, "new": null})
    );
    assert_eq!(
        variable_changes["comment"],
        json!({"old": "note", "new": null})
    );
    assert!(variable_changes.get("value").is_none());
    assert!(
        !variable
            .6
            .as_deref()
            .unwrap()
            .contains("SHARED-SECRET-VALUE")
    );

    let storage = &rows[3];
    assert_eq!(storage.2.as_deref(), Some("s3_storage"));
    assert_eq!(storage.3.as_deref(), Some("store-uuid"));
    assert_eq!(storage.4.as_deref(), Some("Backups"));
    let storage_changes = changes(storage);
    assert_eq!(
        storage_changes["endpoint"],
        json!({"old": "https://s3.example.test", "new": null})
    );
    assert_eq!(
        storage_changes["is_usable"],
        json!({"old": true, "new": null})
    );
    assert!(storage_changes.get("key").is_none());
    assert!(storage_changes.get("secret").is_none());
    assert!(storage_changes.get("team_id").is_none());
    assert!(!storage.6.as_deref().unwrap().contains("ACCESS-KEY-SECRET"));
    assert!(!storage.6.as_deref().unwrap().contains("STORAGE-SECRET"));
    h.finish().await;
}

#[tokio::test]
async fn deleting_an_account_audits_the_resources_of_its_deleted_teams() {
    let h = Harness::new().await;
    sqlx::raw_sql(
        "INSERT INTO private_keys (id, uuid, name, private_key, team_id, created_at, updated_at) \
           VALUES (960, 'carol-key', 'Carol Key', 'CAROL-PRIVATE', 2, '2026-01-01 00:00:00', '2026-01-01 00:00:00'); \
         INSERT INTO tags (id, uuid, name, team_id, created_at, updated_at) \
           VALUES (961, 'carol-tag', 'carol', 2, '2026-01-01 00:00:00', '2026-01-01 00:00:00'); \
         INSERT INTO shared_environment_variables (id, key, value, type, team_id, created_at, updated_at) \
           VALUES (962, 'CAROL_VAR', 'CAROL-SECRET', 'team', 2, '2026-01-01 00:00:00', '2026-01-01 00:00:00');",
    )
    .execute(h.tdb.db.pool())
    .await
    .unwrap();

    let carol = Ui::login(&h, "carol@example.test").await;
    let r = carol
        .send(
            "POST",
            "/ui/profile/delete",
            Some(json!({"password": PASSWORD})),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.body);

    let rows = events(&h, 2).await;
    let rows = after_login(&rows);
    let names: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(
        names,
        [
            "ui.private_key.deleted",
            "ui.tag.deleted",
            "ui.shared_environment_variable.deleted",
            "ui.team.deleted",
        ]
    );
    assert_eq!(
        changes(&rows[0])["name"],
        json!({"old": "Carol Key", "new": null})
    );
    assert_eq!(
        changes(&rows[1])["name"],
        json!({"old": "carol", "new": null})
    );
    assert!(changes(&rows[2]).get("value").is_none());
    h.finish().await;
}

#[tokio::test]
async fn deleting_a_user_audits_the_git_sources_of_their_team_without_credentials() {
    let h = Harness::new().await;
    sqlx::raw_sql(
        "INSERT INTO users (id, name, email, password, created_at, updated_at) \
           SELECT 4, 'Dave Owner', 'dave@example.test', password, now(), now() FROM users WHERE id = 1; \
         INSERT INTO teams (id, name, personal_team, created_at, updated_at) \
           VALUES (3, 'Dave Team', true, now(), now()); \
         INSERT INTO team_user (team_id, user_id, role) VALUES (3, 4, 'owner'); \
         INSERT INTO github_apps (id, uuid, name, organization, api_url, html_url, client_secret, webhook_secret, team_id, is_system_wide, is_public, created_at, updated_at) \
           VALUES (970, 'gh-uuid', 'GitHub Source', 'org', 'https://api.github.test', 'https://github.test', 'GH-CLIENT-SECRET', 'GH-WEBHOOK-SECRET', 3, false, false, now(), now()); \
         INSERT INTO gitlab_apps (id, uuid, name, api_url, html_url, app_secret, webhook_token, client_secret, access_token, refresh_token, team_id, is_system_wide, is_public, created_at, updated_at) \
           VALUES (971, 'gl-uuid', 'GitLab Source', 'https://gitlab.test/api', 'https://gitlab.test', 'GL-APP-SECRET', 'GL-WEBHOOK-TOKEN', 'GL-CLIENT-SECRET', 'GL-ACCESS-TOKEN', 'GL-REFRESH-TOKEN', 3, false, false, now(), now()); \
         INSERT INTO gitea_apps (id, uuid, name, api_url, html_url, client_secret, access_token, refresh_token, webhook_secret, team_id, is_system_wide, is_public, created_at, updated_at) \
           VALUES (972, 'gt-uuid', 'Gitea Source', 'https://gitea.test/api', 'https://gitea.test', 'GT-CLIENT-SECRET', 'GT-ACCESS-TOKEN', 'GT-REFRESH-TOKEN', 'GT-WEBHOOK-SECRET', 3, false, false, now(), now());",
    )
    .execute(h.tdb.db.pool())
    .await
    .unwrap();

    let root = Ui::login(&h, "root@example.test").await;
    let r = root
        .send(
            "POST",
            "/ui/team/admin/4/delete",
            Some(json!({"password": PASSWORD})),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.body);

    let rows = events(&h, 3).await;
    let names: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(
        names,
        [
            "ui.github_app.deleted",
            "ui.gitlab_app.deleted",
            "ui.gitea_app.deleted",
            "ui.team.deleted",
        ]
    );
    let github = changes(&rows[0]);
    assert_eq!(github["name"], json!({"old": "GitHub Source", "new": null}));
    assert!(github.get("client_secret").is_none());
    assert!(github.get("webhook_secret").is_none());
    let gitlab = changes(&rows[1]);
    assert!(gitlab.get("webhook_token").is_none());
    assert!(gitlab.get("app_secret").is_none());
    assert!(gitlab.get("client_secret").is_none());
    assert!(gitlab.get("access_token").is_none());
    assert!(gitlab.get("refresh_token").is_none());
    let gitea = changes(&rows[2]);
    assert!(gitea.get("client_secret").is_none());
    assert!(gitea.get("access_token").is_none());
    assert!(gitea.get("refresh_token").is_none());
    assert!(gitea.get("webhook_secret").is_none());
    for row in &rows[..3] {
        let encrypted = row.6.as_deref().unwrap();
        for secret in [
            "GH-CLIENT-SECRET",
            "GH-WEBHOOK-SECRET",
            "GL-APP-SECRET",
            "GL-WEBHOOK-TOKEN",
            "GL-CLIENT-SECRET",
            "GL-ACCESS-TOKEN",
            "GL-REFRESH-TOKEN",
            "GT-CLIENT-SECRET",
            "GT-ACCESS-TOKEN",
            "GT-REFRESH-TOKEN",
            "GT-WEBHOOK-SECRET",
        ] {
            assert!(!encrypted.contains(secret), "{secret} leaked in changes");
        }
    }

    // `ui.user.deleted` is recorded before the deleted user's identity is scrubbed. The
    // admin actor stays, while the target's name and email are replaced.
    let deleted_event: (
        Option<String>,
        Option<i64>,
        Option<String>,
        Option<String>,
        String,
    ) = sqlx::query_as(
        "SELECT actor_type, actor_id, resource_name, description, metadata::text \
         FROM audit_events WHERE event = 'ui.user.deleted' ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(h.tdb.db.pool())
    .await
    .unwrap();
    assert_eq!(deleted_event.0.as_deref(), Some("user"));
    assert_eq!(deleted_event.1, Some(0));
    assert_eq!(deleted_event.2.as_deref(), Some("[deleted user]"));
    assert_eq!(deleted_event.3.as_deref(), Some("[deleted user] Deleted"));
    assert!(!deleted_event.4.contains("Dave Owner"));
    assert!(!deleted_event.4.contains("dave@example.test"));
    h.finish().await;
}

#[tokio::test]
async fn a_row_skipped_by_a_delete_trigger_is_not_audited_as_deleted() {
    let h = Harness::new().await;
    sqlx::raw_sql(
        "INSERT INTO private_keys (id, uuid, name, private_key, team_id, created_at, updated_at) \
           VALUES (955, 'keep-key', 'Kept Key', 'KEPT-SECRET', 1, '2026-01-01 00:00:00', '2026-01-01 00:00:00'), \
                  (956, 'gone-key', 'Gone Key', 'GONE-SECRET', 1, '2026-01-01 00:00:00', '2026-01-01 00:00:00'); \
         CREATE FUNCTION keep_private_key_955() RETURNS trigger AS $$ \
         BEGIN \
           IF OLD.id = 955 THEN RETURN NULL; END IF; \
           RETURN OLD; \
         END; \
         $$ LANGUAGE plpgsql; \
         CREATE TRIGGER keep_private_key_955 BEFORE DELETE ON private_keys \
           FOR EACH ROW EXECUTE FUNCTION keep_private_key_955();",
    )
    .execute(h.tdb.db.pool())
    .await
    .unwrap();

    let alice = Ui::login(&h, "alice@example.test").await;
    let r = alice.send("POST", "/ui/team/danger", Some(json!({}))).await;
    assert_eq!(r.status, 200, "{}", r.body);

    let rows = events(&h, 1).await;
    let rows = after_login(&rows);
    let names: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(names, ["ui.private_key.deleted", "ui.team.deleted"]);
    assert_eq!(rows[0].4.as_deref(), Some("Gone Key"));
    let kept: i64 = sqlx::query_scalar("SELECT count(*) FROM private_keys WHERE id = 955")
        .fetch_one(h.tdb.db.pool())
        .await
        .unwrap();
    assert_eq!(kept, 1);
    let removed: i64 = sqlx::query_scalar("SELECT count(*) FROM private_keys WHERE id = 956")
        .fetch_one(h.tdb.db.pool())
        .await
        .unwrap();
    assert_eq!(removed, 0);
    h.finish().await;
}

#[tokio::test]
async fn system_wide_git_sources_move_to_the_root_team_without_deletion_events() {
    let h = Harness::new().await;
    sqlx::raw_sql(
        "INSERT INTO users (id, name, email, password, created_at, updated_at) \
           SELECT 5, 'Eve Owner', 'eve@example.test', password, now(), now() FROM users WHERE id = 0; \
         INSERT INTO teams (id, name, personal_team, created_at, updated_at) \
           VALUES (4, 'Eve Team', true, now(), now()); \
         INSERT INTO team_user (team_id, user_id, role) VALUES (4, 5, 'owner'); \
         INSERT INTO github_apps (id, uuid, name, api_url, html_url, team_id, is_system_wide, is_public, created_at, updated_at) \
           VALUES (980, 'sys-gh', 'System GitHub', 'https://api.github.test', 'https://github.test', 4, true, false, now(), now()), \
                  (981, 'team-gh', 'Team GitHub', 'https://api.github.test', 'https://github.test', 4, false, false, now(), now()); \
         INSERT INTO gitlab_apps (id, uuid, name, api_url, html_url, team_id, is_system_wide, is_public, created_at, updated_at) \
           VALUES (982, 'sys-gl', 'System GitLab', 'https://gitlab.test/api', 'https://gitlab.test', 4, true, false, now(), now()); \
         INSERT INTO gitea_apps (id, uuid, name, api_url, html_url, team_id, is_system_wide, is_public, created_at, updated_at) \
           VALUES (983, 'sys-gt', 'System Gitea', 'https://gitea.test/api', 'https://gitea.test', 4, true, false, now(), now());",
    )
    .execute(h.tdb.db.pool())
    .await
    .unwrap();

    let root = Ui::login(&h, "root@example.test").await;
    let r = root
        .send(
            "POST",
            "/ui/team/admin/5/delete",
            Some(json!({"password": PASSWORD})),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.body);

    let rows = events(&h, 4).await;
    let names: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(names, ["ui.github_app.deleted", "ui.team.deleted"]);
    assert_eq!(rows[0].4.as_deref(), Some("Team GitHub"));
    for statement in [
        "SELECT count(*) FROM github_apps WHERE id = 980 AND team_id = 0",
        "SELECT count(*) FROM gitlab_apps WHERE id = 982 AND team_id = 0",
        "SELECT count(*) FROM gitea_apps WHERE id = 983 AND team_id = 0",
    ] {
        let count: i64 = sqlx::query_scalar(statement)
            .fetch_one(h.tdb.db.pool())
            .await
            .unwrap();
        assert_eq!(count, 1, "{statement}");
    }
    let removed: i64 = sqlx::query_scalar("SELECT count(*) FROM github_apps WHERE id = 981")
        .fetch_one(h.tdb.db.pool())
        .await
        .unwrap();
    assert_eq!(removed, 0);
    h.finish().await;
}

#[tokio::test]
async fn deleting_an_account_anonymizes_the_events_it_just_created() {
    let h = Harness::new().await;
    sqlx::raw_sql(
        "INSERT INTO private_keys (id, uuid, name, private_key, team_id, created_at, updated_at) \
           VALUES (965, 'carol-key', 'Carol Key', 'CAROL-PRIVATE', 2, '2026-01-01 00:00:00', '2026-01-01 00:00:00');",
    )
    .execute(h.tdb.db.pool())
    .await
    .unwrap();

    let carol = Ui::login(&h, "carol@example.test").await;
    let r = carol
        .send(
            "POST",
            "/ui/profile/delete",
            Some(json!({"password": PASSWORD})),
        )
        .await;
    assert_eq!(r.status, 200, "{}", r.body);

    type ActorEvent = (
        String,
        Option<String>,
        Option<i64>,
        Option<String>,
        Option<String>,
    );
    let rows: Vec<ActorEvent> = sqlx::query_as(
        "SELECT event, actor_type, actor_id, actor_name, actor_email FROM audit_events \
         WHERE event IN ('ui.private_key.deleted', 'ui.team.deleted', 'ui.user.account_deleted') \
         ORDER BY id",
    )
    .fetch_all(h.tdb.db.pool())
    .await
    .unwrap();
    let names: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(
        names,
        [
            "ui.private_key.deleted",
            "ui.team.deleted",
            "ui.user.account_deleted"
        ]
    );
    for (event, actor_type, actor_id, actor_name, actor_email) in &rows {
        assert_eq!(actor_type.as_deref(), Some("user"), "{event}");
        assert_eq!(*actor_id, Some(3), "{event}");
        assert_eq!(actor_name.as_deref(), Some("[deleted user]"), "{event}");
        assert_eq!(actor_email.as_deref(), None, "{event}");
    }
    let leaked: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_events \
         WHERE actor_name = 'Carol Other' OR actor_email = 'carol@example.test' \
            OR metadata::text LIKE '%Carol Other%' OR metadata::text LIKE '%carol@example.test%' \
            OR resource_name = 'Carol Other'",
    )
    .fetch_one(h.tdb.db.pool())
    .await
    .unwrap();
    assert_eq!(leaked, 0);
    h.finish().await;
}
