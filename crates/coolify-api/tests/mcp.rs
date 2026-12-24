//! MCP server (`/mcp`) regression tests covering middleware gates, JSON-RPC 2.0
//! protocol, token ability & scope visibility, discovery/read/lifecycle tools,
//! REST action bridge, resources, prompts, redaction, and cross-team isolation.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::net::SocketAddr;

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::Request;
use common::{Harness, Resp};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const ROOT: Option<&str> = Some("acme_owner_root");
const WRITE: Option<&str> = Some("acme_owner_write");

async fn exec(h: &Harness, sql: &str) {
    sqlx::query(sql).execute(h.tdb.db.pool()).await.unwrap();
}

async fn enable_mcp(h: &Harness) {
    exec(
        h,
        "UPDATE instance_settings SET is_mcp_server_enabled = true WHERE id = 0",
    )
    .await;
    exec(
        h,
        "UPDATE teams SET is_mcp_server_enabled = true WHERE id IN (0, 1, 2)",
    )
    .await;
}

async fn create_token(
    h: &Harness,
    user: i64,
    team: &str,
    abilities: &str,
    scopes: Option<&str>,
) -> String {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static N: AtomicUsize = AtomicUsize::new(0);
    let plain = format!(
        "mcp-test-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::SeqCst)
    );
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO personal_access_tokens (tokenable_type, tokenable_id, name, token, team_id, abilities, scopes, created_at, updated_at) \
         VALUES ('App\\Models\\User', $1, 'mcp test', $2, $3, $4, $5::json, now(), now()) RETURNING id",
    )
    .bind(user)
    .bind(coolify_compat::hash_token(&plain))
    .bind(team)
    .bind(abilities)
    .bind(scopes)
    .fetch_one(h.tdb.db.pool())
    .await
    .unwrap();
    format!("{id}|{plain}")
}

async fn mcp_raw(h: &Harness, bearer: Option<&str>, body: Value) -> Resp {
    let auth;
    let mut headers: Vec<(&str, &str)> = vec![("accept", "application/json")];
    if let Some(t) = bearer {
        auth = format!("Bearer {t}");
        headers.push(("authorization", &auth));
    }
    h.request("POST", "/mcp", &headers, Some(body)).await
}

async fn mcp_from_peer(h: &Harness, token_name: &str, peer: SocketAddr, body: Value) -> Resp {
    let mut req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("accept", "application/json")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {}", h.token(token_name)))
        .body(Body::from(body.to_string()))
        .unwrap();
    req.extensions_mut().insert(ConnectInfo(peer));
    let res = h.app.clone().oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    Resp {
        status,
        ctype: String::new(),
        allow: None,
        set_cookie: None,
        csp: None,
        body: String::from_utf8(bytes.to_vec()).unwrap(),
    }
}

async fn mcp(h: &Harness, token_name: &str, method: &str, params: Value) -> Resp {
    let bearer = h.token(token_name).to_owned();
    mcp_raw(
        h,
        Some(&bearer),
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }),
    )
    .await
}

async fn mcp_with_bearer(h: &Harness, bearer: &str, method: &str, params: Value) -> Resp {
    mcp_raw(
        h,
        Some(bearer),
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        }),
    )
    .await
}

fn tool_result(resp: &Resp) -> (bool, Value) {
    assert_eq!(resp.status, 200, "body: {}", resp.body);
    let v = resp.json();
    assert!(
        v.get("error").is_none(),
        "unexpected JSON-RPC error: {}",
        resp.body
    );
    let result = &v["result"];
    let is_error = result["isError"].as_bool().unwrap_or(false);
    let text = result["content"][0]["text"].as_str().unwrap_or_default();
    if is_error {
        (true, Value::String(text.to_owned()))
    } else {
        let parsed: Value = serde_json::from_str(text)
            .unwrap_or_else(|e| panic!("tool text not JSON ({e}): {text}"));
        (false, parsed)
    }
}

async fn call_tool(h: &Harness, token_name: &str, name: &str, args: Value) -> (bool, Value) {
    let r = mcp(
        h,
        token_name,
        "tools/call",
        json!({"name": name, "arguments": args}),
    )
    .await;
    tool_result(&r)
}

struct Seeded {
    h: Harness,
    project_uuid: String,
    env_uuid: String,
    server_uuid: String,
    app_uuid: String,
    db_uuid: String,
    other_project_uuid: String,
}

async fn seed_infra() -> Seeded {
    let h = Harness::new().await;
    enable_mcp(&h).await;

    let pem = coolify_compat::sshkey::generate(coolify_compat::sshkey::KeyKind::Ed25519).unwrap();
    let key = h
        .call(
            "POST",
            "/api/v1/security/keys",
            WRITE,
            Some(json!({"name": "mcp key", "private_key": pem})),
        )
        .await;
    assert_eq!(key.status, 201, "{}", key.body);
    let key_uuid = key.json()["uuid"].as_str().unwrap().to_owned();

    let srv = h
        .call(
            "POST",
            "/api/v1/servers",
            WRITE,
            Some(json!({"name": "mcp-srv", "ip": "203.0.113.10", "private_key_uuid": key_uuid})),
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
        .call(
            "POST",
            "/api/v1/projects",
            WRITE,
            Some(json!({"name": "Alpha Project", "description": "Primary"})),
        )
        .await;
    assert_eq!(proj.status, 201, "{}", proj.body);
    let project_uuid = proj.json()["uuid"].as_str().unwrap().to_owned();

    let envs = h
        .get(
            &format!("/api/v1/projects/{project_uuid}/environments"),
            "acme_owner_read",
        )
        .await
        .json();
    let env_uuid = envs[0]["uuid"].as_str().unwrap().to_owned();

    let app = h
        .call(
            "POST",
            "/api/v1/applications/public",
            ROOT,
            Some(json!({
                "project_uuid": project_uuid,
                "server_uuid": server_uuid,
                "environment_name": "production",
                "git_repository": "https://github.com/coollabsio/coolify-examples",
                "git_branch": "main",
                "build_pack": "nixpacks",
                "ports_exposes": "3000",
                "name": "web-frontend",
                "domains": "https://web.example.test",
                "build_command": "npm run build --secret=topsecret123"
            })),
        )
        .await;
    assert_eq!(app.status, 201, "{}", app.body);
    let app_uuid = app.json()["uuid"].as_str().unwrap().to_owned();

    let db = h
        .call(
            "POST",
            "/api/v1/databases/postgresql",
            ROOT,
            Some(json!({
                "project_uuid": project_uuid,
                "server_uuid": server_uuid,
                "environment_name": "production",
                "name": "main-pg",
                "postgres_password": "super-secret-pg-password"
            })),
        )
        .await;
    assert_eq!(db.status, 201, "{}", db.body);
    let db_uuid = db.json()["uuid"].as_str().unwrap().to_owned();

    // Another team's project (Carol, team 2) for isolation checks.
    let other_proj = h
        .call(
            "POST",
            "/api/v1/projects",
            Some("carol_root"),
            Some(json!({"name": "Carol Secret Project"})),
        )
        .await;
    assert_eq!(other_proj.status, 201, "{}", other_proj.body);
    let other_project_uuid = other_proj.json()["uuid"].as_str().unwrap().to_owned();

    Seeded {
        h,
        project_uuid,
        env_uuid,
        server_uuid,
        app_uuid,
        db_uuid,
        other_project_uuid,
    }
}

#[tokio::test]
async fn middleware_gates_enforce_instance_ip_auth_team_and_member_access() {
    let h = Harness::new().await;

    // 1. Instance MCP disabled by default -> 404 even with a valid root token.
    let r = mcp(&h, "acme_owner_root", "initialize", json!({})).await;
    assert_eq!(r.status, 404, "{}", r.body);

    // Enable instance MCP via the existing API endpoint.
    let en = h
        .call("POST", "/api/v1/mcp/enable", Some("root_root"), None)
        .await;
    assert_eq!(en.status, 200, "{}", en.body);

    // 2. IP allowlist blocks before authentication (both without ConnectInfo and with ConnectInfo).
    exec(
        &h,
        "UPDATE instance_settings SET allowed_ips = '198.51.100.1' WHERE id = 0",
    )
    .await;
    let r = mcp(&h, "acme_owner_root", "initialize", json!({})).await;
    r.assert(
        403,
        r#"{"success":false,"message":"You are not allowed to access the API."}"#,
    );
    let r = mcp_from_peer(
        &h,
        "acme_owner_root",
        SocketAddr::from(([198, 51, 100, 2], 45678)),
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
    )
    .await;
    r.assert(
        403,
        r#"{"success":false,"message":"You are not allowed to access the API."}"#,
    );
    exec(
        &h,
        "UPDATE teams SET is_mcp_server_enabled = true WHERE id = 1",
    )
    .await;
    let r = mcp_from_peer(
        &h,
        "acme_owner_root",
        SocketAddr::from(([198, 51, 100, 1], 45678)),
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["result"]["serverInfo"]["name"], json!("Coolify"));
    exec(
        &h,
        "UPDATE instance_settings SET allowed_ips = '0.0.0.0' WHERE id = 0",
    )
    .await;

    // 3. Missing / invalid / expired token -> 401.
    let r = mcp_raw(
        &h,
        None,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}),
    )
    .await;
    r.assert(401, r#"{"message":"Unauthenticated."}"#);

    let r = mcp(&h, "acme_owner_expired", "initialize", json!({})).await;
    r.assert(401, r#"{"message":"Unauthenticated."}"#);

    // 4. Foreign team token -> 401 Invalid token.
    let r = mcp(&h, "alice_foreign_team", "initialize", json!({})).await;
    r.assert(401, r#"{"message":"Invalid token."}"#);

    // 5. Team MCP disabled -> 403.
    exec(
        &h,
        "UPDATE teams SET is_mcp_server_enabled = false WHERE id = 1",
    )
    .await;
    let r = mcp(&h, "acme_owner_root", "initialize", json!({})).await;
    r.assert(
        403,
        r#"{"message":"MCP server is disabled for this team."}"#,
    );

    // Re-enable team MCP.
    exec(
        &h,
        "UPDATE teams SET is_mcp_server_enabled = true WHERE id = 1",
    )
    .await;

    // 6. Member token exceeding creator access -> HTTP 200 JSON-RPC error -32003 + audit event.
    exec(
        &h,
        r#"UPDATE team_user SET access = '[{"scope":"project","uuid":"missing","levels":["read"]}]' WHERE team_id = 1 AND user_id = 2"#,
    )
    .await;
    let r = mcp(&h, "acme_member_read", "initialize", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    let body = r.json();
    assert_eq!(body["jsonrpc"], json!("2.0"));
    assert_eq!(body["id"], json!(1));
    assert_eq!(body["error"]["code"], json!(-32003));
    assert_eq!(
        body["error"]["message"],
        json!(coolify_api::auth::EXCEEDS_ACCESS_MESSAGE)
    );
    let audited: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM audit_events WHERE event = 'api.auth.token_exceeds_access'",
    )
    .fetch_one(h.tdb.db.pool())
    .await
    .unwrap();
    assert_eq!(audited, 1);

    h.finish().await;
}

#[tokio::test]
async fn jsonrpc_protocol_initialize_notifications_ping_prompts_and_resources() {
    let s = seed_infra().await;

    // Initialize
    let r = mcp(
        &s.h,
        "acme_owner_read",
        "initialize",
        json!({"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "test", "version": "1.0"}}),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let v = r.json();
    assert_eq!(v["jsonrpc"], json!("2.0"));
    assert_eq!(v["id"], json!(1));
    assert_eq!(v["result"]["serverInfo"]["name"], json!("Coolify"));
    assert_eq!(v["result"]["serverInfo"]["version"], json!("0.3.0"));
    assert!(
        v["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("coolify_help")
    );
    assert!(v["result"]["capabilities"]["tools"].is_object());
    assert!(v["result"]["capabilities"]["resources"].is_object());
    assert!(v["result"]["capabilities"]["prompts"].is_object());

    // Notification -> 202 Accepted
    let r = mcp_raw(
        &s.h,
        Some(s.h.token("acme_owner_read")),
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
    )
    .await;
    assert_eq!(r.status, 202, "{}", r.body);

    // Ping -> {}
    let r = mcp(&s.h, "acme_owner_read", "ping", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["result"], json!({}));

    // Unknown method -> -32601
    let r = mcp(&s.h, "acme_owner_read", "no/such/method", json!({})).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert_eq!(r.json()["error"]["code"], json!(-32601));

    // Prompts list + get
    let r = mcp(&s.h, "acme_owner_read", "prompts/list", json!({})).await;
    let prompts = r.json()["result"]["prompts"].as_array().unwrap().clone();
    let names: Vec<&str> = prompts
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec!["troubleshoot_application", "explain_failed_deploy"]
    );

    let r = mcp(
        &s.h,
        "acme_owner_read",
        "prompts/get",
        json!({"name": "troubleshoot_application", "arguments": {"uuid": s.app_uuid}}),
    )
    .await;
    let text = r.json()["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(text.contains(&s.app_uuid));

    let r = mcp(
        &s.h,
        "acme_owner_read",
        "prompts/get",
        json!({"name": "explain_failed_deploy", "arguments": {"application_uuid": s.app_uuid}}),
    )
    .await;
    let text = r.json()["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(text.contains(&s.app_uuid));

    // Resources list + templates/list + read
    let r = mcp(&s.h, "acme_owner_read", "resources/list", json!({})).await;
    assert_eq!(
        r.json()["result"]["resources"][0]["uri"],
        json!("coolify://overview")
    );

    let r = mcp(
        &s.h,
        "acme_owner_read",
        "resources/templates/list",
        json!({}),
    )
    .await;
    assert_eq!(
        r.json()["result"]["resourceTemplates"][0]["uriTemplate"],
        json!("coolify://application/{uuid}")
    );

    let r = mcp(
        &s.h,
        "acme_owner_read",
        "resources/read",
        json!({"uri": "coolify://overview"}),
    )
    .await;
    let overview: Value =
        serde_json::from_str(r.json()["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(overview["counts"]["servers"], json!(1));
    assert_eq!(overview["counts"]["projects"], json!(1));
    assert_eq!(overview["projects"][0]["counts"]["applications"], json!(1));
    assert_eq!(overview["projects"][0]["counts"]["databases"], json!(1));

    let r = mcp(
        &s.h,
        "acme_owner_read",
        "resources/read",
        json!({"uri": format!("coolify://application/{}", s.app_uuid)}),
    )
    .await;
    let app_res: Value =
        serde_json::from_str(r.json()["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(app_res["uuid"], json!(s.app_uuid));
    assert_eq!(app_res["name"], json!("web-frontend"));

    // Cross-team isolation on application resource
    let r = mcp(
        &s.h,
        "carol_root",
        "resources/read",
        json!({"uri": format!("coolify://application/{}", s.app_uuid)}),
    )
    .await;
    assert!(r.json().get("error").is_some(), "{}", r.body);

    s.h.finish().await;
}

#[tokio::test]
async fn upstream_contract_probe() {
    let s = seed_infra().await;
    exec(&s.h, "INSERT INTO github_apps (uuid,name,api_url,html_url,team_id,is_public) VALUES ('gh','gh','https://github.test','https://github.test',1,false)").await;
    let mut snapshot = json!({});
    for method in [
        "initialize",
        "tools/list",
        "prompts/list",
        "resources/list",
        "resources/templates/list",
    ] {
        let res = mcp(&s.h, "acme_owner_root", method, json!({})).await;
        snapshot[method] = res.json()["result"].clone();
    }
    snapshot["page"] = mcp(&s.h, "acme_owner_root", "tools/list", json!({"per_page":2}))
        .await
        .json()["result"]
        .clone();
    snapshot["read"] = mcp(&s.h, "acme_owner_read", "tools/list", json!({}))
        .await
        .json()["result"]
        .clone();
    s.h.finish().await;
    if let Ok(path) = std::env::var("MCP_SNAPSHOT") {
        std::fs::write(path, serde_json::to_vec_pretty(&snapshot).unwrap()).unwrap();
    }
    let oracle: Value =
        serde_json::from_str(include_str!("../../../compat/mcp/upstream-4.7.9.json")).unwrap();
    for key in [
        "initialize",
        "page",
        "resources/list",
        "resources/templates/list",
        "prompts/list",
        "tools/list",
    ] {
        assert!(
            snapshot[key] == oracle["root"][key],
            "PHP mismatch for {key}"
        );
    }
    assert!(
        snapshot["read"] == oracle["read"]["tools/list"],
        "PHP mismatch for read-only"
    );
    assert_eq!(
        snapshot["tools/list"]["tools"].as_array().unwrap().len(),
        83
    );
}

#[tokio::test]
async fn tools_list_respects_abilities_scopes_and_github_apps() {
    let s = seed_infra().await;

    // 1. Root token sees all tools except github repos/branches (no github_apps row yet).
    let r = mcp(&s.h, "acme_owner_root", "tools/list", json!({})).await;
    let root_tools: Vec<String> = r.json()["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(root_tools.len(), 81);
    assert!(!root_tools.contains(&"list_github_repositories".to_owned()));
    assert!(!root_tools.contains(&"list_github_branches".to_owned()));
    assert!(root_tools.contains(&"control".to_owned()));
    assert!(root_tools.contains(&"manage_application".to_owned()));
    assert!(root_tools.contains(&"get_logs".to_owned()));
    assert!(root_tools.contains(&"get_env_values".to_owned()));

    // 2. Read-only token hides write/deploy/sensitive tools.
    let r = mcp(&s.h, "acme_owner_read", "tools/list", json!({})).await;
    let read_tools: Vec<String> = r.json()["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(read_tools.contains(&"coolify_help".to_owned()));
    assert!(read_tools.contains(&"list_servers".to_owned()));
    assert!(read_tools.contains(&"manage_proxy".to_owned())); // has read `get` action
    assert!(!read_tools.contains(&"control".to_owned()));
    assert!(!read_tools.contains(&"deploy".to_owned()));
    assert!(!read_tools.contains(&"cancel_deployment".to_owned()));
    assert!(!read_tools.contains(&"get_logs".to_owned()));
    assert!(!read_tools.contains(&"get_env_values".to_owned()));
    assert!(!read_tools.contains(&"manage_application".to_owned()));
    assert!(!read_tools.contains(&"create_application".to_owned()));

    // Calling a hidden tool directly is rejected.
    let r = mcp(
        &s.h,
        "acme_owner_read",
        "tools/call",
        json!({"name": "manage_application", "arguments": {"action": "update", "uuid": s.app_uuid}}),
    )
    .await;
    assert_eq!(r.json()["error"]["code"], json!(-32602));

    // 3. Scoped token hides all TEAM_LEVEL_TOOLS and servers in overview.
    let scoped = create_token(
        &s.h,
        1,
        "1",
        r#"["root"]"#,
        Some(&format!(
            r#"[{{"scope":"project","uuid":"{}"}}]"#,
            s.project_uuid
        )),
    )
    .await;
    let r = mcp_with_bearer(&s.h, &scoped, "tools/list", json!({})).await;
    let scoped_tools: Vec<String> = r.json()["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(scoped_tools.contains(&"list_projects".to_owned()));
    assert!(scoped_tools.contains(&"list_applications".to_owned()));
    assert!(!scoped_tools.contains(&"list_servers".to_owned()));
    assert!(!scoped_tools.contains(&"get_server".to_owned()));
    assert!(!scoped_tools.contains(&"get_current_team".to_owned()));
    assert!(!scoped_tools.contains(&"manage_server".to_owned()));
    assert!(!scoped_tools.contains(&"manage_private_key".to_owned()));

    let r = mcp_with_bearer(
        &s.h,
        &scoped,
        "tools/call",
        json!({"name": "get_infrastructure_overview", "arguments": {}}),
    )
    .await;
    let (is_err, payload) = tool_result(&r);
    assert!(!is_err);
    assert_eq!(payload["data"]["servers"], json!([]));
    assert_eq!(payload["data"]["counts"]["servers"], json!(0));
    assert_eq!(payload["data"]["counts"]["projects"], json!(1));

    s.h.finish().await;
}

#[tokio::test]
async fn discovery_and_read_tools_enforce_scrubbing_redaction_and_team_isolation() {
    let s = seed_infra().await;

    // coolify_help overview + topic + search
    let (is_err, help) = call_tool(&s.h, "acme_owner_read", "coolify_help", json!({})).await;
    assert!(!is_err);
    assert!(help["data"]["read_tools"]["list_applications"].is_string());
    assert!(help["data"]["recipes"]["deploy_app_from_git"].is_string());

    let (is_err, topic) = call_tool(
        &s.h,
        "acme_owner_read",
        "coolify_help",
        json!({"topic": "deploy_app_from_git"}),
    )
    .await;
    assert!(!is_err);
    let steps = topic["data"]["steps"].as_array().unwrap();
    // Read-only token: list_projects available=true, create_application available=false.
    assert_eq!(steps[0]["available"], json!(true));
    assert_eq!(
        steps
            .iter()
            .find(|st| st["tool"] == "create_application")
            .unwrap()["available"],
        json!(false)
    );

    // get_infrastructure_overview
    let (is_err, ov) = call_tool(
        &s.h,
        "acme_owner_read",
        "get_infrastructure_overview",
        json!({}),
    )
    .await;
    assert!(!is_err);
    assert_eq!(ov["data"]["counts"]["servers"], json!(1));
    assert_eq!(ov["data"]["counts"]["projects"], json!(1));
    assert_eq!(ov["data"]["counts"]["applications"], json!(1));
    assert_eq!(ov["data"]["counts"]["databases"], json!(1));

    // search_resources finds app by domain and never leaks other team's project
    let (is_err, sr) = call_tool(
        &s.h,
        "acme_owner_read",
        "search_resources",
        json!({"query": "web.example.test"}),
    )
    .await;
    assert!(!is_err);
    assert_eq!(sr["data"]["count"], json!(1));
    assert_eq!(sr["data"]["results"][0]["uuid"], json!(s.app_uuid));

    let (is_err, sr_other) = call_tool(
        &s.h,
        "acme_owner_read",
        "search_resources",
        json!({"query": "Carol"}),
    )
    .await;
    assert!(!is_err);
    assert_eq!(sr_other["data"]["count"], json!(0));

    // list_unhealthy_resources sample_only=true and full mode
    let (is_err, unh) = call_tool(
        &s.h,
        "acme_owner_read",
        "list_unhealthy_resources",
        json!({"sample_only": true}),
    )
    .await;
    assert!(!is_err);
    assert_eq!(unh["data"]["sample_only"], json!(true));
    assert!(unh["data"]["summary"]["total"].as_i64().unwrap() >= 1);

    let (is_err, unh_full) = call_tool(
        &s.h,
        "acme_owner_read",
        "list_unhealthy_resources",
        json!({"sample_only": false}),
    )
    .await;
    assert!(!is_err);
    assert!(unh_full["data"]["unhealthy"].is_array());
    assert!(unh_full["_pagination"].is_object());

    // get_application: read token scrubs build_command & id; read:sensitive exposes build_command
    let (is_err, app_r) = call_tool(
        &s.h,
        "acme_owner_read",
        "get_application",
        json!({"uuid": s.app_uuid}),
    )
    .await;
    assert!(!is_err);
    assert!(app_r["data"].get("id").is_none());
    assert!(app_r["data"].get("build_command").is_none());
    // _actions omits hidden deploy/sensitive tools for read-only token
    let action_tools: Vec<&str> = app_r["_actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["tool"].as_str().unwrap())
        .collect();
    assert!(!action_tools.contains(&"deploy"));
    assert!(!action_tools.contains(&"control"));

    let (is_err, app_s) = call_tool(
        &s.h,
        "acme_owner_sensitive",
        "get_application",
        json!({"uuid": s.app_uuid}),
    )
    .await;
    assert!(!is_err);
    assert_eq!(
        app_s["data"]["build_command"],
        json!("npm run build --secret=topsecret123")
    );
    assert!(app_s["data"].get("id").is_none());

    // get_database: never exposes postgres_password or internal_db_url even with root
    let (is_err, db_r) = call_tool(
        &s.h,
        "acme_owner_root",
        "get_database",
        json!({"uuid": s.db_uuid}),
    )
    .await;
    assert!(!is_err);
    assert!(db_r["data"].get("postgres_password").is_none());
    assert!(db_r["data"].get("internal_db_url").is_none());
    assert!(db_r["data"].get("id").is_none());

    // get_server: never exposes sentinel_token or id
    let (is_err, srv_r) = call_tool(
        &s.h,
        "acme_owner_root",
        "get_server",
        json!({"uuid": s.server_uuid}),
    )
    .await;
    assert!(!is_err);
    assert!(srv_r["data"].get("id").is_none());
    assert!(srv_r["data"]["settings"].get("sentinel_token").is_none());
    assert_eq!(srv_r["data"]["is_reachable"], json!(true));

    // get_server_domains + get_server_resources + list_destinations + get_destination
    let (is_err, dom) = call_tool(
        &s.h,
        "acme_owner_read",
        "get_server_domains",
        json!({"uuid": s.server_uuid}),
    )
    .await;
    assert!(!is_err);
    assert_eq!(
        dom["data"]["domains"][0]["domains"],
        json!(["web.example.test"])
    );

    let (is_err, res) = call_tool(
        &s.h,
        "acme_owner_read",
        "get_server_resources",
        json!({"uuid": s.server_uuid}),
    )
    .await;
    assert!(!is_err);
    assert_eq!(res["data"]["resources"].as_array().unwrap().len(), 2);

    let (is_err, dests) = call_tool(
        &s.h,
        "acme_owner_read",
        "list_destinations",
        json!({"server_uuid": s.server_uuid}),
    )
    .await;
    assert!(!is_err);
    let dest_uuid = dests["data"][0]["uuid"].as_str().unwrap().to_owned();
    let (is_err, dest) = call_tool(
        &s.h,
        "acme_owner_read",
        "get_destination",
        json!({"uuid": dest_uuid}),
    )
    .await;
    assert!(!is_err);
    assert_eq!(dest["data"]["uuid"], json!(dest_uuid));

    // list_service_templates works and never returns compose content
    let (is_err, tmpls) = call_tool(
        &s.h,
        "acme_owner_read",
        "list_service_templates",
        json!({"search": "wordpress", "per_page": 5}),
    )
    .await;
    assert!(!is_err);
    assert!(!tmpls["data"].as_array().unwrap().is_empty());
    assert!(tmpls["data"][0].get("compose").is_none());

    // get_environment by name & UUID
    let (is_err, env_r) = call_tool(
        &s.h,
        "acme_owner_read",
        "get_environment",
        json!({"project_uuid": s.project_uuid, "environment_name_or_uuid": "production"}),
    )
    .await;
    assert!(!is_err);
    assert_eq!(env_r["data"]["uuid"], json!(s.env_uuid));
    assert_eq!(env_r["data"]["counts"]["applications"], json!(1));

    // get_project cannot see Carol's project
    let (is_err, msg) = call_tool(
        &s.h,
        "acme_owner_read",
        "get_project",
        json!({"uuid": s.other_project_uuid}),
    )
    .await;
    assert!(is_err);
    assert!(msg.as_str().unwrap().contains("not found"));

    // get_logs preflight returns structured ok=false without SSH when app is not running
    let (is_err, logs) = call_tool(
        &s.h,
        "acme_owner_sensitive",
        "get_logs",
        json!({"resource": "application", "uuid": s.app_uuid}),
    )
    .await;
    assert!(!is_err);
    assert_eq!(logs["data"]["ok"], json!(false));
    assert_eq!(logs["data"]["reason"], json!("not_running"));

    // get_server_metrics reports disabled metrics cleanly
    let (is_err, msg) = call_tool(
        &s.h,
        "acme_owner_read",
        "get_server_metrics",
        json!({"server_uuid": s.server_uuid}),
    )
    .await;
    assert!(is_err);
    assert!(msg.as_str().unwrap().contains("Metrics are not enabled"));

    // Audit events recorded for MCP tool calls
    let calls: i64 =
        sqlx::query_scalar("SELECT count(*) FROM audit_events WHERE event = 'mcp.tool.called'")
            .fetch_one(s.h.tdb.db.pool())
            .await
            .unwrap();
    assert!(calls > 0);

    s.h.finish().await;
}

#[tokio::test]
async fn rest_actions_reuse_the_mounted_router_between_requests() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let mut h = Harness::new().await;
    enable_mcp(&h).await;
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let rest = h.app.clone().layer(axum::middleware::from_fn(
        move |req: axum::extract::Request, next: axum::middleware::Next| {
            count.fetch_add(1, Ordering::Relaxed);
            next.run(req)
        },
    ));
    h.app = coolify_api::mcp::routes(rest).with_state(h.state.clone());
    for name in ["First project", "Second project"] {
        let (is_error, result) = call_tool(
            &h,
            "acme_owner_root",
            "manage_project",
            json!({"action": "create", "data": {"name": name}}),
        )
        .await;
        assert!(!is_error, "{result}");
        assert!(result["data"]["uuid"].is_string());
    }
    h.finish().await;
    assert_eq!(calls.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn rest_action_tools_work_with_api_disabled_and_enforce_confirm_and_scrubbing() {
    let s = seed_infra().await;

    // Turn off the public REST API: MCP REST bridge must STILL work (upstream ApiAllowed.php).
    exec(
        &s.h,
        "UPDATE instance_settings SET is_api_enabled = false WHERE id = 0",
    )
    .await;

    // 1. manage_project create -> update -> delete (confirm required + delete ability required)
    let (is_err, created) = call_tool(
        &s.h,
        "acme_owner_root",
        "manage_project",
        json!({"action": "create", "data": {"name": "MCP Created", "description": "via bridge"}}),
    )
    .await;
    assert!(!is_err, "{created}");
    let new_uuid = created["data"]["uuid"].as_str().unwrap().to_owned();

    // Missing confirm=true on destructive delete
    let (is_err, msg) = call_tool(
        &s.h,
        "acme_owner_root",
        "manage_project",
        json!({"action": "delete", "uuid": new_uuid}),
    )
    .await;
    assert!(is_err);
    assert!(msg.as_str().unwrap().contains("confirm=true"));

    // Write-only token trying delete action gets missing ability error (not unknown action)
    let (is_err, msg) = call_tool(
        &s.h,
        "acme_owner_write",
        "manage_project",
        json!({"action": "delete", "uuid": new_uuid, "confirm": true}),
    )
    .await;
    assert!(is_err);
    assert_eq!(
        msg.as_str().unwrap(),
        "Missing required permissions: delete"
    );

    // Path traversal rejected
    let (is_err, msg) = call_tool(
        &s.h,
        "acme_owner_root",
        "manage_project",
        json!({"action": "update", "uuid": "../servers", "data": {"name": "bad"}}),
    )
    .await;
    assert!(is_err);
    assert!(msg.as_str().unwrap().contains("invalid characters"));

    // Confirmed delete succeeds
    let (is_err, del) = call_tool(
        &s.h,
        "acme_owner_root",
        "manage_project",
        json!({"action": "delete", "uuid": new_uuid, "confirm": true}),
    )
    .await;
    assert!(!is_err, "{del}");

    // 2. manage_env + list_env_keys (no values!) + get_env_values (requires read:sensitive)
    let (is_err, env_c) = call_tool(
        &s.h,
        "acme_owner_root",
        "manage_env",
        json!({
            "action": "create",
            "resource": "application",
            "uuid": s.app_uuid,
            "data": {"key": "API_SECRET", "value": "hunter2-secret-val"}
        }),
    )
    .await;
    assert!(!is_err, "{env_c}");

    let (is_err, keys) = call_tool(
        &s.h,
        "acme_owner_read",
        "list_env_keys",
        json!({"resource": "application", "uuid": s.app_uuid}),
    )
    .await;
    assert!(!is_err);
    let key_entry = keys["data"]["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["key"] == "API_SECRET")
        .unwrap();
    assert!(key_entry.get("value").is_none());
    assert!(key_entry.get("real_value").is_none());

    let (is_err, vals) = call_tool(
        &s.h,
        "acme_owner_root",
        "get_env_values",
        json!({"action": "list", "resource": "application", "uuid": s.app_uuid}),
    )
    .await;
    assert!(!is_err, "{vals}");
    let val_entry = vals["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["key"] == "API_SECRET")
        .unwrap();
    assert_eq!(val_entry["value"], json!("hunter2-secret-val"));

    // 3. manage_private_key never returns private_key even with root token
    let (is_err, keys_list) = call_tool(
        &s.h,
        "acme_owner_root",
        "manage_private_key",
        json!({"action": "list"}),
    )
    .await;
    assert!(!is_err, "{keys_list}");
    for k in keys_list["data"].as_array().unwrap() {
        assert!(k.get("private_key").is_none());
    }

    s.h.finish().await;
}

#[tokio::test]
async fn deployment_inspection_redaction_and_cancellation() {
    let s = seed_infra().await;

    let app_id: i64 = sqlx::query_scalar("SELECT id FROM applications WHERE uuid = $1")
        .bind(&s.app_uuid)
        .fetch_one(s.h.tdb.db.pool())
        .await
        .unwrap();
    let srv_id: i64 = sqlx::query_scalar("SELECT id FROM servers WHERE uuid = $1")
        .bind(&s.server_uuid)
        .fetch_one(s.h.tdb.db.pool())
        .await
        .unwrap();

    let logs_json = json!([
        {"output": "Step 1: building", "type": "stdout", "hidden": false},
        {"output": "hidden secret line", "type": "stdout", "hidden": true},
        {"output": "Error: Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig", "type": "stderr", "hidden": false}
    ])
    .to_string();

    sqlx::query(
        "INSERT INTO application_deployment_queues \
         (application_id, deployment_uuid, pull_request_id, force_rebuild, commit, status, server_id, application_name, server_name, logs, is_mcp, created_at, updated_at) \
         VALUES ($1, 'dep-mcp-1', 0, false, 'abc1234', 'queued', $2, 'web-frontend', 'mcp-srv', $3, true, now(), now())",
    )
    .bind(app_id.to_string())
    .bind(srv_id as i32)
    .bind(&logs_json)
    .execute(s.h.tdb.db.pool())
    .await
    .unwrap();

    // list_deployments returns queued deployment
    let (is_err, list) = call_tool(&s.h, "acme_owner_read", "list_deployments", json!({})).await;
    assert!(!is_err);
    assert_eq!(list["data"][0]["deployment_uuid"], json!("dep-mcp-1"));
    assert_eq!(list["data"][0]["is_mcp"], json!(true));
    assert!(list["data"][0].get("logs").is_none());

    // get_deployment with include_log_summary requires read:sensitive
    let (is_err, msg) = call_tool(
        &s.h,
        "acme_owner_read",
        "get_deployment",
        json!({"uuid": "dep-mcp-1", "include_log_summary": true}),
    )
    .await;
    assert!(is_err);
    assert_eq!(
        msg.as_str().unwrap(),
        "Missing required permissions: read:sensitive"
    );

    // With read:sensitive, log_summary omits hidden lines and redacts Bearer token
    let (is_err, dep) = call_tool(
        &s.h,
        "acme_owner_sensitive",
        "get_deployment",
        json!({"uuid": "dep-mcp-1", "include_log_summary": true}),
    )
    .await;
    assert!(!is_err);
    let summary_text = dep["data"]["log_summary"]["text"].as_str().unwrap();
    assert!(summary_text.contains("Step 1: building"));
    assert!(!summary_text.contains("hidden secret line"));
    assert!(!summary_text.contains("eyJhbGciOiJIUzI1NiJ9"));
    assert!(summary_text.contains("<REDACTED>"));

    // Cross-team cancel fails with not found
    let (is_err, msg) = call_tool(
        &s.h,
        "carol_root",
        "cancel_deployment",
        json!({"uuid": "dep-mcp-1"}),
    )
    .await;
    assert!(is_err);
    assert!(msg.as_str().unwrap().contains("not found"));

    // Owner cancels queued deployment
    let (is_err, cancelled) = call_tool(
        &s.h,
        "acme_owner_root",
        "cancel_deployment",
        json!({"uuid": "dep-mcp-1"}),
    )
    .await;
    assert!(!is_err, "{cancelled}");
    assert_eq!(cancelled["data"]["status"], json!("cancelled-by-user"));

    let db_status: String = sqlx::query_scalar(
        "SELECT status FROM application_deployment_queues WHERE deployment_uuid = 'dep-mcp-1'",
    )
    .fetch_one(s.h.tdb.db.pool())
    .await
    .unwrap();
    assert_eq!(db_status, "cancelled-by-user");

    // Control stop requires confirm=true
    let (is_err, msg) = call_tool(
        &s.h,
        "acme_owner_root",
        "control",
        json!({"resource": "application", "action": "stop", "uuid": s.app_uuid}),
    )
    .await;
    assert!(is_err);
    assert!(msg.as_str().unwrap().contains("confirm=true"));

    // Deploy rejects both uuid and tag
    let (is_err, msg) = call_tool(
        &s.h,
        "acme_owner_root",
        "deploy",
        json!({"uuid": s.app_uuid, "tag": "prod"}),
    )
    .await;
    assert!(is_err);
    assert!(msg.as_str().unwrap().contains("exactly one"));

    s.h.finish().await;
}

#[tokio::test]
async fn upstream_initialize_negotiation_and_cursor_pagination() {
    let s = seed_infra().await;
    exec(
        &s.h,
        "INSERT INTO github_apps (uuid,name,api_url,html_url,team_id,is_public) \
         VALUES ('gh-page','gh-page','https://github.test','https://github.test',1,false)",
    )
    .await;

    // 1. Initialize negotiation: defaults to 2025-11-25, echoes supported versions,
    //    and falls back to 2025-11-25 for unsupported versions (including 2024-11-05).
    for (req_ver, expected_ver) in [
        (None, "2025-11-25"),
        (Some("2025-11-25"), "2025-11-25"),
        (Some("2025-06-18"), "2025-06-18"),
        (Some("2025-03-26"), "2025-03-26"),
        (Some("2024-11-05"), "2025-11-25"),
        (Some("2099-01-01"), "2025-11-25"),
    ] {
        let params = match req_ver {
            Some(v) => json!({"protocolVersion": v}),
            None => json!({}),
        };
        let r = mcp(&s.h, "acme_owner_root", "initialize", params).await;
        assert_eq!(r.status, 200, "{}", r.body);
        let body = r.json();
        let res = &body["result"];
        assert_eq!(res["protocolVersion"], json!(expected_ver));
        assert_eq!(
            res["capabilities"],
            json!({
                "tools": {"listChanged": false},
                "resources": {"listChanged": false},
                "prompts": {"listChanged": false},
            })
        );
    }

    // 2. Cursor pagination walks all 83 tools cleanly without overlap and omits nextCursor at the end.
    let mut seen_names: Vec<String> = Vec::new();
    let mut cursor: Option<String> = None;
    let mut pages = 0usize;
    loop {
        let params = match &cursor {
            Some(c) => json!({"per_page": 25, "cursor": c}),
            None => json!({"per_page": 25}),
        };
        let r = mcp(&s.h, "acme_owner_root", "tools/list", params).await;
        assert_eq!(r.status, 200, "{}", r.body);
        let body = r.json();
        let res = &body["result"];
        let tools = res["tools"].as_array().unwrap();
        assert!(!tools.is_empty());
        for t in tools {
            seen_names.push(t["name"].as_str().unwrap().to_owned());
        }
        pages += 1;
        cursor = res
            .get("nextCursor")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(pages, 4);
    assert_eq!(seen_names.len(), 83);
    assert_eq!(seen_names[0], "coolify_help");
    assert_eq!(seen_names[82], "manage_image_scanning");

    // 3. Cursor pagination on prompts/list (2 prompts, per_page=1).
    let p1 = mcp(
        &s.h,
        "acme_owner_read",
        "prompts/list",
        json!({"per_page": 1}),
    )
    .await;
    let p1_body = p1.json();
    let p1_res = &p1_body["result"];
    assert_eq!(p1_res["prompts"].as_array().unwrap().len(), 1);
    assert_eq!(
        p1_res["prompts"][0]["name"],
        json!("troubleshoot_application")
    );
    assert_eq!(
        p1_res["prompts"][0]["title"],
        json!("Troubleshoot Application")
    );
    let p1_cursor = p1_res["nextCursor"].as_str().unwrap().to_owned();
    let p2 = mcp(
        &s.h,
        "acme_owner_read",
        "prompts/list",
        json!({"per_page": 1, "cursor": p1_cursor}),
    )
    .await;
    let p2_body = p2.json();
    let p2_res = &p2_body["result"];
    assert_eq!(p2_res["prompts"].as_array().unwrap().len(), 1);
    assert_eq!(p2_res["prompts"][0]["name"], json!("explain_failed_deploy"));
    assert_eq!(
        p2_res["prompts"][0]["title"],
        json!("Explain Failed Deploy")
    );
    assert!(p2_res.get("nextCursor").is_none());

    // 4. Malformed cursor falls back to offset 0; invalid cursor/per_page types return -32602.
    let bad_cursor_str = mcp(
        &s.h,
        "acme_owner_root",
        "tools/list",
        json!({"per_page": 2, "cursor": "!!!not-base64!!!"}),
    )
    .await;
    assert_eq!(
        bad_cursor_str.json()["result"]["tools"][0]["name"],
        json!("coolify_help")
    );
    assert_eq!(
        bad_cursor_str.json()["result"]["nextCursor"],
        json!("eyJvZmZzZXQiOjJ9")
    );

    for bad_params in [
        json!({"per_page": 0}),
        json!({"per_page": -5}),
        json!({"per_page": "2"}),
        json!({"per_page": 1.5}),
        json!({"per_page": true}),
        json!({"cursor": 123}),
    ] {
        let r = mcp(&s.h, "acme_owner_root", "tools/list", bad_params).await;
        assert_eq!(r.json()["error"]["code"], json!(-32602), "{}", r.body);
    }

    s.h.finish().await;
}

#[tokio::test]
async fn upstream_permission_filtered_schemas_and_method_behaviors() {
    let s = seed_infra().await;

    // 1. Write-only token sees manage_project without delete actions and without confirm property.
    let write_list = mcp(&s.h, "acme_owner_write", "tools/list", json!({})).await;
    let write_tools = write_list.json()["result"]["tools"]
        .as_array()
        .unwrap()
        .clone();
    let manage_project = write_tools
        .iter()
        .find(|t| t["name"] == "manage_project")
        .unwrap();
    assert_eq!(manage_project["title"], json!("Manage Project"));
    assert_eq!(
        manage_project["annotations"]["title"],
        json!("Manage Project")
    );
    assert_eq!(
        manage_project["inputSchema"]["properties"]["action"]["enum"],
        json!([
            "create",
            "update",
            "create_environment",
            "update_environment"
        ])
    );
    assert!(
        manage_project["inputSchema"]["properties"]
            .get("confirm")
            .is_none()
    );

    // 2. Read-only token on cloud_provider sees only read actions, only catalog resources, and no confirm.
    let read_list = mcp(&s.h, "acme_owner_read", "tools/list", json!({})).await;
    let read_tools = read_list.json()["result"]["tools"]
        .as_array()
        .unwrap()
        .clone();
    let cloud_provider = read_tools
        .iter()
        .find(|t| t["name"] == "cloud_provider")
        .unwrap();
    assert_eq!(
        cloud_provider["inputSchema"]["properties"]["action"]["enum"],
        json!(["list_tokens", "get_token", "catalog"])
    );
    let cp_resources = cloud_provider["inputSchema"]["properties"]["resource"]["enum"]
        .as_array()
        .unwrap();
    assert!(cp_resources.contains(&json!("hetzner_locations")));
    assert!(!cp_resources.contains(&json!("hetzner")));
    assert!(
        cloud_provider["inputSchema"]["properties"]
            .get("confirm")
            .is_none()
    );

    // 3. tools/call always emits explicit boolean `isError` (false on success, true on error).
    let ok_call = mcp(
        &s.h,
        "acme_owner_read",
        "tools/call",
        json!({"name": "get_current_team", "arguments": {}}),
    )
    .await;
    assert_eq!(ok_call.status, 200, "{}", ok_call.body);
    assert_eq!(ok_call.json()["result"]["isError"], json!(false));

    let err_call = mcp(
        &s.h,
        "acme_owner_read",
        "tools/call",
        json!({"name": "get_project", "arguments": {"uuid": "does-not-exist"}}),
    )
    .await;
    assert_eq!(err_call.status, 200, "{}", err_call.body);
    assert_eq!(err_call.json()["result"]["isError"], json!(true));

    // 4. tools/call parameter validation matches Laravel MCP v1.2.0.
    let missing_name = mcp(&s.h, "acme_owner_read", "tools/call", json!({})).await;
    assert_eq!(missing_name.json()["error"]["code"], json!(-32602));
    assert_eq!(
        missing_name.json()["error"]["message"],
        json!("Missing [name] parameter.")
    );

    let bad_args = mcp(
        &s.h,
        "acme_owner_read",
        "tools/call",
        json!({"name": "get_current_team", "arguments": ["not", "object"]}),
    )
    .await;
    assert_eq!(bad_args.json()["error"]["code"], json!(-32602));
    assert_eq!(
        bad_args.json()["error"]["message"],
        json!("Invalid params: The [arguments] member must be an object.")
    );

    // 5. resources/read error codes match Laravel MCP (missing/unknown -> -32602; handler error -> -32603).
    let missing_uri = mcp(&s.h, "acme_owner_read", "resources/read", json!({})).await;
    assert_eq!(missing_uri.json()["error"]["code"], json!(-32602));
    assert_eq!(
        missing_uri.json()["error"]["message"],
        json!("Missing [uri] parameter.")
    );

    let unknown_uri = mcp(
        &s.h,
        "acme_owner_read",
        "resources/read",
        json!({"uri": "coolify://application/"}),
    )
    .await;
    assert_eq!(unknown_uri.json()["error"]["code"], json!(-32602));
    assert_eq!(
        unknown_uri.json()["error"]["message"],
        json!("Resource [coolify://application/] not found.")
    );

    let cross_team_res = mcp(
        &s.h,
        "carol_root",
        "resources/read",
        json!({"uri": format!("coolify://application/{}", s.app_uuid)}),
    )
    .await;
    assert_eq!(cross_team_res.json()["error"]["code"], json!(-32603));

    // 6. prompts/get & completion/complete & JSON-RPC envelope validation.
    let missing_prompt = mcp(&s.h, "acme_owner_read", "prompts/get", json!({})).await;
    assert_eq!(missing_prompt.json()["error"]["code"], json!(-32602));
    assert_eq!(
        missing_prompt.json()["error"]["message"],
        json!("Missing [name] parameter.")
    );

    let bad_prompt_args = mcp(
        &s.h,
        "acme_owner_read",
        "prompts/get",
        json!({"name": "troubleshoot_application", "arguments": "bad"}),
    )
    .await;
    assert_eq!(bad_prompt_args.json()["error"]["code"], json!(-32602));

    let completion = mcp(&s.h, "acme_owner_read", "completion/complete", json!({})).await;
    assert_eq!(completion.json()["error"]["code"], json!(-32601));
    assert_eq!(
        completion.json()["error"]["message"],
        json!("Server does not support completions capability.")
    );

    let unknown_method = mcp(&s.h, "acme_owner_read", "unknown/op", json!({})).await;
    assert_eq!(unknown_method.json()["error"]["code"], json!(-32601));
    assert_eq!(
        unknown_method.json()["error"]["message"],
        json!("The method [unknown/op] was not found.")
    );

    // Non-object JSON, invalid id type, and non-object params are rejected.
    let bearer = s.h.token("acme_owner_read").to_owned();
    let arr_req = mcp_raw(&s.h, Some(&bearer), json!([])).await;
    assert_eq!(arr_req.json()["error"]["code"], json!(-32600));

    let null_id = mcp_raw(
        &s.h,
        Some(&bearer),
        json!({"jsonrpc": "2.0", "id": null, "method": "ping"}),
    )
    .await;
    assert_eq!(null_id.json()["error"]["code"], json!(-32600));

    let bad_params = mcp_raw(
        &s.h,
        Some(&bearer),
        json!({"jsonrpc": "2.0", "id": 1, "method": "ping", "params": [1, 2]}),
    )
    .await;
    assert_eq!(bad_params.json()["error"]["code"], json!(-32602));

    // 7. list_service_templates returns results sorted alphabetically by `type`.
    let (is_err, tmpls) = call_tool(
        &s.h,
        "acme_owner_read",
        "list_service_templates",
        json!({"per_page": 10}),
    )
    .await;
    assert!(!is_err);
    let types: Vec<&str> = tmpls["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["type"].as_str().unwrap())
        .collect();
    let mut sorted = types.clone();
    sorted.sort_unstable();
    assert_eq!(types, sorted);

    s.h.finish().await;
}
