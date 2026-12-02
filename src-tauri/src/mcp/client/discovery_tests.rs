use super::*;
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Form, Json, Router,
};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

async fn token(Form(params): Form<HashMap<String, String>>) -> Response {
    if params.get("refresh_token").map(String::as_str) == Some("valid") {
        Json(json!({"token_type":"Bearer", "access_token":"first", "expires_in":3600}))
            .into_response()
    } else {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"invalid_grant"})),
        )
            .into_response()
    }
}

async fn mcp(
    State(lists): State<Arc<AtomicUsize>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    let tool = match headers.get("authorization").and_then(|h| h.to_str().ok()) {
        Some("Bearer first") => "original",
        Some("Bearer second") => "replacement",
        Some("Bearer empty") => "",
        Some("Bearer offline") => {
            return (StatusCode::SERVICE_UNAVAILABLE, "private upstream details").into_response()
        }
        _ => return StatusCode::UNAUTHORIZED.into_response(),
    };
    let result = match request["method"].as_str() {
        Some("initialize") => json!({
            "protocolVersion":request["params"]["protocolVersion"], "capabilities":{"tools":{}},
            "serverInfo":{"name":"fixture", "version":"1"}
        }),
        Some("notifications/initialized") => return StatusCode::ACCEPTED.into_response(),
        Some("tools/list") => {
            lists.fetch_add(1, Ordering::Relaxed);
            if tool.is_empty() {
                json!({"tools":[]})
            } else {
                json!({"tools":[{"name":tool, "inputSchema":{"type":"object"}}]})
            }
        }
        _ => return StatusCode::BAD_REQUEST.into_response(),
    };
    Json(json!({"jsonrpc":"2.0", "id":request["id"], "result":result})).into_response()
}

fn credentials(key: &str, access: &str, refresh: &str, expires_in: u64) {
    let value = json!({"client_id":"fixture", "token_received_at":chrono::Utc::now().timestamp(),
        "token_response":{"access_token":access, "token_type":"Bearer", "expires_in":expires_in, "refresh_token":refresh}});
    McpSecretStorage::set_secret(key, &value.to_string()).unwrap();
}

async fn discovery_fixture(server_id: &str, key: &str) -> (McpClientManager, Arc<AtomicUsize>) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let metadata = json!({"issuer":origin,"authorization_endpoint":format!("{origin}/authorize"),"token_endpoint":format!("{origin}/token")});
    let lists = Arc::new(AtomicUsize::new(0));
    let router = Router::new()
        .route(
            "/.well-known/oauth-authorization-server/mcp",
            get(move || async move { Json(metadata) }),
        )
        .route("/token", post(token))
        .route("/mcp", post(mcp))
        .with_state(lists.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let config = McpServerConfig {
        id: server_id.into(),
        name: "Fixture".into(),
        enabled: true,
        transport: crate::config::McpServerTransport::Http {
            url: format!("{origin}/mcp"),
            headers: vec![],
        },
        auth: McpServerAuth::OAuth {
            credential_ref: key.into(),
            authorization_server_issuer: Some(origin),
            client_id: Some("fixture".into()),
            client_metadata_url: None,
            scopes: vec![],
        },
        created_at: String::new(),
        updated_at: String::new(),
    };
    let mut manager = McpClientManager::new();
    manager.sync_from_config(&ClaiConfig {
        mcp_servers: vec![config],
        ..Default::default()
    });
    (manager, lists)
}

#[tokio::test]
async fn oauth_discovery_reports_refresh_failure_and_recovers_with_new_credentials() {
    let key = "mcp-server::discovery-test::oauth-credentials";
    let selected = vec!["aaaaaaaa-selected".to_string()];
    let (mut manager, lists) = discovery_fixture(&selected[0], key).await;
    let status = manager.discovery_status();
    credentials(key, "expired", "valid", 0);
    let tools = manager.list_tools_for_servers(&selected).await;
    assert!(tools.iter().any(|t| t.name == "mcp__aaaaaaaa__original"));
    assert_eq!(status.borrow()[&selected[0]], McpDiscoveryStatus::Connected);

    assert_eq!(lists.load(Ordering::Relaxed), 1);
    let cached = manager.list_tools_for_servers(&selected).await;
    assert!(cached.iter().any(|t| t.name == "mcp__aaaaaaaa__original"));
    assert_eq!(lists.load(Ordering::Relaxed), 1);
    manager
        .execute_tool(&selected, STATUS_TOOL, json!({}))
        .await
        .unwrap();
    assert_eq!(lists.load(Ordering::Relaxed), 2);

    credentials(key, "expired", "rejected", 0);
    let report = manager
        .execute_tool(&selected, STATUS_TOOL, json!({}))
        .await
        .unwrap();
    assert_eq!(report["servers"][0]["status"], "needs_login");
    let tools = manager.list_tools_for_servers(&selected).await;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, STATUS_TOOL);
    assert!(tools[0]
        .description
        .contains("Fixture: authorization failed; retry or reconnect in MCP server settings"));
    assert_eq!(
        status.borrow()[&selected[0]],
        McpDiscoveryStatus::NeedsLogin
    );
    let unselected = manager
        .execute_tool(&[], STATUS_TOOL, json!({}))
        .await
        .unwrap();
    assert_eq!(unselected["servers"], json!([]));

    credentials(key, "second", "valid", 3600);
    let empty = manager
        .execute_tool(&[], STATUS_TOOL, json!({}))
        .await
        .unwrap();
    assert_eq!(empty["tools"], json!([]));
    assert_eq!(
        status.borrow()[&selected[0]],
        McpDiscoveryStatus::NeedsLogin
    );
    let recovered = manager
        .execute_tool(&selected, STATUS_TOOL, json!({}))
        .await
        .unwrap();
    assert_eq!(recovered["servers"][0]["status"], "connected");
    assert_eq!(recovered["tools"], json!(["mcp__aaaaaaaa__replacement"]));
    let tools = manager.list_tools_for_servers(&selected).await;
    assert!(tools.iter().any(|t| t.name == "mcp__aaaaaaaa__replacement"));
    assert!(!tools.iter().any(|t| t.name == "mcp__aaaaaaaa__original"));
    assert_eq!(status.borrow()[&selected[0]], McpDiscoveryStatus::Connected);

    credentials(key, "empty", "valid", 3600);
    let report = manager
        .execute_tool(&selected, STATUS_TOOL, json!({}))
        .await
        .unwrap();
    assert_eq!(report["servers"][0]["status"], "connected");
    assert_eq!(report["tools"], json!([]));
    let count = lists.load(Ordering::Relaxed);
    let cached = manager.list_tools_for_servers(&selected).await;
    assert_eq!(cached.len(), 1);
    assert_eq!(cached[0].name, STATUS_TOOL);
    assert_eq!(lists.load(Ordering::Relaxed), count);

    credentials(key, "offline", "valid", 3600);
    let report = manager
        .execute_tool(&selected, STATUS_TOOL, json!({}))
        .await
        .unwrap();
    assert_eq!(report["servers"][0]["status"], "disconnected");
    let tools = manager.list_tools_for_servers(&selected).await;
    assert_eq!(tools.len(), 1);
    assert!(tools[0].description.contains("Fixture: disconnected"));
    assert!(!tools[0].description.contains("private upstream details"));
    assert_eq!(
        status.borrow()[&selected[0]],
        McpDiscoveryStatus::Disconnected
    );
    McpSecretStorage::clear_secret(key).unwrap();
}
